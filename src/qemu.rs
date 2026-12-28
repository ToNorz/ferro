//! The QEMU engine: runs VMs that Virtualization.framework can't.
//!
//! Apple's frameworks only run ARM64 guests, and there is no full-system x86 emulator in
//! Rust that can boot Windows or a modern Linux desktop. So for x86_64 guests, and for
//! ARM64 guests whose owner picks this engine, Ferro starts QEMU and drives it: ARM64
//! guests get Hypervisor.framework acceleration (`-accel hvf`, near native speed) and
//! x86_64 guests are emulated with QEMU's TCG (slower). Ferro.app ships its own QEMU,
//! built for macOS 14 and later by `scripts/build-qemu.sh`, so nothing needs installing;
//! a QEMU from Homebrew or MacPorts is used only if that copy is missing.
//!
//! As with the Apple engine, `ferro --run` holds the bundle's run lock and the app
//! controls it with signals. This module turns those into QMP commands over a private
//! Unix socket: power button, quit, and suspend (pause, then save the machine's state
//! to the bundle with a migration to a file, restored with `-incoming`).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};

use crate::bundle::Bundle;
use crate::config::{Arch, GuestOs, NetworkMode, VmConfig};

/// The VM's own copy of the firmware's variable store (boot entries and settings).
pub const VARS_FILE: &str = "qemu-vars.fd";

pub const INSTALL_HINT: &str = "Ferro's built-in QEMU is missing from this copy of Ferro. Reinstall Ferro, or install QEMU with Homebrew (brew install qemu)";

fn status(msg: &str) {
    eprintln!("\x1b[2m[ferro]\x1b[0m {msg}");
}

/// A QEMU installation that can run guests of one architecture.
#[derive(Debug, Clone)]
pub struct Install {
    pub binary: PathBuf,
    /// UEFI firmware, read-only.
    pub firmware_code: PathBuf,
    /// An empty variable store, copied into each new VM.
    pub firmware_vars: PathBuf,
    /// Where QEMU's firmware and option ROMs are.
    pub data_dir: PathBuf,
    /// Whether it's the QEMU that comes with Ferro.
    pub bundled: bool,
}

fn binary_name(arch: Arch) -> &'static str {
    match arch {
        Arch::Arm64 => "qemu-system-aarch64",
        Arch::X86_64 => "qemu-system-x86_64",
    }
}

/// edk2 firmware files QEMU ships, as (code, empty variable store).
fn firmware_names(arch: Arch) -> (&'static str, &'static str) {
    match arch {
        Arch::Arm64 => ("edk2-aarch64-code.fd", "edk2-arm-vars.fd"),
        Arch::X86_64 => ("edk2-x86_64-code.fd", "edk2-i386-vars.fd"),
    }
}

/// The QEMU that comes with Ferro: `Ferro.app/Contents/Resources/qemu/bin`, or for a
/// development build, the `target/qemu/bin` that `scripts/build-qemu.sh` makes.
fn bundled_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let above = exe.parent()?.parent()?;
    [above.join("Resources/qemu/bin"), above.join("qemu/bin")].into_iter().find(|d| d.is_dir())
}

