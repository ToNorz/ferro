//! The Ferro engine: runs a VM on Ferro's own VMM (`crates/vmm`) in this process.
//!
//! Same process model as the other engines: `ferro --run` holds the bundle's run lock for
//! as long as the VM runs, and other processes control it with signals:
//!
//! - SIGTERM / SIGINT press the power button, so Linux shuts down cleanly. A second one
//!   forces the VM off.
//! - SIGUSR2 forces it off.
//! - SIGUSR1 suspends the VM to `state.vzvmsave` in the bundle; the next start resumes it.
//!
//! When the guest restarts, the VM is rebuilt and booted again in the same process.
//!
//! Unless it's headless, the VM gets a display and a window (`window`): the VM runs on a
//! thread of its own and AppKit on the main thread.

mod keymap;
mod pasteboard;
mod splash;
mod window;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use ferro_vmm::audio::{CoreAudio, SoundSpec};
use ferro_vmm::clipboard::Clipboard;
use ferro_vmm::devices::virtio::balloon::BalloonControl;
use ferro_vmm::display::Screen;
use ferro_vmm::fs::{FsSpec, SharedDir};
use ferro_vmm::net::{NetSpec, Slirp};
use ferro_vmm::{BootDevice, ConsoleSpec, DiskSpec, ExitReason, GicKind, KernelSpec, VmHandle, VmSpec};

use crate::bundle::Bundle;
use crate::config::{NetworkMode, VmConfig};

/// The serial console the guest gets. Added to the command line if it isn't there.
const CONSOLE_ARG: &str = "console=ttyAMA0";
/// The command line when none is configured: the first partition of the system disk.
const DEFAULT_CMDLINE: &str = "root=/dev/vda1 rw";

fn status(msg: &str) {
    eprintln!("\x1b[2m[ferro]\x1b[0m {msg}");
}

/// The kernel command line for `cfg`: the configured one (or a default), with the serial
/// console added so boot messages reach the console log.
pub fn cmdline(configured: &str) -> String {
    let base = if configured.trim().is_empty() { DEFAULT_CMDLINE } else { configured.trim() };
    if base.split_whitespace().any(|arg| arg == CONSOLE_ARG) {
        base.to_string()
    } else {
        format!("{base} {CONSOLE_ARG}")
    }
}

/// The disks to attach: the system disk, then any installer or driver ISOs, read-only.
fn disks(bundle: &Bundle, iso: Option<&PathBuf>) -> Result<Vec<DiskSpec>> {
    let disk = bundle.disk_path();
    if !disk.exists() {
        bail!("disk image {} is missing", disk.display());
    }
    let mut disks = vec![DiskSpec { path: disk, read_only: false }];
    for (path, read_only) in bundle.removable_media(iso)? {
        disks.push(DiskSpec { path, read_only });
    }
    Ok(disks)
}

/// libslirp, which gives the guest user-mode NAT. Ferro ships it with its QEMU.
const SLIRP_LIBRARY: &str = "libslirp.0.dylib";

/// The network card for `cfg`: user-mode NAT through libslirp, with the VM's MAC address.
fn network(cfg: &VmConfig) -> Result<Option<(NetSpec, String)>> {
    if cfg.network != NetworkMode::Nat {
        return Ok(None);
    }
    let Some(library) = crate::qemu::bundled_lib(SLIRP_LIBRARY) else {
        bail!(
            "{SLIRP_LIBRARY} is missing, so the guest can't have a network; run scripts/build-qemu.sh, or set the VM's network to None"
        );
    };
    let mac = cfg.mac_address.as_deref().and_then(ferro_vmm::net::parse_mac).unwrap_or(DEFAULT_MAC);
    let backend = Box::new(Slirp { library: library.clone(), port_forwards: Vec::new() });
    Ok(Some((NetSpec { mac, backend }, library.display().to_string())))
}

