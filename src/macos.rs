//! Creating macOS guests: fetch a restore image (IPSW), set up the Mac platform
//! (hardware model, machine identifier, auxiliary storage) and run the installer.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_foundation::NSError;
use objc2_virtualization::*;

use crate::bundle::{self, Bundle};
use crate::config::VmConfig;
use crate::machine::{self, BuildOptions, Console};
use crate::util::{completion_result, file_url, ns_error, wait_main};

/// Marker file present while a macOS install hasn't finished.
pub const INSTALLING_MARKER: &str = "installing";

// The installer runs as a child process of the GUI and reports on stdout, one message
// per line: `@phase <text>`, `@progress <0-100>`, then `@done` or `@error <text>`.

pub fn report_phase(text: &str) {
    println!("@phase {text}");
    let _ = std::io::stdout().flush();
}

pub fn report_progress(pct: f64) {
    println!("@progress {pct:.1}");
    let _ = std::io::stdout().flush();
}

/// A parsed line of installer output.
#[derive(Debug, PartialEq)]
pub enum Report {
    Phase(String),
    Progress(f32),
    Done,
    Error(String),
}

pub fn parse_report(line: &str) -> Option<Report> {
    let (tag, rest) = line.split_once(' ').unwrap_or((line, ""));
    Some(match tag {
        "@phase" => Report::Phase(rest.to_string()),
        "@progress" => Report::Progress(rest.trim().parse().ok()?),
        "@done" => Report::Done,
        "@error" => Report::Error(rest.to_string()),
        _ => return None,
    })
}

fn load_restore_image(path: &Path) -> Result<Retained<VZMacOSRestoreImage>> {
    let url = file_url(path);
    wait_main(
        |done| {
            let block = RcBlock::new(move |img: *mut VZMacOSRestoreImage, err: *mut NSError| {
                done(match unsafe { Retained::retain(img) } {
                    Some(img) => Ok(img),
                    None => Err(completion_result(err).err().unwrap_or_else(|| anyhow!("unknown error"))),
                })
            });
            unsafe { VZMacOSRestoreImage::loadFileURL_completionHandler(&url, &block) };
        },
        || {},
    )
    .with_context(|| format!("loading restore image {}", path.display()))
}