/// A library that comes with Ferro's QEMU, such as `libslirp.0.dylib`: in the bundled
/// QEMU's `lib` directory, or failing that Homebrew's or MacPorts'.
pub fn bundled_lib(name: &str) -> Option<PathBuf> {
    let bundled = bundled_dir().and_then(|bin| bin.parent().map(|q| q.join("lib")));
    bundled
        .into_iter()
        .chain(["/opt/homebrew/lib", "/usr/local/lib", "/opt/local/lib"].map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// Directories to search for QEMU: an explicit `FERRO_QEMU_DIR`, then Ferro's own, then
/// Homebrew's and MacPorts'. Apps opened from Finder get a minimal PATH, so those
/// locations are listed explicitly.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("FERRO_QEMU_DIR").map(PathBuf::from).filter(|d| d.is_absolute()).into_iter().collect();
    dirs.extend(bundled_dir());
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"].map(PathBuf::from));
    if let Some(path) = std::env::var_os("PATH") {
        // Relative entries such as "." would run whatever is in the working directory.
        dirs.extend(std::env::split_paths(&path).filter(|d| d.is_absolute()));
    }
    dirs
}

/// Find QEMU and its firmware for `arch`.
pub fn find(arch: Arch) -> Result<Install> {
    let name = binary_name(arch);
    let binary = search_dirs()
        .into_iter()
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .ok_or_else(|| anyhow!("{name} not found. {INSTALL_HINT}"))?;
    let (code, vars) = firmware_names(arch);
    // Firmware lives in <prefix>/share/qemu beside <prefix>/bin; follow Homebrew's symlink
    // into its Cellar first, in case the share directory isn't linked.
    let real = fs::canonicalize(&binary).unwrap_or_else(|_| binary.clone());
    let share = [&real, &binary]
        .iter()
        .filter_map(|b| b.parent()?.parent().map(|prefix| prefix.join("share/qemu")))
        .find(|d| d.join(code).is_file())
        .ok_or_else(|| anyhow!("found {} but not its UEFI firmware ({code})", binary.display()))?;
    let bundled = bundled_dir().is_some_and(|d| binary.parent() == Some(d.as_path()));
    Ok(Install { binary, firmware_code: share.join(code), firmware_vars: share.join(vars), data_dir: share, bundled })
}

/// A 9p mount tag from a share name: letters, digits, '-', '_' and '.', at most 31 bytes.
fn mount_tag(name: &str) -> String {
    let tag: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .take(31)
        .collect();
    if tag.is_empty() { "share".into() } else { tag }
}

/// Escape a value for QEMU's `key=value,key=value` option syntax, where a comma is
/// written as two.
fn opt(value: &Path) -> String {
    value.to_string_lossy().replace(',', ",,")
}

enum DiskBus {
    /// q35's built-in AHCI controller: Windows x86 has its driver built in.
    Sata,
    /// Windows on ARM has no inbox AHCI or virtio driver, but it has NVMe.
    Nvme,
    /// Linux.
    Virtio,
}

fn disk_bus(cfg: &VmConfig) -> DiskBus {
    match (cfg.os, cfg.arch) {
        (GuestOs::Windows, Arch::X86_64) => DiskBus::Sata,
        (GuestOs::Windows, Arch::Arm64) => DiskBus::Nvme,
        _ => DiskBus::Virtio,
    }
}

/// Whether QEMU can save this VM's state to disk. It can't save NVMe controllers.
pub fn can_suspend(cfg: &VmConfig) -> bool {
    !matches!(disk_bus(cfg), DiskBus::Nvme)
}

pub struct Launch<'a> {
    pub install: &'a Install,
    /// This VM's firmware variable store.
    pub vars: &'a Path,
    /// Removable drives: (path, read-only), installer first. See `Bundle::removable_media`.
    pub media: &'a [(PathBuf, bool)],
    pub qmp_socket: &'a Path,
    pub console_log: &'a Path,
    pub headless: bool,
    /// The connected socket_vmnet stream inherited by the child.
    pub network_fd: Option<RawFd>,
    /// Restore the machine state saved in this file instead of booting.
    pub incoming: Option<&'a Path>,
}

