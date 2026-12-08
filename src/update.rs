//! Checking GitHub for a newer release of Ferro, and installing it in place.
//!
//! An update downloads the release's zip next to the installed Ferro.app, checks it
//! against the release's SHA256SUMS and its code signature, then swaps the two apps in
//! one atomic rename. VMs that are running keep running on the old copy, which is
//! deleted the next time Ferro opens with no VM running.

use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::bundle::Bundle;

/// The release `/releases/latest` returns: the newest that isn't a draft or pre-release.
const LATEST_URL: &str = "https://api.github.com/repos/tonorz/ferro/releases/latest";

/// Where an update is unpacked, next to Ferro.app so the swap is a rename on one volume.
const STAGING_DIR: &str = ".ferro-update";

#[derive(Deserialize, Clone, Debug)]
pub struct Release {
    /// The release's tag, like `v0.2.0`.
    pub tag_name: String,
    /// The release's page on GitHub, with its notes and downloads.
    pub html_url: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize, Clone, Debug)]
struct Asset {
    name: String,
    browser_download_url: String,
}

impl Release {
    pub fn version(&self) -> &str {
        self.tag_name.trim_start_matches('v')
    }

    fn asset_url(&self, name: &str) -> Result<&str> {
        self.assets
            .iter()
            .find(|a| a.name == name)
            .map(|a| a.browser_download_url.as_str())
            .ok_or_else(|| anyhow!("the release has no {name}"))
    }
}

/// The latest release on GitHub, if it is newer than this build.
pub fn check() -> Result<Option<Release>> {
    let body = curl(&["-H", "Accept: application/vnd.github+json", LATEST_URL])?;
    let release: Release = serde_json::from_slice(&body).context("reading GitHub's reply")?;
    Ok(is_newer(release.version(), env!("CARGO_PKG_VERSION")).then_some(release))
}

/// Whether version `a` comes after `b`. A pre-release (`0.2.0-beta.1`) comes before the
/// release it leads up to; pre-releases of the same version count as equal.
fn is_newer(a: &str, b: &str) -> bool {
    fn parse(v: &str) -> Option<([u64; 3], bool)> {
        let (core, pre) = match v.split_once('-') {
            Some((core, _)) => (core, true),
            None => (v, false),
        };
        let mut parts = core.split('.').map(|p| p.parse().ok());
        let version = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then_some((version, pre))
    }
    match (parse(a), parse(b)) {
        // A release sorts after its pre-releases, since `false < true`.
        (Some((a, a_pre)), Some((b, b_pre))) => (a, !a_pre) > (b, !b_pre),
        _ => false,
    }
}

/// The Ferro.app this process runs from, if an update can replace it: not a `cargo run`
/// build, not run from a read-only place (a disk image, or a translocated copy macOS made
/// because the app wasn't moved out of Downloads), and in a folder we may write to.
pub fn installed_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?.parent()?.parent()?.to_path_buf();
    if app.extension()? != "app" || app.to_string_lossy().contains("/AppTranslocation/") {
        return None;
    }
    let parent = CString::new(app.parent()?.as_os_str().as_bytes()).ok()?;
    (unsafe { libc::access(parent.as_ptr(), libc::W_OK) } == 0).then_some(app)
}

/// Download `release` and put it in place of `app`. Ferro needs a relaunch to run it.
pub fn install(release: &Release, app: &Path) -> Result<()> {
    let zip_name = format!("Ferro-{}-arm64.zip", release.version());
    let zip_url = release.asset_url(&zip_name)?;
    let sums = String::from_utf8(curl(&[release.asset_url("SHA256SUMS")?])?)?;
    let want = expected_sha256(&sums, &zip_name).ok_or_else(|| anyhow!("SHA256SUMS doesn't list {zip_name}"))?;

    let staging = app.with_file_name(STAGING_DIR);
    if staging.exists() {
        fs::remove_dir_all(&staging).with_context(|| format!("removing {}", staging.display()))?;
    }
    fs::create_dir(&staging).with_context(|| format!("creating {}", staging.display()))?;
    let zip = staging.join(&zip_name);
    curl(&["-o", path_str(&zip)?, zip_url])?;

    let got = run("shasum", &["-a", "256", path_str(&zip)?])?;
    if got.split_whitespace().next() != Some(want) {
        bail!("the download doesn't match the release's SHA256SUMS; try again later");
    }
    run("ditto", &["-x", "-k", path_str(&zip)?, path_str(&staging)?])?;
    fs::remove_file(&zip)?;
    let new_app = staging.join("Ferro.app");
    verify(&new_app, app, release.version())?;

    // Swap the apps in one step, so there is never a moment without a Ferro.app. The old
    // one ends up in the staging folder.
    let (from, to) = (CString::new(new_app.as_os_str().as_bytes())?, CString::new(app.as_os_str().as_bytes())?);
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) } != 0 {
        bail!("couldn't replace {}: {}", app.display(), std::io::Error::last_os_error());
    }
    Ok(())
}