/// The VM's shared folders as one virtio-fs filesystem, tagged like the Apple engine's, so
/// `mount -t virtiofs ferro /mnt` works on either.
fn shared_folders(cfg: &VmConfig) -> Vec<FsSpec> {
    if cfg.shared_folders.is_empty() {
        return Vec::new();
    }
    let dirs = cfg
        .shared_folders
        .iter()
        .map(|s| SharedDir { name: s.name.clone(), path: s.path.clone(), read_only: s.read_only })
        .collect();
    vec![FsSpec { tag: crate::machine::LINUX_SHARE_TAG.into(), dirs }]
}

/// The MAC address for a VM whose config has none (or a malformed one): QEMU's default.
const DEFAULT_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

/// What the signal thread shares with the run loop.
#[derive(Default)]
struct Control {
    /// The VM that's running now. Rebuilt on every reset.
    handle: Mutex<Option<VmHandle>>,
    shutdown_requested: AtomicBool,
    /// Set by a force stop, so a reset racing with it doesn't boot the VM again.
    stopping: AtomicBool,
    /// Where a suspended VM is saved.
    state_path: PathBuf,
    /// Set once the VM has been saved there and stopped.
    suspended: AtomicBool,
}

impl Control {
    fn with_handle(&self, f: impl FnOnce(&VmHandle)) {
        if let Some(handle) = &*self.handle.lock().expect("VM handle lock poisoned") {
            f(handle);
        }
    }

    fn shutdown(&self) {
        if self.shutdown_requested.swap(true, Ordering::SeqCst) {
            return self.force_stop();
        }
        status("pressing the power button (repeat to force off)");
        self.with_handle(VmHandle::power_button);
    }

    fn suspend(&self) {
        status("suspending: saving the VM's state");
        let mut result = Err(anyhow::anyhow!("the VM isn't running"));
        self.with_handle(|h| {
            // Mark it first: once saved, the VM stops, and the run loop must see why.
            self.suspended.store(true, Ordering::SeqCst);
            self.stopping.store(true, Ordering::SeqCst);
            result = h.suspend(&self.state_path).map_err(anyhow::Error::from);
        });
        if let Err(e) = result {
            self.suspended.store(false, Ordering::SeqCst);
            self.stopping.store(false, Ordering::SeqCst);
            status(&format!("couldn't suspend: {e:#}"));
        }
    }

    /// Pause or resume the running VM, keeping it in memory.
    fn toggle_pause(&self) {
        self.with_handle(|h| {
            if h.is_paused() {
                h.resume();
                status("resumed");
            } else if let Err(e) = h.pause() {
                status(&format!("couldn't pause: {e:#}"));
            } else {
                status("paused");
            }
        });
    }

    fn force_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        status("forcing VM off");
        self.with_handle(VmHandle::stop);
    }
}

fn start_signal_thread(control: Arc<Control>) -> Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGUSR1, SIGUSR2])?;
    std::thread::Builder::new().name("signals".into()).spawn(move || {
        for sig in signals.forever() {
            match sig {
                SIGINT | SIGTERM => control.shutdown(),
                SIGUSR2 => control.force_stop(),
                SIGUSR1 => control.suspend(),
                _ => {}
            }
        }
    })?;
    Ok(())
}

/// Every few seconds while the VM runs, let the guest keep as much memory as macOS can spare
/// (see `memory_watch`), through its balloon. Memory the guest frees goes back regardless,
/// through the balloon's free page reporting.
fn start_memory_watch(control: Arc<Control>, balloon: Arc<BalloonControl>, full: u64) -> Result<()> {
    std::thread::Builder::new().name("memory-watch".into()).spawn(move || {
        let mut watch = crate::memory_watch::MemoryWatch::default();
        loop {
            std::thread::sleep(crate::memory_watch::TICK);
            let running =
                control.handle.lock().expect("VM handle lock poisoned").as_ref().is_some_and(|h| !h.is_paused());
            if !running {
                continue;
            }
            if let Some((target, why)) = watch.tick(full, balloon.guest_memory(full)) {
                status(&why);
                balloon.set_guest_memory(full, target);
            }
        }
    })?;
    Ok(())
}