/// QEMU's command line for a VM. The same config must always give the same machine,
/// or a saved state can't be restored.
pub fn command_line(cfg: &VmConfig, disk: &Path, l: &Launch) -> Result<Vec<String>> {
    let windows = cfg.os == GuestOs::Windows;
    let x86 = cfg.arch == Arch::X86_64;
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));

    // Just the name: QEMU 11 refuses `process=` on macOS, which can't rename a process.
    push(&["-name", &cfg.name]);
    if x86 {
        // TCG: QEMU translates x86 code into ARM64 code. One host thread per guest CPU.
        push(&["-machine", "q35", "-accel", "tcg,thread=multi,tb-size=1024", "-cpu", "max"]);
    } else {
        push(&["-machine", "virt", "-accel", "hvf", "-cpu", "host"]);
    }
    push(&["-smp", &cfg.cpus.to_string(), "-m", &format!("{}M", cfg.memory_mib)]);
    // Where to find option ROMs and BIOS pieces, wherever this QEMU has been moved to.
    push(&["-L", &l.install.data_dir.to_string_lossy()]);
    // UEFI firmware, with the VM's own variable store.
    push(&["-drive", &format!("if=pflash,format=raw,unit=0,readonly=on,file={}", opt(&l.install.firmware_code))]);
    push(&["-drive", &format!("if=pflash,format=raw,unit=1,file={}", opt(l.vars))]);
    if windows {
        // Windows keeps the hardware clock in local time.
        push(&["-rtc", "base=localtime"]);
    }

    // Main disk, on a controller the guest has a driver for out of the box. QEMU can't
    // save the state of an NVMe controller, so NVMe is used only where nothing else works.
    push(&["-drive", &format!("if=none,id=disk0,format=raw,cache=writeback,discard=unmap,file={}", opt(disk))]);
    let mut sata_port = 0;
    match disk_bus(cfg) {
        DiskBus::Sata => {
            push(&["-device", "ide-hd,drive=disk0,bus=ide.0"]);
            sata_port = 1;
        }
        DiskBus::Nvme => push(&["-device", "nvme,drive=disk0,serial=ferro-disk0"]),
        DiskBus::Virtio => push(&["-device", "virtio-blk-pci,drive=disk0"]),
    }

    push(&["-device", "qemu-xhci,id=usb", "-device", "usb-kbd", "-device", "usb-tablet"]);
    for (i, (path, read_only)) in l.media.iter().enumerate() {
        let iso = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso"));
        let media = if iso { ",media=cdrom" } else { "" };
        let ro = if *read_only { ",readonly=on" } else { "" };
        push(&["-drive", &format!("if=none,id=media{i},format=raw{media}{ro},file={}", opt(path))]);
        if iso && x86 {
            // q35's built-in SATA controller: firmware and every Windows release boot from it.
            push(&["-device", &format!("ide-cd,drive=media{i},bus=ide.{sata_port}")]);
            sata_port += 1;
        } else {
            push(&["-device", &format!("usb-storage,drive=media{i},removable=on")]);
        }
    }

    // Display. Windows has no virtio-gpu driver, so it gets devices its firmware
    // framebuffer driver can use.
    let gpu = match (windows, x86) {
        (true, true) => "VGA,vgamem_mb=64",
        (true, false) => "ramfb",
        (false, true) => "virtio-vga",
        (false, false) => "virtio-gpu-pci",
    };
    push(&["-device", gpu]);
    if l.headless {
        push(&["-display", "none", "-serial", "mon:stdio"]);
    } else {
        push(&["-display", "cocoa,zoom-to-fit=on"]);
        push(&["-chardev", &format!("file,id=console,path={}", opt(l.console_log)), "-serial", "chardev:console"]);
    }

    if cfg.network != NetworkMode::None {
        if cfg.network == NetworkMode::Nat {
            push(&["-netdev", "user,id=net0"]);
        } else {
            let fd = l.network_fd.context("missing socket_vmnet connection")?;
            push(&["-netdev", &format!("socket,id=net0,fd={fd}")]);
        }
        // Windows x86 has an e1000e driver built in. Everything else uses virtio-net
        // (Windows on ARM needs the virtio-win drivers for it).
        let nic = if windows && x86 { "e1000e" } else { "virtio-net-pci" };
        // The MAC comes from config.json: only pass one that can't smuggle in other options.
        let mac = cfg
            .mac_address
            .as_deref()
            .filter(|m| ferro_vmm::net::parse_mac(m).is_some())
            .map(|m| format!(",mac={m}"))
            .unwrap_or_default();
        push(&["-device", &format!("{nic},netdev=net0{mac}")]);
    }

    if cfg.audio {
        push(&["-audiodev", "coreaudio,id=snd0"]);
        if windows && !x86 {
            // Windows on ARM drives USB audio with its built-in class driver.
            push(&["-device", "usb-audio,audiodev=snd0"]);
        } else {
            push(&["-device", "ich9-intel-hda"]);
            let codec = if cfg.microphone { "hda-duplex" } else { "hda-output" };
            push(&["-device", &format!("{codec},audiodev=snd0")]);
        }
    }

    push(&["-device", "virtio-rng-pci"]);

    // Shared folders as 9p for Linux guests: `mount -t 9p -o trans=virtio <name> /mnt`.
    if cfg.os == GuestOs::Linux {
        for share in cfg.shared_folders.iter().filter(|s| s.path.is_dir()) {
            let ro = if share.read_only { ",readonly=on" } else { "" };
            push(&[
                "-virtfs",
                &format!(
                    "local,path={},mount_tag={},security_model=none{ro}",
                    opt(&share.path),
                    mount_tag(&share.name)
                ),
            ]);
        }
    }

    push(&["-qmp", &format!("unix:{},server=on,wait=off", opt(l.qmp_socket))]);
    push(&["-no-user-config", "-nodefaults"]);
    if let Some(state) = l.incoming {
        push(&["-incoming", &format!("file:{}", state.display())]);
    }
    Ok(a)
}

