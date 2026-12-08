//! A VM lives in a bundle directory (`<name>.ferrovm`) holding its config, disk and
//! platform state. Bundles are plain directories so they can be copied, backed up,
//! or inspected by hand.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::{CONFIG_VERSION, GuestOs, VmConfig};

pub const BUNDLE_EXT: &str = "ferrovm";
/// Subdirectory of a bundle holding its snapshots.
pub const SNAPSHOTS_DIR: &str = "snapshots";

pub struct Bundle {
    pub path: PathBuf,
    pub config: VmConfig,
}

/// Where VM bundles live. Override with `FERRO_HOME`.
pub fn vms_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERRO_HOME") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").expect("HOME is not set");
    PathBuf::from(home).join("Library/Application Support/Ferro/VMs")
}

pub fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME is not set");
    PathBuf::from(home).join("Library/Caches/Ferro")
}

pub fn validate_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!("invalid name {name:?}: use letters, digits, '-', '_' or '.'");
    }
    Ok(())
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Bundle {
    pub fn path_for(name: &str) -> PathBuf {
        vms_dir().join(format!("{name}.{BUNDLE_EXT}"))
    }

    pub fn exists(name: &str) -> bool {
        Self::path_for(name).join("config.json").exists()
    }

    pub fn open(name: &str) -> Result<Bundle> {
        validate_name(name)?;
        let path = Self::path_for(name);
        if !path.exists() {
            bail!("no VM named {name:?} (looked in {})", vms_dir().display());
        }
        Self::open_path(&path)
    }

    pub fn open_path(path: &Path) -> Result<Bundle> {
        let cfg_path = path.join("config.json");
        let data = fs::read_to_string(&cfg_path).with_context(|| format!("reading {}", cfg_path.display()))?;
        let config: VmConfig =
            serde_json::from_str(&data).with_context(|| format!("parsing {}", cfg_path.display()))?;
        if config.version > CONFIG_VERSION {
            bail!("{} was written by a newer version of ferro", cfg_path.display());
        }
        Ok(Bundle { path: path.to_owned(), config })
    }

    /// Create the bundle directory and write its config. Fails if it already exists.
    pub fn create(config: VmConfig) -> Result<Bundle> {
        validate_name(&config.name)?;
        let path = Self::path_for(&config.name);
        if path.exists() {
            bail!("a VM named {:?} already exists", config.name);
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("creating {}", path.display()))?;
        let bundle = Bundle { path, config };
        bundle.save()?;
        Ok(bundle)
    }

    pub fn list() -> Result<Vec<Bundle>> {
        let dir = vms_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == BUNDLE_EXT) {
                match Self::open_path(&path) {
                    Ok(b) => out.push(b),
                    Err(e) => eprintln!("warning: skipping {}: {e:#}", path.display()),
                }
            }
        }
        out.sort_by(|a, b| a.config.name.cmp(&b.config.name));
        Ok(out)
    }

    pub fn save(&self) -> Result<()> {
        let tmp = self.path.join("config.json.tmp");
        let data = serde_json::to_string_pretty(&self.config)?;
        fs::write(&tmp, data + "\n")?;
        fs::rename(&tmp, self.path.join("config.json"))?;
        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub fn disk_path(&self) -> PathBuf {
        self.path.join("disk.img")
    }
    pub fn efi_vars_path(&self) -> PathBuf {
        self.path.join("efi-vars.fd")
    }
    pub fn machine_id_path(&self) -> PathBuf {
        self.path.join("machine-id.bin")
    }
    pub fn hardware_model_path(&self) -> PathBuf {
        self.path.join("hardware-model.bin")
    }
    pub fn aux_storage_path(&self) -> PathBuf {
        self.path.join("aux.img")
    }
    pub fn saved_state_path(&self) -> PathBuf {
        self.path.join("state.vzvmsave")
    }
    pub fn snapshots_dir(&self) -> PathBuf {
        self.path.join(SNAPSHOTS_DIR)
    }
    pub fn console_log_path(&self) -> PathBuf {
        self.path.join("console.log")
    }
    pub fn run_log_path(&self) -> PathBuf {
        self.path.join("run.log")
    }
    fn lock_path(&self) -> PathBuf {
        self.path.join("run.lock")
    }

    /// The removable drives to attach for this boot, with whether each is read-only: the
    /// installer ISO (`iso_override` or the configured one), a driver ISO, and the Windows
    /// setup helper disk while an installer is attached (see windows.rs). Both engines use it.
    pub fn removable_media(&self, iso_override: Option<&PathBuf>) -> Result<Vec<(PathBuf, bool)>> {
        let cfg = &self.config;
        if cfg.os == GuestOs::Macos {
            return Ok(Vec::new());
        }
        let mut media = Vec::new();
        let iso = iso_override.or(cfg.iso.as_ref());
        for path in [iso, cfg.driver_iso.as_ref()].into_iter().flatten() {
            if !path.exists() {
                bail!("{} not found", path.display());
            }
            media.push((path.clone(), true));
        }
        if cfg.os == GuestOs::Windows && iso.is_some() {
            let disk = self.path.join(crate::windows::SETUP_DISK);
            crate::windows::ensure_setup_disk(&disk)?;
            media.push((disk, true));
        }
        Ok(media)
    }

    pub fn has_saved_state(&self) -> bool {
        self.saved_state_path().exists()
    }

    /// Logical size of the disk image in bytes.
    pub fn disk_size(&self) -> u64 {
        fs::metadata(self.disk_path()).map(|m| m.len()).unwrap_or(0)
    }

    /// Bytes the disk image actually occupies on the host (it is sparse).
    pub fn disk_usage(&self) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(self.disk_path()).map(|m| m.blocks() * 512).unwrap_or(0)
    }

    /// PID of the process currently running this VM, if any.
    pub fn running_pid(&self) -> Option<i32> {
        lock_holder(&self.lock_path())
    }

    /// Take the exclusive run lock. Held until the returned guard (and process) goes away.
    pub fn lock(&self) -> Result<RunLock> {
        try_lock(&self.lock_path())?.ok_or_else(|| {
            let pid = self.running_pid().map(|p| format!(" (pid {p})")).unwrap_or_default();
            anyhow!("VM {:?} is already running{pid}", self.name())
        })
    }

    /// Make the bundle private to this user: disks, saved states and snapshots hold the
    /// guest's data, including the contents of its memory.
    pub fn make_private(&self) -> Result<()> {
        fs::set_permissions(&self.path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("securing {}", self.path.display()))
    }

    pub fn ensure_stopped(&self) -> Result<()> {
        if let Some(pid) = self.running_pid() {
            bail!("VM {:?} is running (pid {pid}); stop it first", self.name());
        }
        Ok(())
    }
}

