# Milestones

Each milestone ends with something that runs, is tested and is documented, and lands as
its own commit.

| | Milestone | Status |
|---|---|---|
| M0 | Workspace, crate scaffold and design docs | ✅ Done |
| M1 | Boot a Linux kernel to a serial console | ✅ Done |
| M2 | virtio block and entropy devices, power button | ✅ Done |
| M3 | A Ferro engine: run VMs from the app | ✅ Done |
| M4 | Networking (virtio-net over user-mode NAT) | ✅ Done |
| M5 | Display and input in a window (virtio-gpu 2D, virtio-input) | ✅ Done |
| M6 | Shared folders (virtio-fs) | ✅ Done |
| M7 | Firmware boot: UEFI, so installer ISOs boot | ✅ Done |
| M8 | Suspend to disk and snapshots | ⏳ Next |
| M9 | Windows on ARM: ACPI, NVMe, TPM 2.0, Secure Boot | Planned |
| M10 | Audio, clipboard, nested virtualization, 3D graphics | Planned |

## M0: scaffold ✅

- Ferro becomes a Cargo workspace; the VMM is `crates/vmm` (`ferro-vmm`).
- Design docs: this file, [ARCHITECTURE.md](ARCHITECTURE.md) and the crate README.
- CI checks, lints and tests the whole workspace.

## M1: boot to a serial console ✅

- Raw Hypervisor.framework bindings and a safe backend behind `Hypervisor`/`Vcpu` traits.
- Guest RAM, the memory map, and Linux `Image` loading with an initrd and command line.
- A device tree for the machine.
- GICv3 emulated in userspace: distributor, one redistributor per vCPU, and the CPU
  interface through trapped `ICC_*` system registers. This works on every macOS
  Ferro supports, unlike Apple's in-kernel GIC, which needs macOS 15.
- The virtual timer, delivered through the GIC, and `WFI` handled by sleeping until the
  next timer deadline or interrupt.
- PSCI over `HVC`: secondary CPUs, power off and reset.
- PL011 serial port and PL031 clock.
- An end-to-end test of the run loop against a scripted backend.

Everything above the Hypervisor.framework calls is covered by tests that run on any
platform. The backend itself (`hypervisor/hvf`) is type-checked and linted for
`aarch64-apple-darwin` in CI but needs an Apple Silicon Mac to exercise.

## M2: block, entropy, power button ✅

- Split virtqueues (with indirect descriptors) and the virtio-mmio transport, version 2.
- virtio-blk: read, write, flush and device ID, on raw disk images, read-only or not.
- virtio-rng, fed from the host's entropy.
- A PL061 GPIO controller wired to a `gpio-keys` power button, so Linux shuts down
  cleanly when asked (`VmHandle::power_button`).
- `VmSpec` gains `disks` and `entropy`. Disks take virtio slots in order, so the first is
  `/dev/vda`; the entropy source comes after them.
- A driver that breaks the virtqueue protocol gets `DEVICE_NEEDS_RESET` for that device;
  the VMM carries on.

## M3: a Ferro engine ✅

- A third engine, `ferro`, next to Apple's and QEMU's, for ARM64 Linux VMs that boot a
  kernel directly.
- Same process model as the other engines: `ferro --run` holds the run lock; signals
  press the power button, force the VM off, or (later) suspend it.
- Reboots restart the VM in the same process.
- The app's entitlements gain `com.apple.security.hypervisor`.
- The app's *Boot* section can choose a kernel and initrd for Linux VMs, which the Ferro
  engine needs; the command line gets `console=ttyAMA0` added.
- The glue is `src/vmm_engine.rs`: bundle → `VmSpec`, console to `console.log` or the
  terminal, the VMM's `log` output to the run log (`FERRO_VMM_LOG` sets the level).

## M4: networking ✅

- virtio-net (MAC and link status features; no offloads yet), with frames for the guest
  delivered from the backend's own thread.
- A backend trait (`net::NetBackend`) and a libslirp backend: user-mode NAT with DHCP, DNS,
  IPv6 and port forwards, loaded with `dlopen` from the libslirp Ferro ships with QEMU.
- The Ferro engine gives NAT VMs the card, with the stable MAC address from the VM's
  config, and a fresh NAT on every boot.
- Ad hoc signed builds (the cargo runner, `bundle.sh` without an identity) leave the app
  off the hardened runtime, as they already did for QEMU: its library validation needs a
  Team ID to load libslirp. Developer ID builds keep it.