/// A QMP (QEMU Machine Protocol) connection: JSON commands and replies, one per line.
struct Qmp {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Qmp {
    fn connect(path: &Path, timeout: Duration) -> Result<Qmp> {
        let deadline = Instant::now() + timeout;
        let stream = loop {
            match UnixStream::connect(path) {
                Ok(s) => break s,
                Err(e) if Instant::now() >= deadline => {
                    return Err(anyhow!(e).context("connecting to QEMU's control socket"));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut qmp = Qmp { reader: BufReader::new(stream.try_clone()?), writer: stream };
        qmp.read_message()?; // greeting
        qmp.execute("qmp_capabilities", None)?;
        Ok(qmp)
    }

    fn read_message(&mut self) -> Result<Value> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            bail!("QEMU closed its control socket");
        }
        Ok(serde_json::from_str(&line)?)
    }

    fn execute(&mut self, command: &str, arguments: Option<Value>) -> Result<Value> {
        let mut msg = json!({ "execute": command });
        if let Some(args) = arguments {
            msg["arguments"] = args;
        }
        writeln!(self.writer, "{msg}")?;
        loop {
            let reply = self.read_message()?;
            if let Some(ret) = reply.get("return") {
                return Ok(ret.clone());
            }
            if let Some(err) = reply.get("error") {
                bail!("QEMU {command}: {}", err["desc"].as_str().unwrap_or("failed"));
            }
            // Anything else is an asynchronous event; skip it.
        }
    }

    fn run_state(&mut self) -> Result<String> {
        Ok(self.execute("query-status", None)?["status"].as_str().unwrap_or_default().to_string())
    }
}

/// State the signal thread shares with the main thread.
struct Shared {
    qmp_socket: PathBuf,
    state_file: PathBuf,
    child_pid: AtomicI32,
    shutdown_requested: AtomicBool,
    /// Set by a force stop, so a failed restore doesn't fall back to booting.
    stopping: AtomicBool,
    can_suspend: bool,
    busy: Mutex<()>,
}

impl Shared {
    fn command(&self, command: &str) -> Result<Value> {
        Qmp::connect(&self.qmp_socket, Duration::from_secs(2))?.execute(command, None)
    }

    fn kill(&self) {
        let pid = self.child_pid.load(Ordering::SeqCst);
        if pid > 0 {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }

    fn shutdown(&self) {
        if self.shutdown_requested.swap(true, Ordering::SeqCst) {
            return self.force_stop();
        }
        status("asking the guest to shut down (repeat to force)");
        if let Err(e) = self.command("system_powerdown") {
            status(&format!("shutdown request failed: {e:#}"));
        }
    }

    fn force_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        status("forcing VM off");
        if self.command("quit").is_err() {
            self.kill();
        }
    }

