//! Windows guests: the setup helper disk that lets Windows 11 install in a VM.
//!
//! Windows 11 setup refuses to install without TPM 2.0 and Secure Boot, and neither
//! Virtualization.framework nor Ferro's QEMU setup provides them. Windows setup looks
//! for an `autounattend.xml` at the root of every removable drive, so while an installer
//! ISO is attached Ferro also attaches a small FAT disk holding one. It only sets
//! Microsoft's documented `LabConfig` switches that skip the TPM, Secure Boot, CPU and
//! RAM checks, and `BypassNRO` so a local account can be made without a network (the
//! network drivers may not be installed yet). Setup still asks every other question.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result};

/// The helper disk's file name inside a VM bundle.
pub const SETUP_DISK: &str = "windows-setup.img";
/// Bump when [`unattend_xml`] changes, so existing helper disks are rewritten.
const SETUP_DISK_VERSION: &str = "ferro-windows-setup-1";
const SETUP_DISK_BYTES: u64 = 8 << 20;

/// One `RunSynchronousCommand` that sets a DWORD registry value to 1.
fn reg_command(order: usize, key: &str, value: &str) -> String {
    format!(
        "        <RunSynchronousCommand wcm:action=\"add\">\n          <Order>{order}</Order>\n          \
         <Path>reg add {key} /v {value} /t REG_DWORD /d 1 /f</Path>\n        </RunSynchronousCommand>\n"
    )
}

/// The `<component>` for one pass, repeated for each architecture: setup only reads the
/// components whose `processorArchitecture` matches the Windows being installed.
fn component(name: &str, inner: &str) -> String {
    ["arm64", "amd64"]
        .iter()
        .map(|arch| {
            format!(
                "    <component name=\"{name}\" processorArchitecture=\"{arch}\" \
                 publicKeyToken=\"31bf3856ad364e35\" language=\"neutral\" versionScope=\"nonSxS\" \
                 xmlns:wcm=\"http://schemas.microsoft.com/WMIConfig/2002/State\">\n{inner}    </component>\n"
            )
        })
        .collect()
}

pub fn unattend_xml() -> String {
    const LAB: &str = r"HKLM\SYSTEM\Setup\LabConfig";
    let checks = ["BypassTPMCheck", "BypassSecureBootCheck", "BypassRAMCheck", "BypassCPUCheck", "BypassStorageCheck"];
    let pe_cmds: String = checks.iter().enumerate().map(|(i, v)| reg_command(i + 1, LAB, v)).collect();
    let pe = format!("      <RunSynchronous>\n{pe_cmds}      </RunSynchronous>\n");
    let oobe = format!(
        "      <RunSynchronous>\n{}      </RunSynchronous>\n",
        reg_command(1, r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\OOBE", "BypassNRO")
    );
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<!-- {SETUP_DISK_VERSION}: written by Ferro so Windows 11 \
         installs without TPM or Secure Boot. -->\n<unattend xmlns=\"urn:schemas-microsoft-com:unattend\">\n  \
         <settings pass=\"windowsPE\">\n{}  </settings>\n  <settings pass=\"specialize\">\n{}  </settings>\n\
         </unattend>\n",
        component("Microsoft-Windows-Setup", &pe),
        component("Microsoft-Windows-Deployment", &oobe),
    )
}

/// Write the helper disk to `path` unless an up-to-date one is already there.
pub fn ensure_setup_disk(path: &Path) -> Result<()> {
    let stamp = path.with_extension("version");
    if path.exists() && fs::read_to_string(&stamp).is_ok_and(|s| s.trim() == SETUP_DISK_VERSION) {
        return Ok(());
    }
    let tmp = path.with_extension("img.tmp");
    let _ = fs::remove_file(&tmp);
    write_setup_disk(&tmp).context("writing the Windows setup helper disk")?;
    fs::rename(&tmp, path)?;
    fs::write(stamp, SETUP_DISK_VERSION)?;
    Ok(())
}

fn write_setup_disk(path: &Path) -> Result<()> {
    let mut file = OpenOptions::new().create_new(true).read(true).write(true).mode(0o600).open(path)?;
    file.set_len(SETUP_DISK_BYTES)?;
    // A partitionless ("superfloppy") FAT volume: Windows reads these from removable drives.
    fatfs::format_volume(&mut file, fatfs::FormatVolumeOptions::new().volume_label(*b"FERROSETUP "))?;
    let fs = fatfs::FileSystem::new(&mut file, fatfs::FsOptions::new())?;
    let mut xml = fs.root_dir().create_file("autounattend.xml")?;
    xml.truncate()?;
    xml.write_all(unattend_xml().as_bytes())?;
    xml.flush()?;
    drop(xml);
    fs.unmount()?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn unattend_sets_bypasses_for_both_architectures() {
        let xml = unattend_xml();
        for v in ["BypassTPMCheck", "BypassSecureBootCheck", "BypassNRO"] {
            assert_eq!(xml.matches(v).count(), 2, "{v}");
        }
        assert!(xml.contains("processorArchitecture=\"arm64\"") && xml.contains("processorArchitecture=\"amd64\""));
        // Nothing that would answer setup's questions for the user.
        assert!(!xml.contains("ImageInstall") && !xml.contains("ProductKey"));
    }

    #[test]
    fn setup_disk_holds_the_answer_file() {
        let dir = std::env::temp_dir().join(format!("ferro-win-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SETUP_DISK);
        ensure_setup_disk(&path).unwrap();
        // A second call keeps the existing disk.
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        ensure_setup_disk(&path).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);

        let mut file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let fs = fatfs::FileSystem::new(&mut file, fatfs::FsOptions::new()).unwrap();
        let mut text = String::new();
        fs.root_dir().open_file("autounattend.xml").unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, unattend_xml());
        let _ = fs::remove_dir_all(&dir);
    }
}
