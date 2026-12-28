//! A per-user, per-network socket_vmnet job for the current boot. Only an
//! explicit button press requests authorization. VM launch never elevates.

use std::fs;
use std::io::Read;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use base64::prelude::{BASE64_STANDARD, Engine};
use sha2::{Digest, Sha256};

use crate::config::{NetworkMode, VmConfig};

const DIGEST: Option<&str> = option_env!("FERRO_VMNET_SHA256");
const SCRIPT: &str = include_str!("helper.sh");
const AUTHORIZE: &str = r#"on run argv
    set cmd to "/usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin /bin/sh -c"
    repeat with arg in argv
        set cmd to cmd & " " & quoted form of (contents of arg)
    end repeat
    do shell script cmd with administrator privileges
end run"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Helper {
    Shared,
    Bridged(String),
}

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

impl Helper {
    pub fn bundled() -> bool {
        DIGEST.is_some() && std::env::var_os("FERRO_VMNET_DIR").is_none()
    }

    pub fn key(&self) -> String {
        match self {
            Self::Shared => "shared".into(),
            Self::Bridged(id) => format!("bridged.{id}"),
        }
    }

    pub fn title(&self) -> String {
        match self {
            Self::Shared => "Shared network".into(),
            Self::Bridged(id) => format!("Bridged network ({id})"),
        }
    }

    pub fn matches(&self, cfg: &VmConfig) -> bool {
        match self {
            Self::Shared => cfg.network == NetworkMode::Shared,
            Self::Bridged(id) => cfg.network == NetworkMode::Bridged && cfg.bridge_interface.as_ref() == Some(id),
        }
    }

    pub fn socket(&self) -> PathBuf {
        PathBuf::from(format!("/private/var/run/local.ferro.vmnet.{}.{}.sock", uid(), self.key()))
    }

    fn from_key(key: &str) -> Option<Self> {
        if key == "shared" {
            return Some(Self::Shared);
        }
        let id = key.strip_prefix("bridged.")?;
        super::valid_interface(id).then(|| Self::Bridged(id.to_string()))
    }

    /// Also show Stop for a disconnected adapter or a network that no VM uses anymore.
    pub fn active() -> Vec<Self> {
        if !Self::bundled() {
            return vec![];
        }
        let prefix = format!("local.ferro.vmnet.{}.", uid());
        let mut helpers: Vec<_> = fs::read_dir("/private/var/run")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let key = name.to_str()?.strip_prefix(&prefix)?.strip_suffix(".sock")?;
                let helper = Self::from_key(key)?;
                entry.file_type().ok()?.is_socket().then_some(helper)
            })
            .collect();
        helpers.sort_by_key(Self::key);
        helpers
    }

    pub fn change(&self, start: bool) -> Result<()> {
        let digest = DIGEST.context("Use the bundled Ferro.app for automatic network setup.")?;
        ensure!(Self::bundled() && Self::from_key(&self.key()).as_ref() == Some(self), "Invalid helper network");
        let action = if start { "start" } else { "stop" };
        let mut cmd = Command::new("/usr/bin/osascript");
        cmd.args(["-e", AUTHORIZE, SCRIPT, "ferro-network", action, &uid().to_string(), &self.key()]);
        if start {
            if let Self::Bridged(id) = self {
                ensure!(super::interfaces().iter().any(|(name, _)| name == id), "Interface {id} is unavailable");
            }
            let exe = std::env::current_exe()?;
            let contents = exe.parent().and_then(Path::parent).context("Can't locate Ferro.app")?;
            let payload = encoded_helper(&contents.join("Helpers/socket_vmnet"), digest)?;
            cmd.arg(digest).arg(payload);
        }
        let out = cmd.output().context("requesting macOS administrator approval")?;
        if !out.status.success() {
            let error = String::from_utf8_lossy(&out.stderr);
            if error.contains("(-128)") {
                bail!("Administrator approval was cancelled.");
            }
            bail!("Couldn't {action} the network helper. {}", error.trim());
        }
        if start {
            std::os::unix::net::UnixStream::connect(self.socket())
                .context("The network helper did not accept a connection. Stop it and try again.")?;
        }
        Ok(())
    }
}

/// Read the helper as the requesting user. The privileged script receives no
/// paths from the app and verifies the bytes again after staging.
fn encoded_helper(path: &Path, digest: &str) -> Result<String> {
    ensure!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()), "Invalid helper checksum");
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("The network helper is missing. Reinstall Ferro.")?;
    const MAX_BYTES: u64 = 128 * 1024; // leave room for base64 and the script in argv
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.len() <= MAX_BYTES, "Invalid network helper");
    let mut bytes = vec![];
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == digest,
        "The bundled network helper failed verification. Reinstall Ferro."
    );
    Ok(BASE64_STANDARD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_labels_are_scoped_to_this_user_and_network() {
        for helper in [Helper::Shared, Helper::Bridged("en0".into()), Helper::Bridged("en1".into())] {
            assert_eq!(Helper::from_key(&helper.key()), Some(helper.clone()));
            assert_eq!(
                helper.socket(),
                PathBuf::from(format!("/private/var/run/local.ferro.vmnet.{}.{}.sock", uid(), helper.key()))
            );
        }
        for bad in ["", "bridged.", "bridged.en0/../", "shared.en0", "bridged.en1;exit", "bridged.en1.sock"] {
            assert_eq!(Helper::from_key(bad), None);
        }
    }

    #[test]
    fn payload_has_to_match_the_build_checksum() {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/network/helper.sh");
        let digest = format!("{:x}", Sha256::digest(SCRIPT.as_bytes()));
        let encoded = encoded_helper(&script, &digest).unwrap();
        assert_eq!(BASE64_STANDARD.decode(encoded).unwrap(), SCRIPT.as_bytes());
        assert!(encoded_helper(&script, &"0".repeat(64)).is_err());
        assert!(encoded_helper(&script, "invalid").is_err());
    }

    #[test]
    fn setup_validates_names_and_targets_the_expected_socket() {
        // Exercise just the argument parsing and path construction with no
        // privileges, launchd calls or filesystem changes.
        let (validation, _) = SCRIPT.split_once("if [ \"$action\" = stop ]; then").unwrap();
        let check = format!("{validation}\nprintf '%s' \"$socket\"");
        let run = |owner: &str, name: &str| {
            Command::new("/bin/sh").args(["-c", &check, "ferro-network", "start", owner, name]).output().unwrap()
        };
        for (owner, name) in [("-1", "shared"), ("501", "bridged.en0;exit"), ("501", "bridged."), ("501", "nat")] {
            assert_eq!(run(owner, name).status.code(), Some(2));
        }
        for helper in [Helper::Shared, Helper::Bridged("en0".into())] {
            let out = run(&uid().to_string(), &helper.key());
            assert!(out.status.success());
            assert_eq!(out.stdout, helper.socket().as_os_str().as_encoded_bytes());
        }
    }
}