    /// Pause, write the machine state to the bundle, and quit.
    fn suspend(&self) {
        if !self.can_suspend {
            status("QEMU can't save this VM's state (its NVMe disk can't be saved); shut it down instead");
            return;
        }
        let Ok(_guard) = self.busy.try_lock() else { return };
        status("saving state…");
        let tmp = self.state_file.with_extension("qemu.tmp");
        let result = (|| -> Result<()> {
            let mut qmp = Qmp::connect(&self.qmp_socket, Duration::from_secs(2))?;
            qmp.execute("stop", None)?;
            let _ = fs::remove_file(&tmp);
            qmp.execute("migrate", Some(json!({ "uri": format!("file:{}", tmp.display()) })))?;
            loop {
                let info = qmp.execute("query-migrate", None)?;
                match info["status"].as_str().unwrap_or_default() {
                    "completed" => break,
                    "failed" | "cancelled" => {
                        bail!("{}", info["error-desc"].as_str().unwrap_or("saving the machine state failed"))
                    }
                    _ => std::thread::sleep(Duration::from_millis(200)),
                }
            }
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            fs::rename(&tmp, &self.state_file)?;
            status("state saved; powering off");
            qmp.execute("quit", None)?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&tmp);
            status(&format!("couldn't suspend: {e:#}"));
            let _ = self.command("cont");
        }
    }
}

/// A private directory for the control socket, removed when dropped. Unix socket paths
/// are limited to about 100 bytes, which a bundle path under ~/Library can exceed.
struct SocketDir(PathBuf);

impl SocketDir {
    fn new() -> Result<SocketDir> {
        use std::ffi::{CString, OsStr};
        use std::os::unix::ffi::OsStrExt;
        let base = std::env::temp_dir();
        let base = if base.is_absolute() && base.as_os_str().len() <= 60 { base } else { PathBuf::from("/tmp") };
        // mkdtemp picks an unpredictable name and creates it with mode 0700, so nobody
        // else can pre-create, replace or look inside it.
        let template = CString::new(base.join("ferro-XXXXXXXX").as_os_str().as_bytes())?;
        let mut buf = template.into_bytes_with_nul();
        if unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) }.is_null() {
            bail!("creating a private directory in {}: {}", base.display(), std::io::Error::last_os_error());
        }
        buf.pop();
        Ok(SocketDir(PathBuf::from(OsStr::from_bytes(&buf))))
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn start_signal_thread(shared: Arc<Shared>) -> Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1, SIGUSR2};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGUSR1, SIGUSR2])?;
    std::thread::spawn(move || {
        for sig in signals.forever() {
            let shared = shared.clone();
            // Each action talks to QEMU, which can take a while; don't hold up later signals.
            std::thread::spawn(move || match sig {
                SIGINT | SIGTERM => shared.shutdown(),
                SIGUSR1 => shared.suspend(),
                SIGUSR2 => shared.force_stop(),
                _ => {}
            });
        }
    });
    Ok(())
}