/// Check that `new_app` is the release we asked for, from the same publisher as `app`.
fn verify(new_app: &Path, app: &Path, version: &str) -> Result<()> {
    let info = |app: &Path, key: &str| {
        let plist = app.join("Contents/Info.plist");
        run("plutil", &["-extract", key, "raw", "-o", "-", path_str(&plist)?]).map(|s| s.trim().to_string())
    };
    if info(new_app, "CFBundleShortVersionString")? != version {
        bail!("the downloaded app isn't Ferro {version}");
    }
    if info(new_app, "CFBundleIdentifier")? != info(app, "CFBundleIdentifier")? {
        bail!("the downloaded app isn't Ferro");
    }
    run("codesign", &["--verify", "--strict", "--deep", path_str(new_app)?])
        .context("the downloaded app's code signature is broken")?;
    // Signed releases must come from the same developer as this copy. Ad hoc signed
    // releases have no developer to compare; for those, SHA256SUMS is the check.
    if let Some(team) = team_id(app)?
        && team_id(new_app)?.as_deref() != Some(team.as_str())
    {
        bail!("the downloaded app isn't signed by the same developer ({team})");
    }
    Ok(())
}

/// The Developer ID team that signed `app`, or `None` for an ad hoc signature.
fn team_id(app: &Path) -> Result<Option<String>> {
    // codesign prints what it displays on stderr.
    let out = Command::new("codesign").args(["-dv"]).arg(app).output().context("running codesign")?;
    let text = String::from_utf8_lossy(&out.stderr);
    Ok(text.lines().find_map(|l| l.strip_prefix("TeamIdentifier=")).filter(|t| *t != "not set").map(str::to_string))
}

/// The hash `shasum -a 256` output in `sums` gives for `file`.
fn expected_sha256<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.split_once(char::is_whitespace)?;
        // shasum marks binary-mode lines with '*' before the name.
        (name.trim_start().trim_start_matches('*') == file).then_some(hash)
    })
}

/// Open `app` once this process has exited.
pub fn relaunch_when_done(app: &Path) -> Result<()> {
    Command::new("/bin/sh")
        .args(["-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; open \"$2\"", "sh"])
        .arg(std::process::id().to_string())
        .arg(app)
        .spawn()
        .context("scheduling the relaunch")?;
    Ok(())
}

/// Delete the copy an update replaced, once no VM can still be running from it.
pub fn clean_up() {
    let Some(app) = installed_app() else { return };
    let staging = app.with_file_name(STAGING_DIR);
    let vm_running = Bundle::list().unwrap_or_default().iter().any(|b| b.running_pid().is_some());
    if staging.exists() && !vm_running {
        let _ = fs::remove_dir_all(&staging);
    }
}

pub(crate) fn curl(args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("curl").args(["-fsSL", "--max-time", "300"]).args(args).output().context("running curl")?;
    if !out.status.success() {
        bail!("couldn't reach GitHub: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

pub(crate) fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program).args(args).output().with_context(|| format!("running {program}"))?;
    if !out.status.success() {
        bail!("{program} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) fn path_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| anyhow!("{} isn't valid UTF-8", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.1.2", "0.1.1"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.10.0"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.1.1", "0.1.1"));
        assert!(!is_newer("0.1.0", "0.1.1"));
    }

    #[test]
    fn pre_releases_come_before_their_release() {
        assert!(is_newer("0.2.0", "0.2.0-beta.1"));
        assert!(!is_newer("0.2.0-beta.1", "0.2.0"));
        assert!(is_newer("0.2.0-beta.1", "0.1.1"));
    }

    #[test]
    fn ignores_odd_tags() {
        assert!(!is_newer("nightly", "0.1.1"));
        assert!(!is_newer("0.2", "0.1.1"));
        assert!(!is_newer("0.2.0.1", "0.1.1"));
    }

    #[test]
    fn finds_hashes_in_sha256sums() {
        let sums = "abc123  Ferro-0.2.0-arm64.zip\ndef456 *Ferro-0.2.0-arm64.dmg\n";
        assert_eq!(expected_sha256(sums, "Ferro-0.2.0-arm64.zip"), Some("abc123"));
        assert_eq!(expected_sha256(sums, "Ferro-0.2.0-arm64.dmg"), Some("def456"));
        assert_eq!(expected_sha256(sums, "Ferro-0.1.0-arm64.zip"), None);
    }
}
