# ferro-vmm

Ferro's own virtual machine monitor (VMM). It runs ARM64 Linux guests on Apple's
[Hypervisor.framework](https://developer.apple.com/documentation/hypervisor), the
low-level API that gives a process virtual CPUs and guest memory and nothing else.
Everything a guest needs beyond that (interrupt controller, serial port, clock, disks,
power button, firmware tables) is in this crate.

Virtualization.framework does all of that for you, but you can't change or extend it.
With a VMM of its own, Ferro controls the whole virtual machine: which devices it has, how
they behave, and what's coming next (see [milestones](docs/MILESTONES.md)).

It's written from scratch for Ferro: it doesn't embed or wrap another VMM (no QEMU,
libkrun, OpenVMM or crosvm code). Its only dependencies are `libc`, `log`, `thiserror` and
`vm-fdt`, a small library that writes device tree blobs. For networking it loads libslirp
(the user-mode TCP/IP stack QEMU uses) at run time, if the caller asks for it. To boot
installer ISOs it runs UEFI firmware the caller supplies (EDK2, which Ferro ships with its
QEMU) inside the guest, as a PC runs its BIOS. Sound goes through Core Audio's
audio queues (AudioToolbox, part of macOS). The design is the usual one for lightweight
VMMs: a small machine model of virtio devices and a few simple ARM peripherals, described
to the guest with a device tree.

## What it runs today

- ARM64 Linux on up to 64 virtual CPUs, booted through UEFI firmware (EDK2's
  `ArmVirtQemu`, from disks or an installer ISO) or directly from a kernel `Image`.
- A serial console (PL011) and a real-time clock (PL031).
- virtio block devices (the system disk, plus read-only extras) and a virtio entropy
  source. The disk takes discard (TRIM), so space the guest frees goes back to the host's
  filesystem.
- A memory balloon (virtio-balloon) with free page reporting: memory the guest frees goes
  back to the host as it's freed, and the host can ask for more through
  `devices::virtio::balloon::BalloonControl`.
- A power button the guest can act on, so Ferro can ask Linux to shut down cleanly.
- A virtio network card on user-mode NAT (libslirp, loaded at run time), with DHCP, DNS,
  IPv6 and port forwarding.
- A display (virtio-gpu, 2D) whose resolution follows the host's window, and a virtio
  keyboard and tablet, through `display::Screen` and `VmHandle`.

- Shared folders over virtio-fs, served by the VMM's own FUSE server and confined to the
  shared directories.

- Suspend to disk: pause a running VM, save it to a file, and build it again from there,
  even in another process.

- Sound: a virtio sound card playing through, and recording from, the Mac's default audio
  devices with Core Audio.

- Clipboard sharing with the guest's SPICE agent (`spice-vdagent`), over a virtio-console
  port, through `clipboard::Clipboard`.

- Hypervisor.framework's own GICv3 on macOS 15 (much faster interrupts), or the VMM's
  emulated one, which also runs on macOS 14. Nested virtualization (EL2 for the guest) on
  M3 and newer Macs is written but not yet tested.

Not yet: Windows. See the
[milestones](docs/MILESTONES.md) for the order these come in.

## Using it

```rust,no_run
use ferro_vmm::{Boot, ConsoleSpec, DiskSpec, KernelSpec, VmSpec};

# fn main() -> ferro_vmm::Result<()> {
let spec = VmSpec {
    cpus: 2,
    memory_mib: 2048,
    boot: Boot::Kernel(KernelSpec {
        image: std::fs::read("Image").unwrap(),
        initrd: None,
        cmdline: "console=ttyAMA0 root=/dev/vda rw".into(),
    }),
    disks: vec![DiskSpec { path: "disk.img".into(), read_only: false }],
    nvme: Vec::new(),
    console: ConsoleSpec::new(std::io::stdout()),
    entropy: true,
    net: None,
    display: None,
    filesystems: Vec::new(),
    usb_input: false,
    usb_storage: Vec::new(),
    sound: None,
    clipboard: None,
    balloon: None,
    gic: ferro_vmm::GicKind::Emulated,
    nested: false,
};
# #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
let exit = ferro_vmm::run(spec)?;
# Ok(())
# }
```

`run` blocks until the guest powers off or resets, and returns which. For control while
it runs (power button, force stop, console input), build a [`Vm`] yourself and take a
[`VmHandle`] from it before calling [`Vm::run`].

Hypervisor.framework allows one VM per process, which is how Ferro runs VMs anyway: each
in its own `ferro --run` process. The process must be signed with the
`com.apple.security.hypervisor` entitlement.

## Layout

```
src/
  lib.rs              crate entry point, public API re-exports
  error.rs            the crate's error type
  spec.rs             VmSpec: what to build
  vm.rs               builds the machine, runs vCPU threads, owns the lifecycle
  vm/state.rs         pausing, saving to a file, restoring
  vm/tests.rs         whole-VM tests on the scripted backend
  snapshot.rs         the saved state's encoding
  vcpu.rs             the per-vCPU run loop and exit handling
  memory.rs           guest RAM
  layout.rs           the guest physical memory map
  entropy.rs          random bytes from the host (device tree seeds, virtio-rng)
  hypervisor/         the backend abstraction
    mod.rs              Hypervisor, Vcpu and KernelGic traits
    hvf/                Hypervisor.framework: raw bindings, the backend, its GIC (macOS 15)
    mock.rs             a scripted backend for tests
  arch/aarch64/       everything specific to ARM64
    sysreg.rs           system register encodings
    esr.rs              decoding why the guest exited (exception syndromes)
    psci.rs             the PSCI firmware interface (CPU on/off, power off, reset)
    timer.rs            generic timer helpers
    linux.rs            loading a Linux Image and choosing where everything goes
    fdt.rs              the device tree describing the machine to the guest
  devices/            device models
    bus.rs              routes guest MMIO accesses to devices
    irq.rs              interrupt lines
    gic/                GICv3 interrupt controller (distributor, redistributors, CPU interface)
    pl011.rs            serial port
    pl031.rs            real-time clock
    pl061.rs            GPIO controller, wired to the power button
    pflash.rs           CFI flash for firmware code and variables
    fw_cfg.rs           QEMU's firmware configuration interface: boot order, ramfb
    ramfb.rs            the firmware's framebuffer
    pci.rs              PCIe host bridge (ECAM), device configuration space and BARs
    nvme.rs             NVMe controller
    xhci.rs             XHCI USB host controller
    usb.rs              USB devices: HID keyboard and tablet
    usb_storage.rs      USB DVD drive (bulk-only mass storage, SCSI)
    virtio/             virtio over MMIO: split virtqueues, balloon, block, console, filesystem, GPU, input, network, entropy, sound
  net/                network backends: user-mode NAT through libslirp
  audio/              audio backends: Core Audio
  clipboard.rs        clipboard sharing: the SPICE agent protocol
  display.rs          the guest's screen and input events, for the host's window
  fs/                 shared folders: the FUSE protocol, the server, macOS to Linux translation
examples/
  display_smoke.rs    boot a kernel with a display, type on it, save the screen
docs/
  ARCHITECTURE.md     how the pieces fit together
  MILESTONES.md       what's done and what's next
```

[`Vm`]: src/vm.rs
[`VmHandle`]: src/vm.rs
[`Vm::run`]: src/vm.rs

## Testing

Everything except the Hypervisor.framework backend is plain Rust and builds on any Unix,
so the device models, decoders, loader and device tree are unit tested on Linux CI too,
and the vCPU loop is tested end to end against a scripted backend:

```sh
cargo test -p ferro-vmm
```

The Hypervisor.framework backend itself needs an Apple Silicon Mac. See
[ARCHITECTURE.md](docs/ARCHITECTURE.md#testing) for how to boot a test kernel.

## License

MIT or Apache-2.0, like the rest of Ferro.