/// Ask Apple for the newest macOS this Mac can virtualize and download it (cached).
fn download_latest() -> Result<PathBuf> {
    report_phase("Looking up the latest macOS for this Mac…");
    let image: Result<Retained<VZMacOSRestoreImage>> = wait_main(
        |done| {
            let block = RcBlock::new(move |img: *mut VZMacOSRestoreImage, err: *mut NSError| {
                done(match unsafe { Retained::retain(img) } {
                    Some(img) => Ok(img),
                    None => Err(completion_result(err).err().unwrap_or_else(|| anyhow!("unknown error"))),
                })
            });
            unsafe { VZMacOSRestoreImage::fetchLatestSupportedWithCompletionHandler(&block) };
        },
        || {},
    );
    let image = image.context("fetching the latest restore image")?;
    let (url, file_name, build) = unsafe {
        let url = image.URL();
        (
            url.absoluteString().map(|s| s.to_string()).unwrap_or_default(),
            url.lastPathComponent().map(|s| s.to_string()).unwrap_or_else(|| "restore.ipsw".into()),
            image.buildVersion().to_string(),
        )
    };
    let dir = bundle::cache_dir();
    fs::create_dir_all(&dir)?;
    let dest = dir.join(&file_name);
    if dest.exists() {
        return Ok(dest);
    }
    let partial = dir.join(format!("{file_name}.part"));
    report_phase(&format!("Downloading macOS (build {build}, about 15 GB)…"));
    let mut child = Command::new("curl")
        .args(["-fL", "--progress-bar", "-C", "-", "-o"])
        .arg(&partial)
        .arg(&url)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("running curl")?;
    // curl's progress bar redraws with '\r'; pick the percentage out of each frame.
    let mut stderr = child.stderr.take().unwrap();
    let mut frame = Vec::new();
    let mut byte = [0u8; 1];
    while stderr.read(&mut byte).unwrap_or(0) == 1 {
        if byte[0] == b'\r' || byte[0] == b'\n' {
            if let Some(pct) = curl_percent(&String::from_utf8_lossy(&frame)) {
                report_progress(pct);
            }
            frame.clear();
        } else {
            frame.push(byte[0]);
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("download failed ({status}); try again to resume it");
    }
    fs::rename(&partial, &dest)?;
    Ok(dest)
}

/// Create a new macOS VM bundle and install macOS into it from `ipsw`
/// (a path, or `latest` to download the newest supported version).
pub fn create(mut cfg: VmConfig, ipsw: &str, disk_size: u64) -> Result<()> {
    if Bundle::exists(&cfg.name) {
        bail!("a VM named {:?} already exists", cfg.name);
    }
    let ipsw_path = if ipsw == "latest" { download_latest()? } else { PathBuf::from(ipsw) };
    if !ipsw_path.exists() {
        bail!("restore image {} not found", ipsw_path.display());
    }

    report_phase("Reading the restore image…");
    let image = load_restore_image(&ipsw_path)?;
    let (requirements, version) = unsafe {
        let v = image.operatingSystemVersion();
        (
            image.mostFeaturefulSupportedConfiguration(),
            format!("{}.{}.{} ({})", v.majorVersion, v.minorVersion, v.patchVersion, image.buildVersion()),
        )
    };
    let requirements = requirements.ok_or_else(|| anyhow!("macOS {version} can't be virtualized on this Mac"))?;
    let hw = unsafe { requirements.hardwareModel() };
    if !unsafe { hw.isSupported() } {
        bail!("the hardware model for macOS {version} isn't supported on this Mac (try a newer host macOS)");
    }
    let (min_cpus, min_mem) =
        unsafe { (requirements.minimumSupportedCPUCount(), requirements.minimumSupportedMemorySize()) };
    cfg.cpus = cfg.cpus.max(min_cpus);
    cfg.memory_mib = cfg.memory_mib.max(min_mem.div_ceil(1024 * 1024));

    let bundle = Bundle::create(cfg)?;
    let result = install_into(&bundle, &hw, &ipsw_path, &version, disk_size);
    if result.is_err() {
        let _ = fs::remove_dir_all(&bundle.path);
    }
    result
}

fn install_into(bundle: &Bundle, hw: &VZMacHardwareModel, ipsw: &Path, version: &str, disk_size: u64) -> Result<()> {
    let _lock = bundle.lock()?;
    fs::write(bundle.path.join(INSTALLING_MARKER), version)?;
    unsafe {
        fs::write(bundle.hardware_model_path(), hw.dataRepresentation().to_vec())?;
        fs::write(bundle.machine_id_path(), VZMacMachineIdentifier::new().dataRepresentation().to_vec())?;
        VZMacAuxiliaryStorage::initCreatingStorageAtURL_hardwareModel_options_error(
            VZMacAuxiliaryStorage::alloc(),
            &file_url(&bundle.aux_storage_path()),
            hw,
            VZMacAuxiliaryStorageInitializationOptions::AllowOverwrite,
        )
        .map_err(|e| ns_error(&e).context("creating auxiliary storage"))?;
    }
    bundle::create_or_grow_disk(&bundle.disk_path(), disk_size)?;

    let machine = machine::build(bundle, &BuildOptions { console: Console::LogFile, iso: None })?;
    let vm = unsafe { VZVirtualMachine::initWithConfiguration(VZVirtualMachine::alloc(), &machine.config) };
    let installer = unsafe {
        VZMacOSInstaller::initWithVirtualMachine_restoreImageURL(VZMacOSInstaller::alloc(), &vm, &file_url(ipsw))
    };

    report_phase(&format!("Installing macOS {version}…"));
    report_progress(0.0);
    let progress = unsafe { installer.progress() };
    let mut last = -1i64;
    let result = wait_main(
        |done| {
            let block = RcBlock::new(move |err: *mut NSError| done(completion_result(err)));
            unsafe { installer.installWithCompletionHandler(&block) };
        },
        || {
            let pct = (progress.fractionCompleted() * 1000.0) as i64;
            if pct != last {
                last = pct;
                report_progress(pct as f64 / 10.0);
            }
        },
    );
    result.context("macOS installation failed")?;
    fs::remove_file(bundle.path.join(INSTALLING_MARKER))?;
    Ok(())
}

/// Extract the percentage from one frame of curl's `--progress-bar` output.
fn curl_percent(frame: &str) -> Option<f64> {
    let end = frame.rfind('%')?;
    let start = frame[..end].rfind(|c: char| !(c.is_ascii_digit() || c == '.')).map_or(0, |i| i + 1);
    frame[start..end].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reports() {
        assert_eq!(parse_report("@phase Downloading"), Some(Report::Phase("Downloading".into())));
        assert_eq!(parse_report("@progress 42.5"), Some(Report::Progress(42.5)));
        assert_eq!(parse_report("@done"), Some(Report::Done));
        assert_eq!(parse_report("@error boom: bad"), Some(Report::Error("boom: bad".into())));
        assert_eq!(parse_report("random noise"), None);
        assert_eq!(parse_report("@progress nope"), None);
    }

    #[test]
    fn parses_curl_progress() {
        assert_eq!(curl_percent("######                  12.3%"), Some(12.3));
        assert_eq!(curl_percent("################### 100.0%"), Some(100.0));
        assert_eq!(curl_percent("no percent here"), None);
    }
}
