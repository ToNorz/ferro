//! VM management operations used by the GUI. Long-running work (running a VM,
//! installing macOS) happens in child processes of this same binary; see `main.rs`.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use crate::bundle::{self, Bundle};
use crate::config::{Arch, Engine, GuestOs, SharedFolder, VmConfig};
use crate::machine;
use crate::runner::ControlSignal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Stopped,
    Running(i32),
    Suspended,
    /// A macOS install that never finished.
    Incomplete,
}

impl Status {
    pub fn label(&self) -> &'static str {
        match self {
            Status::Stopped => "Stopped",
            Status::Running(_) => "Running",
            Status::Suspended => "Suspended",
            Status::Incomplete => "Incomplete",
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Status::Running(_))
    }
}

pub fn status_of(b: &Bundle) -> Status {
    if b.path.join(crate::macos::INSTALLING_MARKER).exists() {
        return Status::Incomplete;
    }
    if let Some(pid) = b.running_pid() {
        return Status::Running(pid);
    }
    if b.has_saved_state() { Status::Suspended } else { Status::Stopped }
}

pub fn default_cpus() -> usize {
    machine::host_cpu_count().div_ceil(2).clamp(2, 8)
}

/// Half the host's RAM, capped at 4 GiB for Linux and 8 GiB for macOS and Windows guests.
pub fn default_memory_mib(os: GuestOs) -> u64 {
    let cap = if os == GuestOs::Linux { 4096 } else { 8192 };
    (machine::host_memory_bytes() >> 21).clamp(2048, cap)
}

/// The most memory a VM may be given: three quarters of the host's RAM, so macOS
/// keeps enough for itself and the VM doesn't push the host into heavy swapping.
pub fn max_memory_gib() -> u64 {
    ((machine::host_memory_bytes() >> 30) * 3 / 4).max(1)
}

/// A name for a new VM that doesn't collide with existing ones.
pub fn unique_name(base: &str) -> String {
    if !Bundle::exists(base) {
        return base.to_string();
    }
    (2..).map(|i| format!("{base}-{i}")).find(|n| !Bundle::exists(n)).unwrap()
}

/// A new Linux or Windows VM, booted from an installer ISO.
pub struct NewVm {
    pub name: String,
    pub os: GuestOs,
    pub arch: Arch,
    pub engine: Engine,
    pub cpus: usize,
    pub memory_mib: u64,
    pub disk_bytes: u64,
    pub iso: Option<PathBuf>,
    /// Extra drivers, such as the virtio-win ISO for Windows.
    pub driver_iso: Option<PathBuf>,
}

pub fn create_vm(vm: NewVm) -> Result<()> {
    bundle::validate_name(&vm.name)?;
    if vm.os == GuestOs::Macos {
        bail!("macOS VMs are made by installing a restore image");
    }
    let canonical = |p: Option<PathBuf>| {
        p.map(|p| fs::canonicalize(&p).with_context(|| format!("{} not found", p.display()))).transpose()
    };
    let cfg = VmConfig {
        name: vm.name,
        os: vm.os,
        arch: vm.arch,
        engine_choice: vm.engine,
        cpus: vm.cpus,
        memory_mib: vm.memory_mib,
        mac_address: Some(machine::random_mac()),
        iso: canonical(vm.iso)?,
        driver_iso: canonical(vm.driver_iso)?,
        // Linux's SPICE agent is the only clipboard integration there is.
        clipboard: vm.os == GuestOs::Linux,
        created_at: bundle::now_secs(),
        ..Default::default()
    };
    let bundle = Bundle::create(cfg)?;
    if let Err(e) = bundle::create_or_grow_disk(&bundle.disk_path(), vm.disk_bytes) {
        let _ = fs::remove_dir_all(&bundle.path);
        return Err(e);
    }
    Ok(())
}

/// Whether the QEMU engine can run guests of this architecture on this Mac, and if
/// not, why.
pub fn qemu_status(arch: Arch) -> Result<crate::qemu::Install, String> {
    crate::qemu::find(arch).map_err(|e| format!("{e:#}"))
}

/// Do not overwrite a config changed by another process while the editor was open.
pub fn save_settings(original: &VmConfig, draft: &VmConfig) -> Result<()> {
    if original == draft {
        return Ok(());
    }
    let mut b = Bundle::open(&original.name)?;
    if b.config != *original {
        bail!("Settings changed on disk. Cancel and reopen settings to load the latest version.");
    }
    if (original.engine() != draft.engine()
        || original.network != draft.network
        || original.bridge_interface != draft.bridge_interface)
        && matches!(status_of(&b), Status::Running(_) | Status::Suspended)
    {
        bail!("Shut down the VM before changing the engine or network.");
    }
    b.config = draft.clone();
    b.save()
}

