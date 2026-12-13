//! Boot a kernel with a display, type a command on the virtio keyboard, and save what the
//! screen shows. A smoke test of the display and input devices on a real guest:
//!
//! ```sh
//! cargo run -p ferro-vmm --example display_smoke -- Image initrd "rdinit=/bin/sh" "echo hi" out.ppm
//! ```
//!
//! With `FERRO_SMOKE_FIRMWARE=<code.fd>:<vars.fd>`, it boots that UEFI firmware instead
//! (the kernel and initrd arguments are then ignored; `FERRO_SMOKE_DISK` adds a disk), with
//! the keyboard and tablet on USB. `FERRO_SMOKE_DELAY` sets the seconds before typing.
//!
//! The serial console goes to standard output. After 3 seconds the screen is resized if
//! `FERRO_SMOKE_RESIZE=WxH` is set; a second later the text is typed (with a
//! Return), the pointer is moved and clicked, and 2 seconds later the screen is written to
//! the PPM file and the VM is stopped.

/// Prints the VMM's log to standard error, at the level `FERRO_VMM_LOG` names.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
struct Logger;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::max_level()
    }
    fn log(&self, r: &log::Record) {
        if self.enabled(r.metadata()) {
            eprintln!("[vmm] {}: {}", r.level(), r.args());
        }
    }
    fn flush(&self) {}
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> ferro_vmm::Result<()> {
    if let Some(level) = std::env::var("FERRO_VMM_LOG").ok().and_then(|l| l.parse().ok()) {
        log::set_logger(&Logger).map(|()| log::set_max_level(level)).ok();
    }
    use std::time::Duration;

    use ferro_vmm::display::{MouseButton, Screen};
    use ferro_vmm::{Boot, ConsoleSpec, KernelSpec, VmSpec};

    let args: Vec<String> = std::env::args().collect();
    let [_, kernel, initrd, cmdline, text, out] = &args[..] else {
        eprintln!("usage: display_smoke <Image> <initrd> <cmdline> <text to type> <out.ppm>");
        std::process::exit(2);
    };
    let screen = Screen::new(1024, 768);
    let firmware = std::env::var("FERRO_SMOKE_FIRMWARE").ok().map(|f| {
        let (code, vars) = f.split_once(':').expect("FERRO_SMOKE_FIRMWARE is code.fd:vars.fd");
        (code.to_string(), vars.to_string())
    });
    let disks = std::env::var("FERRO_SMOKE_DISK")
        .ok()
        .map(|p| vec![ferro_vmm::DiskSpec { path: p.into(), read_only: false }])
        .unwrap_or_default();
    let delay: u64 = std::env::var("FERRO_SMOKE_DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(3);
    let spec = VmSpec {
        cpus: 2,
        memory_mib: std::env::var("FERRO_SMOKE_MIB").ok().and_then(|m| m.parse().ok()).unwrap_or(1024),
        boot: match &firmware {
            Some((code, vars)) => Boot::Firmware(ferro_vmm::FirmwareSpec {
                code: std::fs::read(code).expect("reading the firmware"),
                vars: vars.into(),
                boot_order: if disks.is_empty() { Vec::new() } else { vec![ferro_vmm::BootDevice::Virtio(0)] },
                acpi: false,
            }),
            None => Boot::Kernel(KernelSpec {
                image: std::fs::read(kernel).expect("reading the kernel"),
                initrd: Some(std::fs::read(initrd).expect("reading the initrd")),
                cmdline: format!("{cmdline} console=ttyAMA0"),
            }),
        },
        disks,
        nvme: Vec::new(),
        console: ConsoleSpec::new(std::io::stdout()),
        entropy: true,
        net: None,
        display: Some(screen.clone()),
        filesystems: Vec::new(),
        usb_input: firmware.is_some() && std::env::var_os("FERRO_SMOKE_NO_USB").is_none(),
        usb_storage: Vec::new(),
        sound: None,
        clipboard: None,
        balloon: None,
        gic: ferro_vmm::GicKind::Emulated,
        nested: false,
    };
    let vm = ferro_vmm::Vm::new(ferro_vmm::hypervisor::hvf::Hvf::new()?, spec)?;
    let handle = vm.handle();
    let (text, out) = (text.clone(), out.clone());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(delay));
        // FERRO_SMOKE_RESIZE=WxH asks the guest to change resolution first.
        if let Some((w, h)) = std::env::var("FERRO_SMOKE_RESIZE").ok().and_then(|s| {
            let (w, h) = s.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?))
        }) {
            screen.set_size(w, h);
        }
        std::thread::sleep(Duration::from_secs(1));
        // `|` in the text pauses typing for three seconds (to let a login finish, say).
        for ch in text.chars().chain(['\n']) {
            if ch == '|' {
                std::thread::sleep(Duration::from_secs(3));
                continue;
            }
            let Some((code, shift)) = linux_key(ch) else { continue };
            if shift {
                handle.key(42, true);
            }
            handle.key(code, true);
            handle.key(code, false);
            if shift {
                handle.key(42, false);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        handle.mouse_move(0x4000, 0x4000);
        handle.mouse_button(MouseButton::Left, true);
        handle.mouse_button(MouseButton::Left, false);
        handle.scroll(0, -1);
        std::thread::sleep(Duration::from_secs(2));
        screen.with_frame(|f| {
            let mut ppm = format!("P6\n{} {}\n255\n", f.width, f.height).into_bytes();
            for px in f.pixels.as_chunks::<4>().0 {
                ppm.extend_from_slice(&[px[2], px[1], px[0]]);
            }
            std::fs::write(&out, ppm).expect("writing the screenshot");
            eprintln!("display_smoke: saved a {}x{} frame to {out}", f.width, f.height);
        });
        handle.stop();
    });
    let exit = vm.run()?;
    eprintln!("display_smoke: VM exited: {exit:?}");
    Ok(())
}

/// Linux key codes for the characters a test types, on a US layout, and whether Shift is
/// needed.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn linux_key(ch: char) -> Option<(u16, bool)> {
    const LETTERS: &[u16] =
        &[30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45, 21, 44];
    const DIGITS: &[u16] = &[11, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    Some(match ch {
        'a'..='z' => (LETTERS[ch as usize - 'a' as usize], false),
        'A'..='Z' => (LETTERS[ch as usize - 'A' as usize], true),
        '0'..='9' => (DIGITS[ch as usize - '0' as usize], false),
        ' ' => (57, false),
        '\n' => (28, false),
        '-' => (12, false),
        '_' => (12, true),
        '.' => (52, false),
        '/' => (53, false),
        '>' => (52, true),
        '|' => (43, true),
        '=' => (13, false),
        ';' => (39, false),
        '*' => (9, true),
        _ => return None,
    })
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {
    eprintln!("display_smoke needs an Apple Silicon Mac");
}