/// Forward the terminal to the serial console, for `--headless`.
fn start_stdin_thread(control: Arc<Control>) -> Result<()> {
    std::thread::Builder::new().name("console-input".into()).spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0; 256];
        while let Ok(n @ 1..) = stdin.read(&mut buf) {
            control.with_handle(|h| h.console_input(&buf[..n]));
        }
    })?;
    Ok(())
}

/// Where the serial console goes: the terminal when headless, else `console.log`.
fn console(bundle: &Bundle, headless: bool) -> Result<ConsoleSpec> {
    if headless {
        return Ok(ConsoleSpec::new(std::io::stdout()));
    }
    let path = bundle.console_log_path();
    let file = File::create(&path).with_context(|| format!("creating {}", path.display()))?;
    Ok(ConsoleSpec::new(LineFlushed(file)))
}

/// Flushes after every write, so the console log is current while the VM runs.
struct LineFlushed<W: Write>(W);

impl<W: Write> Write for LineFlushed<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.0.write(buf)?;
        self.0.flush()?;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// Everything about the VM that doesn't change between boots.
struct Boot {
    media: Media,
    disks: Vec<DiskSpec>,
}

/// How the VM starts.
enum Media {
    /// A Linux kernel, booted directly.
    Kernel { image: Vec<u8>, initrd: Option<Vec<u8>>, cmdline: String },
    /// UEFI firmware (EDK2), which boots the disks or an installer ISO.
    Firmware { code: Vec<u8>, vars: PathBuf, installer: bool },
}

impl Boot {
    fn load(bundle: &Bundle, iso: Option<&PathBuf>) -> Result<Boot> {
        let cfg = &bundle.config;
        if let Err(why) = cfg.ferro_vmm_ready() {
            bail!("the Ferro engine can't run {}: {why}", cfg.name);
        }
        let media = match &cfg.kernel_boot {
            Some(kb) => {
                let kernel_path = crate::kernel::prepare(&kb.kernel, &bundle.path.join("kernel.unpacked"))?;
                let image = fs::read(&kernel_path).with_context(|| format!("reading {}", kernel_path.display()))?;
                let initrd = match &kb.initrd {
                    Some(path) => Some(fs::read(path).with_context(|| format!("reading initrd {}", path.display()))?),
                    None => None,
                };
                Media::Kernel { image, initrd, cmdline: cmdline(&kb.cmdline) }
            }
            None => firmware(bundle, iso.or(cfg.iso.as_ref()).is_some())?,
        };
        Ok(Boot { media, disks: disks(bundle, iso)? })
    }

    /// What the status line says it boots.
    fn describe(&self) -> String {
        match &self.media {
            Media::Kernel { cmdline, .. } => format!("kernel, `{cmdline}`"),
            Media::Firmware { .. } => "UEFI firmware".into(),
        }
    }

    fn spec(&self, cfg: &VmConfig, console: ConsoleSpec) -> VmSpec {
        // The system disk goes on NVMe for guests that need it; installer ISOs stay virtio.
        let (mut disks, mut nvme) = (self.disks.clone(), Vec::new());
        if wants_nvme(cfg) && !disks.is_empty() {
            nvme.push(disks.remove(0));
        }
        // Installer ISOs as USB DVD drives, for guests without virtio drivers.
        let mut usb_storage = Vec::new();
        if wants_usb_iso(cfg) {
            let first_iso = if nvme.is_empty() { 1 } else { 0 };
            usb_storage = disks.split_off(first_iso.min(disks.len())).into_iter().map(|d| d.path).collect();
        }
        let boot = match &self.media {
            Media::Kernel { image, initrd, cmdline } => ferro_vmm::Boot::Kernel(KernelSpec {
                image: image.clone(),
                initrd: initrd.clone(),
                cmdline: cmdline.clone(),
            }),
            Media::Firmware { code, vars, installer } => ferro_vmm::Boot::Firmware(ferro_vmm::FirmwareSpec {
                code: code.clone(),
                vars: vars.clone(),
                boot_order: boot_order(*installer, nvme.is_empty(), !usb_storage.is_empty()),
                acpi: wants_acpi(cfg),
            }),
        };
        VmSpec {
            cpus: cfg.cpus,
            memory_mib: cfg.memory_mib,
            boot,
            disks,
            nvme,
            console,
            entropy: true,
            net: None,
            display: None,
            filesystems: Vec::new(),
            // Firmware drives USB keyboards (not virtio ones), so firmware-booted VMs get
            // USB input: the boot menus take keys, and Linux and Windows drive it too.
            usb_input: matches!(self.media, Media::Firmware { .. }),
            usb_storage,
            // Sound through the Mac's default devices; the microphone only if allowed.
            sound: cfg.audio.then(|| SoundSpec { backend: Arc::new(CoreAudio), input: cfg.microphone }),
            clipboard: None,
            balloon: None,
            gic: if wants_kernel_gic() { GicKind::Hypervisor } else { GicKind::Emulated },
            // Nested virtualization gives the guest EL2 and the hypervisor's GIC.
            nested: cfg.nested_virtualization,
        }
    }
}