## M5: display and input ✅

- virtio-gpu in 2D mode: 2D resources backed by guest pages, transfers and flushes into a
  `display::Screen` that outlives each boot, with a cap on host memory per guest. The
  guest's resolution follows the host: `Screen::set_size` raises a display event and the
  guest re-reads the display info, as on a monitor hot-plug.
- virtio-input: a keyboard and an absolute tablet (three buttons, both wheels), so the
  pointer needs no capture. `VmHandle` gains `key`, `mouse_move`, `mouse_button` and
  `scroll`.
- `DeviceWaker` lets other threads (the window, the network backend) make a transport
  process a queue or report a config change; the network card uses it too.
- virtio-mmio reports no shared memory regions as the spec says (all ones). Linux's
  virtio-gpu wouldn't probe without that.
- The Ferro engine opens a window unless headless: the VM runs on its own thread, the view
  shows the screen through its layer, sends keys (a macOS to Linux key code table) and the
  pointer, and resizes the guest to the window. Machine ▸ Shut Down and Force Stop, and
  closing the window asks first, as with the other engines.
- `examples/display_smoke.rs` boots a kernel with a display, types on the keyboard and
  saves the screen, to check the devices on a real guest.
- Not yet: the guest's own cursor image (the host pointer is shown), EDID, and copying the
  frame without a CPU copy (IOSurface).

## M6: shared folders ✅

- virtio-fs, with a FUSE server (`fs/`) written for the VMM: lookups and attributes,
  create, read, write, truncate, chmod and timestamps, directories, rename (with
  `RENAME_NOREPLACE` and `RENAME_EXCHANGE`), hard and symbolic links, statfs and lseek.
  Extended attributes and locks answer `ENOSYS`, so the guest's kernel handles locks
  itself and skips xattrs.
- A virtual root listing each shared directory by name, read-only or not, as Apple's
  `VZMultipleDirectoryShare` does, under the same tag (`ferro`), so the same
  `mount -t virtiofs ferro /mnt` works on the Apple and Ferro engines.
- Confinement: host calls are always relative to an open directory of the share, with
  single-component names and no symlink following, so guest-made symlinks can't reach
  outside. Only regular files can be opened, so the guest can't make the VMM block on a
  FIFO or device.
- Translation from macOS to Linux of error numbers, open flags and device numbers.
- Requests run on the vCPU thread that queued them. Not yet: DAX (mapping files into the
  guest), a thread pool for requests, and mapping host file owners to guest users.

## M7: firmware boot ✅

- `Boot::Firmware`: EDK2's `ArmVirtQemu` (the build Ferro ships with QEMU) runs from flash
  at address 0, with the device tree at the start of RAM.
- CFI flash with Intel's command set: the code bank mapped executable, the variable bank
  mapped read-only in read-array mode and trapped while taking commands, with writes kept
  in the VM's variable file. The hypervisor gains `MemoryMapper` for mapping such regions
  at run time.
- QEMU's `fw_cfg` with DMA, serving `bootorder` so an attached installer ISO boots first
  and the system disk after it, while the firmware keeps its own boot entries.
- ramfb, so the firmware's logo, boot menu and GRUB show on the screen until Linux's
  virtio-gpu takes over.
- An empty PCIe host bridge (ECAM), as on QEMU's virt board, which EDK2's boot order code
  needs, and where PCI devices will go.
- The Ferro engine boots through UEFI when no kernel is set, with the firmware's variables
  in `ferro-vars.fd` in the bundle.
- Tested by installing Alpine from its ISO onto the virtual disk and booting the installed
  system from it.
- Not yet: a keyboard in the firmware and GRUB (EDK2 drives USB keyboards, not virtio
  ones, so menus take input from the serial console), and Secure Boot (M9).

## M8: suspend and snapshots

- Pause every vCPU, save registers, GIC and device state and guest RAM to the bundle,
  and restore them, the same way the other engines support **Suspend**.

## M9: Windows on ARM

- ACPI tables instead of a device tree, NVMe for the system disk, an emulated TPM 2.0,
  UEFI Secure Boot, and USB HID keyboard and mouse, which Windows has drivers for out of
  the box.

## M10: the rest

- virtio-snd through Core Audio, clipboard sharing through the SPICE agent protocol,
  nested virtualization on M3 and newer Macs (macOS 15), and 3D graphics through
  virtio-gpu's Venus path to Metal.