/// Run a VM under QEMU in this process until it stops. Called by `runner::run`.
pub fn run(bundle: Bundle, headless: bool, fresh: bool, iso: Option<PathBuf>) -> Result<()> {
    let lock = bundle.lock()?;
    let lock_fd = lock.raw_fd();
    let cfg = &bundle.config;
    let install = find(cfg.arch)?;

    let vars = bundle.path.join(VARS_FILE);
    if !vars.exists() {
        fs::copy(&install.firmware_vars, &vars)
            .with_context(|| format!("copying {}", install.firmware_vars.display()))?;
        fs::set_permissions(&vars, fs::Permissions::from_mode(0o600))?;
    }
    let disk = bundle.disk_path();
    if !disk.exists() {
        bail!("disk image {} is missing", disk.display());
    }
    let media = bundle.removable_media(iso.as_ref())?;
    let sock_dir = SocketDir::new()?;
    let state_file = bundle.saved_state_path();
    if fresh {
        let _ = fs::remove_file(&state_file);
    }

    let shared = Arc::new(Shared {
        qmp_socket: sock_dir.0.join("qmp.sock"),
        state_file: state_file.clone(),
        child_pid: AtomicI32::new(0),
        shutdown_requested: AtomicBool::new(false),
        stopping: AtomicBool::new(false),
        can_suspend: can_suspend(cfg),
        busy: Mutex::new(()),
    });
    start_signal_thread(shared.clone())?;

    let mut resume = state_file.exists();
    let code = loop {
        let console_log = bundle.console_log_path();
        let network = match cfg.network {
            NetworkMode::Shared | NetworkMode::Bridged => Some(crate::network::Endpoint::for_vm(cfg)?.connect()?),
            NetworkMode::Nat | NetworkMode::None => None,
        };
        let network_fd = network.as_ref().map(AsRawFd::as_raw_fd);
        let launch = Launch {
            network_fd,
            install: &install,
            vars: &vars,
            media: &media,
            qmp_socket: &shared.qmp_socket,
            console_log: &console_log,
            headless,
            incoming: resume.then_some(state_file.as_path()),
        };
        // Paths that aren't absolute could be read by QEMU as a protocol, such as nbd:.
        let paths =
            [&install.firmware_code, &install.data_dir, &vars, &disk, &state_file, &console_log, &shared.qmp_socket];
        if let Some(p) = paths.into_iter().chain(media.iter().map(|(p, _)| p)).find(|p| !p.is_absolute()) {
            bail!("{} is not an absolute path", p.display());
        }
        let args = command_line(cfg, &disk, &launch)?;
        status(&format!(
            "{} {:?} with {} ({})",
            if resume { "resuming" } else { "starting" },
            cfg.name,
            install.binary.display(),
            if cfg.is_emulated() { "emulated" } else { "Hypervisor.framework" }
        ));
        let mut command = Command::new(&install.binary);
        // QEMU inherits the run lock, so if this process is killed the VM stays locked
        // until QEMU exits too, and nothing else can open its disk meanwhile.
        unsafe {
            command.pre_exec(move || {
                for fd in [Some(lock_fd), network_fd].into_iter().flatten() {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let mut child = command
            .args(&args)
            .stdin(if headless { Stdio::inherit() } else { Stdio::null() })
            .spawn()
            .with_context(|| format!("launching {}", install.binary.display()))?;
        drop(network);
        shared.child_pid.store(child.id() as i32, Ordering::SeqCst);

        if resume {
            resume = false;
            let restored = finish_resume(&shared.qmp_socket, &mut child);
            // A saved state must never be restored twice: the disk moves on from it.
            let _ = fs::remove_file(&state_file);
            match restored {
                Ok(()) => status(&format!("{} is running", cfg.name)),
                Err(_) if shared.stopping.load(Ordering::SeqCst) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break 0;
                }
                Err(e) => {
                    status(&format!("couldn't restore saved state ({e:#}); cold booting"));
                    let _ = child.kill();
                    let _ = child.wait();
                    continue;
                }
            }
        }
        let exit = child.wait()?;
        break exit.code().unwrap_or(1);
    };
    drop(sock_dir);
    drop(lock);
    if code != 0 {
        bail!("QEMU exited with status {code}");
    }
    Ok(())
}

/// Wait for an incoming migration to load, then let the guest run.
fn finish_resume(socket: &Path, child: &mut std::process::Child) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut qmp = loop {
        // QEMU exits straight away if the saved state doesn't fit this machine.
        if let Some(exit) = child.try_wait()? {
            bail!("QEMU exited ({exit})");
        }
        match Qmp::connect(socket, Duration::from_secs(1)) {
            Ok(qmp) => break qmp,
            Err(e) if Instant::now() > deadline => return Err(e),
            Err(_) => {}
        }
    };
    loop {
        if let Some(exit) = child.try_wait()? {
            bail!("QEMU exited ({exit})");
        }
        match qmp.run_state()?.as_str() {
            "inmigrate" | "restore-vm" => {}
            "running" => return Ok(()),
            "paused" | "postmigrate" | "prelaunch" => {
                qmp.execute("cont", None)?;
                return Ok(());
            }
            other => bail!("unexpected state {other:?} after restoring"),
        }
        if Instant::now() > deadline {
            bail!("timed out restoring saved state");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Engine;

    fn launch_line(cfg: &VmConfig, media: &[(PathBuf, bool)], incoming: Option<&Path>) -> String {
        let install = Install {
            binary: "/opt/homebrew/bin/qemu".into(),
            firmware_code: "/fw/code.fd".into(),
            firmware_vars: "/fw/vars.fd".into(),
            data_dir: "/fw".into(),
            bundled: false,
        };
        let l = Launch {
            install: &install,
            vars: Path::new("/vm/qemu-vars.fd"),
            media,
            qmp_socket: Path::new("/tmp/ferro-1/qmp.sock"),
            console_log: Path::new("/vm/console.log"),
            headless: false,
            network_fd: matches!(cfg.network, NetworkMode::Shared | NetworkMode::Bridged).then_some(7),
            incoming,
        };
        command_line(cfg, Path::new("/vm/disk.img"), &l).unwrap().join(" ")
    }

    #[test]
    fn windows_x86_is_emulated_on_q35() {
        let cfg = VmConfig {
            name: "win".into(),
            os: GuestOs::Windows,
            arch: Arch::X86_64,
            mac_address: Some("52:54:00:12:34:56".into()),
            ..Default::default()
        };
        let media = [(PathBuf::from("/isos/Win11.iso"), true), (PathBuf::from("/vm/windows-setup.img"), true)];
        let line = launch_line(&cfg, &media, None);
        assert!(line.contains("-machine q35 -accel tcg"));
        assert!(line.contains("-L /fw "));
        assert!(line.starts_with("-name win -machine"), "no process= suboption: QEMU 11 rejects it on macOS");
        assert!(line.contains("ide-hd,drive=disk0,bus=ide.0"));
        assert!(line.contains("ide-cd,drive=media0,bus=ide.1"));
        assert!(line.contains("usb-storage,drive=media1"));
        assert!(line.contains("e1000e,netdev=net0,mac=52:54:00:12:34:56"));
        assert!(line.contains("-rtc base=localtime"));
        assert!(can_suspend(&cfg));
        assert!(!line.contains("-incoming"));
    }

    #[test]
    fn arm64_uses_hypervisor_framework() {
        let cfg =
            VmConfig { name: "w".into(), os: GuestOs::Windows, engine_choice: Engine::Qemu, ..Default::default() };
        let line = launch_line(&cfg, &[(PathBuf::from("/isos/a,b.iso"), true)], Some(Path::new("/vm/state")));
        assert!(line.contains("-machine virt -accel hvf -cpu host"));
        assert!(line.contains("ramfb"));
        assert!(line.contains("nvme,drive=disk0") && !can_suspend(&cfg));
        // Commas in paths are doubled for QEMU's option parser.
        assert!(line.contains("file=/isos/a,,b.iso"));
        assert!(line.contains("usb-storage,drive=media0"));
        assert!(line.ends_with("-incoming file:/vm/state"));
    }

    #[test]
    fn config_values_cannot_add_options() {
        assert_eq!(mount_tag("My Docs,readonly=off"), "My_Docs_readonly_off");
        assert_eq!(mount_tag(""), "share");
        assert_eq!(mount_tag(&"x".repeat(40)).len(), 31);
        let cfg =
            VmConfig { name: "m".into(), mac_address: Some("52:54:00:12:34:56,x=y".into()), ..Default::default() };
        assert!(!launch_line(&cfg, &[], None).contains("x=y"));
    }

    #[test]
    fn vmnet_inherits_a_stream_and_preserves_the_guest_nic() {
        for network in [NetworkMode::Shared, NetworkMode::Bridged] {
            for (os, arch, card) in
                [(GuestOs::Windows, Arch::X86_64, "e1000e"), (GuestOs::Linux, Arch::Arm64, "virtio-net-pci")]
            {
                let cfg =
                    VmConfig { os, arch, network, mac_address: Some("52:54:00:12:34:56".into()), ..Default::default() };
                let line = launch_line(&cfg, &[], None);
                assert!(line.contains(&format!(
                    "-netdev socket,id=net0,fd=7 -device {card},netdev=net0,mac=52:54:00:12:34:56"
                )));
                assert!(!line.contains("-netdev user"));
            }
        }
        assert!(launch_line(&VmConfig::default(), &[], None).contains("-netdev user,id=net0"));
    }

    #[test]
    fn socket_dir_is_private_and_cleaned_up() {
        let dir = SocketDir::new().unwrap();
        let path = dir.0.clone();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert_ne!(SocketDir::new().unwrap().0, path);
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn linux_gets_virtio_devices() {
        let cfg = VmConfig { name: "l".into(), arch: Arch::X86_64, network: NetworkMode::None, ..Default::default() };
        let line = launch_line(&cfg, &[], None);
        assert!(line.contains("virtio-vga"));
        assert!(line.contains("virtio-blk-pci,drive=disk0"));
        assert!(!line.contains("netdev"));
        assert!(!line.contains("localtime"));
    }
}