/// PID of the process holding the run lock file at `path`, if any process does.
pub fn lock_holder(path: &Path) -> Option<i32> {
    let mut file = File::open(path).ok()?;
    // If we can grab the lock, nobody holds it.
    let r = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
    if r == 0 {
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return None;
    }
    let mut s = String::new();
    file.read_to_string(&mut s).ok()?;
    s.trim().parse().ok()
}

/// Take the exclusive run lock file at `path` and record this process's PID in it, or
/// return `None` if another process holds it. Held until the guard (and process) goes away.
pub fn try_lock(path: &Path) -> Result<Option<RunLock>> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(None);
    }
    file.set_len(0)?;
    file.rewind()?;
    write!(file, "{}", std::process::id())?;
    file.flush()?;
    Ok(Some(RunLock { _file: file }))
}

pub struct RunLock {
    _file: File,
}

impl RunLock {
    /// The locked file's descriptor. A child that inherits it shares the lock, so the VM
    /// stays locked for as long as either process runs.
    pub fn raw_fd(&self) -> std::os::fd::RawFd {
        self._file.as_raw_fd()
    }
}

/// Free space on the volume that holds the VMs, in bytes.
pub fn free_space() -> u64 {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    // The VMs folder may not exist yet; ask about its nearest existing ancestor.
    let dir = vms_dir();
    let Some(existing) = dir.ancestors().find(|p| p.exists()) else { return 0 };
    let Ok(path) = CString::new(existing.as_os_str().as_bytes()) else { return 0 };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    st.f_bavail as u64 * st.f_frsize as u64
}

/// Create (or grow) a sparse raw disk image. APFS only allocates blocks the guest writes.
pub fn create_or_grow_disk(path: &Path, size: u64) -> Result<()> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let current = file.metadata()?.len();
    if size < current {
        bail!("refusing to shrink disk (would destroy data)");
    }
    file.set_len(size)?;
    Ok(())
}

/// Copy a file using an APFS clone when possible (instant and space-sharing).
pub fn clone_file(src: &Path, dst: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
    }
    let s = CString::new(src.as_os_str().as_bytes())?;
    let d = CString::new(dst.as_os_str().as_bytes())?;
    if unsafe { clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
        return Ok(());
    }
    fs::copy(src, dst).with_context(|| format!("copying {} to {}", src.display(), dst.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(validate_name("ubuntu-24.04").is_ok());
        assert!(validate_name("my_vm").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name(".hidden").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("has space").is_err());
    }
}