/// The firmware's boot order: the installer ISO first while one is attached (a virtio disk,
/// after the system disk if that's virtio too), then the system disk.
fn boot_order(installer: bool, system_virtio: bool, installer_usb: bool) -> Vec<BootDevice> {
    let system = if system_virtio { BootDevice::Virtio(0) } else { BootDevice::Nvme(0) };
    let iso = match (installer_usb, system_virtio) {
        (true, _) => BootDevice::UsbDvd(0),
        (false, true) => BootDevice::Virtio(1),
        (false, false) => BootDevice::Virtio(0),
    };
    if installer { vec![iso, system] } else { vec![system] }
}

/// Whether installer ISOs are USB DVD drives rather than virtio disks: for Windows, which
/// has no virtio drivers.
fn wants_usb_iso(cfg: &VmConfig) -> bool {
    cfg.os == crate::config::GuestOs::Windows
}

/// Whether to describe the machine with ACPI tables rather than a device tree: for
/// Windows, which needs them.
fn wants_acpi(cfg: &VmConfig) -> bool {
    cfg.os == crate::config::GuestOs::Windows
}

/// Whether the guest gets Hypervisor.framework's own GIC rather than the VMM's: whenever the
/// Mac has it (macOS 15), since interrupts then never leave the kernel, which makes them
/// several times faster. `FERRO_VMM_GIC=emulated` falls back to the VMM's, should the
/// framework's ever misbehave. Nested virtualization always gets the framework's.
fn wants_kernel_gic() -> bool {
    if std::env::var_os("FERRO_VMM_GIC").is_some_and(|v| v == "emulated") {
        return false;
    }
    #[cfg(target_arch = "aarch64")]
    return ferro_vmm::hypervisor::hvf::Hvf::gic_supported();
    #[cfg(not(target_arch = "aarch64"))]
    false
}

/// Whether the system disk is an NVMe drive rather than virtio: for Windows, which has
/// NVMe drivers built in.
fn wants_nvme(cfg: &VmConfig) -> bool {
    cfg.os == crate::config::GuestOs::Windows
}

/// Where the Ferro engine keeps the firmware's variables, in the VM's bundle. Separate from
/// the QEMU engine's, since the two show the firmware different devices.
pub const VARS_FILE: &str = "ferro-vars.fd";

/// EDK2, from the QEMU that comes with Ferro, and the VM's variable store, started from
/// QEMU's empty one the first time.
fn firmware(bundle: &Bundle, installer: bool) -> Result<Media> {
    let install = crate::qemu::find(crate::config::Arch::Arm64)
        .context("the Ferro engine boots without a kernel through the UEFI firmware that comes with Ferro's QEMU")?;
    let code =
        fs::read(&install.firmware_code).with_context(|| format!("reading {}", install.firmware_code.display()))?;
    let vars = bundle.path.join(VARS_FILE);
    if !vars.exists() {
        fs::copy(&install.firmware_vars, &vars)
            .with_context(|| format!("copying {}", install.firmware_vars.display()))?;
    }
    Ok(Media::Firmware { code, vars, installer })
}

