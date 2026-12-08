//! Ferro's own copy of Wine, so running Windows programs needs nothing else installed.
//!
//! Homebrew stopped offering Wine in September 2026, because WineHQ's macOS builds aren't
//! notarized by Apple. Ferro downloads the same builds from where WineHQ publishes them
//! (Gcenx's macOS_Wine_builds on GitHub), checks each against the SHA-256 GitHub lists
//! for it, and unpacks it into Ferro's folder. Wine Staging is used: WineHQ's development
//! release plus the patches that help games and newer programs.

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::update::{curl, path_str, run};

const LATEST_URL: &str = "https://api.github.com/repos/Gcenx/macOS_Wine_builds/releases/latest";
/// The build to use from each release: `wine-staging-<version>-macos-x64.tar.xz`.
const ASSET_PREFIX: &str = "wine-staging-";
const ASSET_SUFFIX: &str = "-macos-x64.tar.xz";
/// Written beside the unpacked build: which release it is.
const INFO_FILE: &str = "ferro-runtime.json";

/// Where Ferro keeps its Wine: beside the VMs folder, or in `$FERRO_HOME/Wine`.
pub fn wine_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRO_HOME") {
        return PathBuf::from(dir).join("Wine");
    }
    let home = std::env::var_os("HOME").expect("HOME is not set");
    PathBuf::from(home).join("Library/Application Support/Ferro/Wine")
}

fn runtime_dir() -> PathBuf {
    wine_dir().join("runtime")
}

/// The `bin` folder inside an unpacked build: `<dir>/Wine Staging.app/Contents/Resources/wine/bin`.
fn bin_in(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "app"))
        .map(|app| app.join("Contents/Resources/wine/bin"))
        .find(|bin| bin.join("wine").is_file() || bin.join("wine64").is_file())
}

/// The `bin` folder of Ferro's Wine, if it has been downloaded.
pub fn installed_bin() -> Option<PathBuf> {
    bin_in(&runtime_dir())
}

#[derive(Serialize, Deserialize)]
struct Installed {
    version: String,
    asset: String,
    sha256: String,
}

/// The release of Ferro's Wine, like "11.23".
pub fn installed_version() -> Option<String> {
    let data = fs::read_to_string(runtime_dir().join(INFO_FILE)).ok()?;
    serde_json::from_str::<Installed>(&data).ok().map(|i| i.version)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize, Clone, Debug)]
struct Asset {
    name: String,
    size: u64,
    browser_download_url: String,
    /// "sha256:<hex>", which GitHub computes when the file is uploaded.
    #[serde(default)]
    digest: Option<String>,
}

/// The build to download from `release`, and the SHA-256 it must have.
fn pick_asset(release: &Release) -> Result<(Asset, String)> {
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.starts_with(ASSET_PREFIX) && a.name.ends_with(ASSET_SUFFIX))
        .ok_or_else(|| anyhow!("Wine {} has no macOS build of Wine Staging", release.tag_name))?;
    if !asset.browser_download_url.starts_with("https://github.com/") {
        bail!("Wine's download isn't hosted on GitHub");
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| anyhow!("GitHub lists no SHA-256 for {}, so it can't be checked", asset.name))?;
    Ok((asset.clone(), sha256.to_ascii_lowercase()))
}

/// How a download is going, shared with the app.
#[derive(Default, Clone)]
pub struct Progress {
    pub phase: String,
    pub fraction: Option<f32>,
    /// Set when it's over: what to tell the user, or what went wrong.
    pub outcome: Option<Result<String, String>>,
}

fn set(state: &Mutex<Progress>, phase: &str, fraction: Option<f32>) {
    let mut s = state.lock().unwrap();
    s.phase = phase.to_string();
    s.fraction = fraction;
}