pub fn shared_folder_for(cfg: &VmConfig, path: &Path) -> Result<SharedFolder> {
    let path = fs::canonicalize(path)?;
    if !path.is_dir() {
        bail!("{} is not a folder", path.display());
    }
    let base = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "share".into());
    let mut name = base.clone();
    let mut i = 2;
    while cfg.shared_folders.iter().any(|s| s.name == name) {
        name = format!("{base}-{i}");
        i += 1;
    }
    Ok(SharedFolder { name, path, read_only: false })
}

pub struct StartOptions {
    pub recovery: bool,
    pub fresh: bool,
}

/// Launch the VM in its own `ferro --run` process (which opens the VM window).
pub fn start(name: &str, opts: StartOptions) -> Result<Child> {
    let bundle = Bundle::open(name)?;
    match status_of(&bundle) {
        Status::Running(pid) => bail!("{name} is already running (pid {pid})"),
        Status::Incomplete => bail!("macOS installation into {name} never finished; delete it and create it again"),
        _ => {}
    }
    match bundle.config.engine() {
        Engine::Qemu => {
            crate::qemu::find(bundle.config.arch)?;
        }
        Engine::Ferro => {
            if let Err(why) = bundle.config.ferro_vmm_ready() {
                bail!("the Ferro engine can't run {name}: {why}");
            }
        }
        Engine::Apple => {}
    }
    // Bundles made by older versions were world-readable.
    bundle.make_private()?;
    let log = fs::File::create(bundle.run_log_path())?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("--run").arg(name);
    if opts.recovery {
        cmd.arg("--recovery");
    }
    if opts.fresh {
        cmd.arg("--fresh");
    }
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        // Keep VMs running even if the GUI quits.
        .process_group(0)
        .spawn()
        .context("launching VM process")
}

pub fn signal(name: &str, sig: ControlSignal) -> Result<()> {
    let bundle = Bundle::open(name)?;
    let pid = bundle.running_pid().ok_or_else(|| anyhow!("{name} is not running"))?;
    if unsafe { libc::kill(pid, sig.signal()) } != 0 {
        bail!("couldn't signal pid {pid}: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

pub fn discard_saved_state(name: &str) -> Result<()> {
    let b = Bundle::open(name)?;
    b.ensure_stopped()?;
    let _ = fs::remove_file(b.saved_state_path());
    Ok(())
}

/// Instant copy-on-write clone with a fresh machine identifier and MAC. Returns the new name.
pub fn clone(source: &str) -> Result<String> {
    let src = Bundle::open(source)?;
    src.ensure_stopped()?;
    let target = unique_name(&format!("{source}-copy"));
    let mut cfg = src.config.clone();
    cfg.name = target.clone();
    cfg.mac_address = Some(machine::random_mac());
    cfg.created_at = bundle::now_secs();
    let dst = Bundle::create(cfg)?;
    let result = (|| -> Result<()> {
        for entry in fs::read_dir(&src.path)? {
            let path = entry?.path();
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            // Per-instance files are regenerated, not copied, and snapshots stay with the original.
            if matches!(
                file.as_str(),
                "config.json" | "run.lock" | "run.log" | "console.log" | "state.vzvmsave" | bundle::SNAPSHOTS_DIR
            ) {
                continue;
            }
            bundle::clone_file(&path, &dst.path.join(&file))?;
        }
        machine::regenerate_machine_id(&dst)
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&dst.path);
        return Err(e);
    }
    Ok(target)
}

pub fn delete(name: &str) -> Result<()> {
    let b = Bundle::open(name)?;
    b.ensure_stopped()?;
    fs::remove_dir_all(&b.path)?;
    Ok(())
}

/// A point-in-time copy of a VM: its disk, firmware state and settings, plus its
/// suspended session if it was suspended. Stored as APFS clones, so taking one is
/// instant and it only uses space as the VM's disk diverges from it.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Directory name under `snapshots/`: the creation time in seconds since the epoch.
    pub id: String,
    pub created_at: u64,
    /// Whether restoring it resumes a suspended session rather than cold booting.
    pub has_saved_state: bool,
}

/// Bundle files that belong to the running instance, not to the VM's state.
fn is_instance_file(file: &str) -> bool {
    matches!(file, "run.lock" | "run.log" | "console.log" | bundle::SNAPSHOTS_DIR) || file.ends_with(".tmp")
}

fn snapshot_dir(b: &Bundle, id: &str) -> Result<PathBuf> {
    if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
        bail!("invalid snapshot id {id:?}");
    }
    Ok(b.snapshots_dir().join(id))
}

/// Snapshots of a VM, newest first.
pub fn snapshots(b: &Bundle) -> Vec<Snapshot> {
    let Ok(entries) = fs::read_dir(b.snapshots_dir()) else { return Vec::new() };
    let mut out: Vec<Snapshot> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let id = e.file_name().to_string_lossy().into_owned();
            let created_at = id.parse().ok()?;
            let has_saved_state = e.path().join("state.vzvmsave").exists();
            Some(Snapshot { id, created_at, has_saved_state })
        })
        .collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.created_at));
    out
}