/// Run a VM on Ferro's VMM in this process until it powers off. Called by `runner::run`.
pub fn run(bundle: Bundle, headless: bool, fresh: bool, iso: Option<PathBuf>) -> Result<()> {
    let lock = bundle.lock()?;
    let cfg = &bundle.config;
    let state_path = bundle.saved_state_path();
    let mut resume = false;
    if bundle.has_saved_state() {
        if fresh {
            let _ = fs::remove_file(&state_path);
        } else if is_our_state(&state_path) {
            resume = true;
        } else {
            bail!("{} has a saved state from another engine; resume it there, or discard it first", cfg.name);
        }
    }
    let boot = Boot::load(&bundle, iso.as_ref())?;
    if let Some((net, library)) = network(cfg)? {
        status(&format!("network: NAT through {library}, MAC {}", ferro_vmm::net::format_mac(&net.mac)));
    }
    if !cfg.shared_folders.is_empty() {
        let names: Vec<&str> = cfg.shared_folders.iter().map(|s| s.name.as_str()).collect();
        status(&format!(
            "shared folders: {} (in the guest: mount -t virtiofs {} /mnt)",
            names.join(", "),
            crate::machine::LINUX_SHARE_TAG
        ));
    }

    log::set_logger(&LOGGER).map(|()| log::set_max_level(log_level())).ok();
    let control = Arc::new(Control { state_path: state_path.clone(), ..Control::default() });
    start_signal_thread(control.clone())?;
    // The clipboard, shared with the guest's SPICE agent (spice-vdagent), outlives each boot.
    let clipboard = cfg.clipboard.then(Clipboard::new);
    // So does the memory balloon, which gives memory back to macOS: memory the guest frees, and
    // more when macOS runs short.
    let balloon = BalloonControl::new();
    if !cfg.fixed_memory {
        start_memory_watch(control.clone(), balloon.clone(), cfg.memory_mib << 20)?;
    }
    if headless {
        start_stdin_thread(control.clone())?;
        if let Some(clipboard) = &clipboard {
            pasteboard::start_thread(clipboard.clone())?;
        }
        let result = run_vm(&bundle, &boot, &control, None, clipboard, balloon, resume);
        drop(lock);
        return result;
    }

    let mtm = objc2_foundation::MainThreadMarker::new().context("VMs must be run from the main thread")?;
    let (width, height) = window::initial_size(mtm, cfg.display.width, cfg.display.height);
    let screen = Screen::new(width, height);
    let name = cfg.name.clone();
    let vm_control = control.clone();
    let vm_screen = screen.clone();
    if let Some(clipboard) = &clipboard {
        pasteboard::start_timer(clipboard.clone());
    }
    std::thread::Builder::new().name("vm".into()).spawn(move || {
        let result = run_vm(&bundle, &boot, &vm_control, Some(vm_screen), clipboard, balloon, resume);
        drop(lock);
        if let Err(e) = result {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
        window::vm_stopped();
    })?;
    window::run(mtm, name, screen, control)
}

/// Boot the VM, again after every guest restart, until it powers off or is stopped.
fn run_vm(
    bundle: &Bundle,
    boot: &Boot,
    control: &Control,
    screen: Option<Screen>,
    clipboard: Option<Arc<Clipboard>>,
    balloon: Arc<BalloonControl>,
    resume: bool,
) -> Result<()> {
    let cfg = &bundle.config;
    // Resume only the first boot; a guest restart after that boots afresh.
    let mut resume_from = resume.then(|| control.state_path.clone());
    loop {
        if resume_from.is_some() {
            status(&format!("resuming {:?} on the Ferro VMM from its saved state", cfg.name));
        } else {
            status(&format!(
                "starting {:?} on the Ferro VMM: {} vCPUs, {} MiB, {}",
                cfg.name,
                cfg.cpus,
                cfg.memory_mib,
                boot.describe()
            ));
        }
        let mut spec = boot.spec(cfg, console(bundle, screen.is_none())?);
        // A fresh NAT for every boot, as a reboot of a real machine would get a new link.
        spec.net = network(cfg)?.map(|(net, _)| net);
        spec.display = screen.clone();
        spec.filesystems = shared_folders(cfg);
        spec.clipboard = clipboard.clone();
        spec.balloon = Some(balloon.clone());
        let exit = boot_once(spec, control, resume_from.take().as_deref())?;
        if control.suspended.load(Ordering::SeqCst) {
            status("suspended; starting it again resumes it");
            return Ok(());
        }
        match exit {
            ExitReason::Reset if !control.stopping.load(Ordering::SeqCst) => {
                status("the guest restarted");
                control.shutdown_requested.store(false, Ordering::SeqCst);
            }
            ExitReason::Reset | ExitReason::Stopped => {
                status("VM stopped");
                return Ok(());
            }
            ExitReason::PowerOff => {
                status("the guest powered off");
                return Ok(());
            }
        }
    }
}

/// Build the VM and run it until it powers off, resets or is stopped. The
/// Hypervisor.framework VM is destroyed on return, so a reset can create a fresh one.
#[cfg(target_arch = "aarch64")]
fn boot_once(spec: VmSpec, control: &Control, resume: Option<&std::path::Path>) -> Result<ExitReason> {
    use ferro_vmm::hypervisor::hvf::Hvf;
    let hv = if spec.nested { Hvf::with_el2() } else { Hvf::new() }.context("starting Hypervisor.framework")?;
    let vm = match resume {
        Some(path) => {
            let vm = ferro_vmm::Vm::restore(hv, spec, path).context(
                "resuming the saved state (if the VM's settings changed since it was suspended, discard the saved state)",
            )?;
            // It's running from it now; a later suspend writes a new one.
            let _ = fs::remove_file(path);
            vm
        }
        None => ferro_vmm::Vm::new(hv, spec).context("building the VM")?,
    };
    *control.handle.lock().expect("VM handle lock poisoned") = Some(vm.handle());
    let exit = vm.run();
    *control.handle.lock().expect("VM handle lock poisoned") = None;
    exit.context("the VM stopped with an error")
}

#[cfg(not(target_arch = "aarch64"))]
fn boot_once(_spec: VmSpec, _control: &Control, _resume: Option<&std::path::Path>) -> Result<ExitReason> {
    bail!("the Ferro engine needs an Apple Silicon Mac")
}

/// Whether the saved state at `path` is the Ferro engine's, rather than another engine's.
fn is_our_state(path: &std::path::Path) -> bool {
    let mut header = [0u8; 16];
    File::open(path)
        .and_then(|mut f| f.read(&mut header))
        .is_ok_and(|n| ferro_vmm::snapshot::is_state_file(&header[..n]))
}

/// `FERRO_VMM_LOG=debug` (or `trace`, `warn`, …) shows more or less of what the VMM does.
fn log_level() -> log::LevelFilter {
    std::env::var("FERRO_VMM_LOG").ok().and_then(|l| l.parse().ok()).unwrap_or(log::LevelFilter::Info)
}

/// Sends the VMM's log to standard error, which `ferro --run` sends to the VM's run log.
struct StderrLogger;

static LOGGER: StderrLogger = StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("\x1b[2m[vmm]\x1b[0m {}: {}", record.level().as_str().to_lowercase(), record.args());
        }
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_gets_the_serial_console() {
        assert_eq!(cmdline(""), "root=/dev/vda1 rw console=ttyAMA0");
        assert_eq!(cmdline("root=/dev/vda2 quiet"), "root=/dev/vda2 quiet console=ttyAMA0");
        assert_eq!(cmdline(" console=ttyAMA0 root=/dev/vda "), "console=ttyAMA0 root=/dev/vda");
        assert_eq!(cmdline("console=hvc0"), "console=hvc0 console=ttyAMA0", "an Apple-engine console is kept");
    }
}