/// Download the latest Wine Staging into Ferro's folder, replacing any older copy.
/// Returns a line for the user. Nothing may be running from the old copy.
pub fn install(state: &Mutex<Progress>) -> Result<String> {
    set(state, "Looking for the latest Wine…", None);
    let body = curl(&["-H", "Accept: application/vnd.github+json", LATEST_URL])?;
    let release: Release = serde_json::from_slice(&body).context("reading GitHub's reply")?;
    let version = release.tag_name.clone();
    if installed_bin().is_some() && installed_version().as_deref() == Some(version.as_str()) {
        return Ok(format!("Wine {version} is the latest. You're up to date."));
    }
    let (asset, sha256) = pick_asset(&release)?;

    let dir = wine_dir();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let tarball = dir.join("download.tar.xz.part");
    let _ = fs::remove_file(&tarball);

    let phase = format!("Downloading Wine {version}…");
    set(state, &phase, Some(0.));
    let mut download = Command::new("/usr/bin/curl")
        // Give up on a stalled connection rather than on a slow one: it's over 200 MB.
        .args(["-fsSL", "--speed-limit", "1024", "--speed-time", "60", "-o"])
        .arg(&tarball)
        .arg(&asset.browser_download_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("running curl")?;
    let finished = loop {
        if let Some(status) = download.try_wait()? {
            break status;
        }
        let got = fs::metadata(&tarball).map(|m| m.len()).unwrap_or(0);
        set(state, &phase, Some((got as f32 / asset.size.max(1) as f32).min(1.)));
        std::thread::sleep(Duration::from_millis(250));
    };
    if !finished.success() {
        let mut err = String::new();
        if let Some(mut stderr) = download.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut err);
        }
        let _ = fs::remove_file(&tarball);
        bail!("couldn't download Wine: {}", err.trim());
    }

    set(state, "Checking the download…", None);
    let got = run("/usr/bin/shasum", &["-a", "256", path_str(&tarball)?])?;
    if got.split_whitespace().next().map(str::to_ascii_lowercase).as_deref() != Some(sha256.as_str()) {
        let _ = fs::remove_file(&tarball);
        bail!("the download doesn't match the SHA-256 GitHub lists for it; try again later");
    }

    set(state, &format!("Unpacking Wine {version}…"), None);
    let fresh = dir.join("runtime.new");
    let old = dir.join("runtime.old");
    for d in [&fresh, &old] {
        if d.exists() {
            fs::remove_dir_all(d).with_context(|| format!("removing {}", d.display()))?;
        }
    }
    fs::create_dir(&fresh)?;
    // The system's bsdtar refuses absolute paths and ".." in archives.
    let unpacked = run("/usr/bin/tar", &["-xJf", path_str(&tarball)?, "-C", path_str(&fresh)?]);
    let _ = fs::remove_file(&tarball);
    if let Err(e) =
        unpacked.and_then(|_| bin_in(&fresh).map(|_| ()).ok_or_else(|| anyhow!("Wine isn't in the download")))
    {
        let _ = fs::remove_dir_all(&fresh);
        return Err(e);
    }
    let info = Installed { version: version.clone(), asset: asset.name.clone(), sha256 };
    fs::write(fresh.join(INFO_FILE), serde_json::to_string_pretty(&info)? + "\n")?;

    // Swap the new copy in, then delete the old one.
    let current = runtime_dir();
    if current.exists() {
        fs::rename(&current, &old)?;
    }
    fs::rename(&fresh, &current)?;
    let _ = fs::remove_dir_all(&old);
    Ok(format!("Wine {version} is installed."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(json: &str) -> Release {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn picks_the_staging_build_and_its_hash() {
        let hash = "A0ED1EB91BDB90E255C62C4AD60521AC4B7B88BBB8759775C61D8921EF5EED63";
        let r = release(&format!(
            r#"{{"tag_name":"11.23","assets":[
                {{"name":"wine-devel-11.23-macos-x64.tar.xz","size":1,"browser_download_url":"https://github.com/a","digest":"sha256:{hash}"}},
                {{"name":"wine-staging-11.23-macos-x64.tar.xz","size":2,"browser_download_url":"https://github.com/b","digest":"sha256:{hash}"}}
            ]}}"#
        ));
        let (asset, sha) = pick_asset(&r).unwrap();
        assert_eq!(asset.browser_download_url, "https://github.com/b");
        assert_eq!(sha, hash.to_ascii_lowercase());
    }

    #[test]
    fn refuses_builds_it_cannot_check() {
        let no_digest = release(
            r#"{"tag_name":"1","assets":[{"name":"wine-staging-1-macos-x64.tar.xz","size":1,"browser_download_url":"https://github.com/b"}]}"#,
        );
        assert!(pick_asset(&no_digest).unwrap_err().to_string().contains("SHA-256"));
        let elsewhere = release(
            r#"{"tag_name":"1","assets":[{"name":"wine-staging-1-macos-x64.tar.xz","size":1,"browser_download_url":"http://example.com/b","digest":"sha256:00"}]}"#,
        );
        assert!(pick_asset(&elsewhere).is_err());
        assert!(pick_asset(&release(r#"{"tag_name":"1","assets":[]}"#)).is_err());
    }

    #[test]
    fn finds_wine_inside_an_unpacked_build() {
        let dir = std::env::temp_dir().join(format!("ferro-runtime-{}", std::process::id()));
        let bin = dir.join("Wine Staging.app/Contents/Resources/wine/bin");
        fs::create_dir_all(&bin).unwrap();
        assert!(bin_in(&dir).is_none());
        fs::write(bin.join("wine"), "").unwrap();
        assert_eq!(bin_in(&dir), Some(bin));
        let _ = fs::remove_dir_all(&dir);
    }
}