/// Snapshot a stopped or suspended VM. Returns the new snapshot's id.
pub fn take_snapshot(name: &str) -> Result<String> {
    let b = Bundle::open(name)?;
    b.ensure_stopped()?;
    let mut created = bundle::now_secs();
    while b.snapshots_dir().join(created.to_string()).exists() {
        created += 1;
    }
    let id = created.to_string();
    let dir = snapshot_dir(&b, &id)?;
    fs::create_dir_all(&dir)?;
    let result = (|| -> Result<()> {
        for entry in fs::read_dir(&b.path)? {
            let path = entry?.path();
            let file = path.file_name().unwrap().to_string_lossy().into_owned();
            if !is_instance_file(&file) && path.is_file() {
                bundle::clone_file(&path, &dir.join(&file))?;
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(id)
}

/// Put a stopped VM back to a snapshot. Its current disk and settings are replaced.
pub fn restore_snapshot(name: &str, id: &str) -> Result<()> {
    let b = Bundle::open(name)?;
    b.ensure_stopped()?;
    let dir = snapshot_dir(&b, id)?;
    if !dir.is_dir() {
        bail!("{name} has no snapshot {id}");
    }
    // A suspended session from after the snapshot would resume onto the old disk.
    let _ = fs::remove_file(b.saved_state_path());
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        // Clone beside the target, then swap it in, so a failure never leaves a half-written file.
        let tmp = b.path.join(format!("{file}.restore.tmp"));
        let _ = fs::remove_file(&tmp);
        bundle::clone_file(&path, &tmp)?;
        fs::rename(&tmp, b.path.join(&file))?;
    }
    Ok(())
}

pub fn delete_snapshot(name: &str, id: &str) -> Result<()> {
    let b = Bundle::open(name)?;
    fs::remove_dir_all(snapshot_dir(&b, id)?)?;
    Ok(())
}

/// Disk sizes the UI accepts, in GiB. Disks are sparse, so a large size costs nothing
/// until the guest fills it.
pub const MIN_DISK_GIB: u64 = 8;
pub const MAX_DISK_GIB: u64 = 16 * 1024;

/// Parse a disk size typed in GiB.
pub fn parse_disk_gib(text: &str) -> Result<u64> {
    let gib: u64 = text.trim().parse().map_err(|_| anyhow!("enter the disk size as a whole number of GB"))?;
    if !(MIN_DISK_GIB..=MAX_DISK_GIB).contains(&gib) {
        bail!("disk size must be between {MIN_DISK_GIB} and {MAX_DISK_GIB} GB");
    }
    Ok(gib)
}

/// Grow a stopped VM's disk to `size` bytes. Disks can't shrink without losing data.
pub fn resize_disk(name: &str, size: u64) -> Result<()> {
    let b = Bundle::open(name)?;
    b.ensure_stopped()?;
    if size <= b.disk_size() {
        bail!(
            "the disk is already {}; enter a larger size (disks can only grow)",
            crate::util::format_size(b.disk_size())
        );
    }
    bundle::create_or_grow_disk(&b.disk_path(), size)
}

pub const DISPLAY_PRESETS: [(u32, u32); 4] = [(1280, 800), (1920, 1080), (1920, 1200), (2560, 1600)];

/// Find a guest's IP by looking its MAC address up in macOS's NAT DHCP leases.
pub fn guest_ip(cfg: &VmConfig) -> Option<String> {
    if !crate::network::uses_host_dhcp(cfg) {
        return None;
    }
    let mac = cfg.mac_address.as_deref()?;
    // The lease file drops leading zeros from each octet ("0a:01" -> "a:1").
    let norm = |m: &str| m.split(':').map(|o| o.trim_start_matches('0')).collect::<Vec<_>>().join(":").to_lowercase();
    let want = norm(mac);
    let leases = fs::read_to_string("/var/db/dhcpd_leases").ok()?;
    let mut ip = None;
    for block in leases.split('}') {
        let mut block_ip = None;
        let mut matched = false;
        for line in block.lines().map(str::trim) {
            if let Some(v) = line.strip_prefix("ip_address=") {
                block_ip = Some(v.to_string());
            } else if let Some(v) = line.strip_prefix("hw_address=") {
                matched = v.split_once(',').is_some_and(|(_, m)| norm(m) == want);
            }
        }
        if matched {
            ip = block_ip; // later entries are newer
        }
    }
    ip
}

pub struct NewMacVm {
    pub name: String,
    pub cpus: usize,
    pub memory_mib: u64,
    pub disk_bytes: u64,
    /// Path to an .ipsw, or None to download the latest.
    pub ipsw: Option<PathBuf>,
}

/// Start a macOS install in a child process. It reports progress on stdout using the
/// line protocol in `macos.rs` (`@phase`, `@progress`, `@error`, `@done`).
pub fn spawn_macos_install(vm: &NewMacVm) -> Result<Child> {
    bundle::validate_name(&vm.name)?;
    if Bundle::exists(&vm.name) {
        bail!("a VM named {:?} already exists", vm.name);
    }
    let ipsw = vm.ipsw.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "latest".into());
    Command::new(std::env::current_exe()?)
        .args(["--install-macos", &vm.name, &ipsw])
        .args([vm.cpus.to_string(), vm.memory_mib.to_string(), vm.disk_bytes.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("launching macOS installer")
}

pub fn spawn_rosetta_install() -> Result<Child> {
    Command::new(std::env::current_exe()?)
        .arg("--install-rosetta")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("launching Rosetta installer")
}

/// Last few lines of a VM's or bottle's run log, for error reports.
pub fn log_tail(path: &Path) -> String {
    let log = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = log.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(4)..]
        .iter()
        .map(|l| l.strip_prefix("error: ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    // Strip the ANSI styling the runner uses for terminal output.
    tail.replace("\x1b[2m", "").replace("\x1b[0m", "").replace("[ferro] ", "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_sizes() {
        assert_eq!(parse_disk_gib(" 100 ").unwrap(), 100);
        assert!(parse_disk_gib("4").is_err());
        assert!(parse_disk_gib("99999").is_err());
        assert!(parse_disk_gib("").is_err());
        assert!(parse_disk_gib("1.5").is_err());
    }

    #[test]
    fn snapshot_round_trip() {
        let home = std::env::temp_dir().join(format!("ferro-test-{}", std::process::id()));
        // SAFETY: no other test reads FERRO_HOME.
        unsafe { std::env::set_var("FERRO_HOME", &home) };
        let vm = NewVm {
            name: "snap".into(),
            os: GuestOs::Linux,
            arch: Arch::Arm64,
            engine: Engine::Apple,
            cpus: 2,
            memory_mib: 2048,
            disk_bytes: 1 << 20,
            iso: None,
            driver_iso: None,
        };
        create_vm(vm).unwrap();
        let b = Bundle::open("snap").unwrap();
        fs::write(b.disk_path(), "before").unwrap();

        let id = take_snapshot("snap").unwrap();
        fs::write(b.disk_path(), "after").unwrap();
        fs::write(b.saved_state_path(), "session").unwrap();
        let mut draft = b.config.clone();
        draft.cpus = 4;
        save_settings(&b.config, &draft).unwrap();
        assert_eq!(Bundle::open("snap").unwrap().config, draft);
        let mut stale = b.config.clone();
        stale.memory_mib = 3072;
        assert!(save_settings(&b.config, &stale).is_err());
        assert_eq!(Bundle::open("snap").unwrap().config, draft);

        let snaps = snapshots(&b);
        assert_eq!(snaps.len(), 1);
        assert!(!snaps[0].has_saved_state);
        restore_snapshot("snap", &id).unwrap();
        assert_eq!(fs::read_to_string(b.disk_path()).unwrap(), "before");
        assert!(!b.has_saved_state());
        assert_eq!(Bundle::open("snap").unwrap().config.cpus, 2);

        // Clones don't inherit snapshots.
        let copy = clone("snap").unwrap();
        assert!(snapshots(&Bundle::open(&copy).unwrap()).is_empty());

        delete_snapshot("snap", &id).unwrap();
        assert!(snapshots(&b).is_empty());
        assert!(restore_snapshot("snap", "../x").is_err());
        // Only this test's VMs: bottle tests share the same FERRO_HOME and run alongside.
        delete("snap").unwrap();
        delete(&copy).unwrap();
        let _ = fs::remove_dir(&home);
    }
}
