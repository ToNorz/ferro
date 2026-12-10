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
| M8 | Suspend to disk and snapshots | ✅ Done |
| M9 | Windows on ARM: ACPI, NVMe, TPM 2.0, Secure Boot | ⏳ 9a–9c done, 9d to do |
| M10 | Audio, clipboard, nested virtualization, 3D graphics | ⏳ In progress (10a, 10b done, 10c in part) |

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

## M8: suspend and snapshots ✅

- `VmHandle::pause`, `resume`, `save_state` and `suspend`, and `Vm::restore`. Pausing
  stops every vCPU at the top of its run loop, where its own thread records its registers
  (general, FP/SIMD, and the EL0/EL1 system registers Hypervisor.framework exposes); vCPUs
  that are off or not yet started keep their power state, and wait out the pause.
- A versioned state file (`snapshot`): vCPUs, the GIC, every device by bus address with a
  kind tag (a VM whose devices changed since is refused, not misread), the guest counter,
  and RAM without its zero chunks. Saving writes a temporary file and renames it.
- Device state for the GIC, PL011, PL031, PL061, flash, `fw_cfg` (and ramfb through it),
  virtio transports and queues, the GPU (resources and scanout), input, and the
  shared-folder server, which looks its nodes up again and reopens the guest's files.
- The guest's virtual counter carries on from where it was saved, so its timers don't
  jump. Its wall clock (the PL031) follows the host's, as a real machine's would.
- The Ferro engine suspends on SIGUSR1 (the app's **Suspend**) to `state.vzvmsave`, as
  the other engines do, so snapshots of a suspended VM keep its session; the next start
  resumes it. The window gains **Pause** and **Suspend to Disk**.
- Not saved: network connections (the NAT starts afresh; the guest keeps its address) and
  input or frames in flight.
- Tested on the installed Alpine: suspended mid-session and resumed into the same shell,
  in a window (the screen comes back as it was) and with networking.

## M9: Windows on ARM

Done in stages, each tested before the next:

- **9a, ACPI tables ✅**: `arch::aarch64::aml` (an AML encoder) and `arch::aarch64::acpi`
  build a DSDT (CPUs, the PL011, every virtio-mmio slot as `LNRO0005`, the PCIe host
  bridge with `_PRT` and `_OSC`), FADT (hardware-reduced, PSCI over HVC), MADT (GICv3),
  GTDT, SPCR and MCFG, handed to EDK2 through `fw_cfg` with QEMU's table-loader script.
  `FirmwareSpec::acpi` turns them on; the Ferro engine does for Windows guests, or any guest
  with `FERRO_VMM_ACPI=1`. Tested by booting the installed Alpine with ACPI and no device
  tree.
- **9b, PCI devices and NVMe ✅**: `devices::pci` routes ECAM to each device's type 0
  configuration header (IDs, class, command, BARs sized and placed by the firmware or
  Linux), and one bus region over the PCIe memory window forwards accesses to whichever
  BAR holds them, so BARs can move. INTx is swizzled onto four SPIs. `devices::nvme` is an
  NVMe 1.4 controller: admin and I/O queue pairs, PRP lists, Identify, queue
  creation, Read, Write and Flush, phase-tagged completions and INTx. `VmSpec::nvme`
  adds NVMe disks, and `FirmwareSpec::boot_order` can name them (EDK2's
  `pci8086,5845` boot path). The Ferro engine puts the system disk on NVMe for Windows,
  or with `FERRO_VMM_NVME=1`. Tested with EDK2 (boots the installed Alpine's GRUB from
  NVMe) and Linux's own NVMe driver (mount, 64 MiB written and read back, interrupts).
- **9c, USB: keyboard and tablet ✅**: `devices::xhci` is an XHCI controller on PCIe with
  USB 2.0 ports: command, transfer and event rings, device and endpoint contexts (enable
  slot, address device, configure and evaluate, reset and stop endpoint, set dequeue),
  port reset and change events, control transfers and transfer descriptors on bulk and
  interrupt endpoints, and INTx. `devices::usb` has the device interface and HID devices:
  a boot keyboard and an absolute tablet, fed by `VmHandle`. `VmSpec::usb_input` uses them
  instead of virtio-input; the Ferro engine does for firmware-booted VMs, since EDK2 drives
  USB keyboards. Tested: EDK2 enumerates both and takes typing in its Shell, and Linux takes
  typing on its console. Quirk found: with a display and no `bootorder`, EDK2 waits at its
  logo; the engine always gives one.
- **9c, USB storage ✅**: `devices::usb_storage` is a read-only USB DVD drive: mass
  storage with the bulk-only transport, SCSI/MMC with 2048-byte sectors (inquiry,
  capacity, reads served from the image as the host takes them, TOC, configuration and
  event status, sense). `VmSpec::usb_storage` attaches ISOs that way, and
  `BootDevice::UsbDvd` boots them (EDK2's `usb@…/storage@…` path). The Ferro engine does
  for Windows guests, or with `FERRO_VMM_USB_ISO=1`. Tested: EDK2 boots the Alpine ISO
  from it, and Linux finds it as `/dev/sr0` and runs the live system from it.
- 9d, Windows: interrupt delivery as Windows wants it (MSI, likely through a GIC ITS), and
  whatever the installer turns up. TPM 2.0 and Secure Boot last: Ferro's setup disk
  already gets the Windows 11 installer past those checks.

Originally planned:

- ACPI tables instead of a device tree, NVMe for the system disk, an emulated TPM 2.0,
  UEFI Secure Boot, and USB HID keyboard and mouse, which Windows has drivers for out of
  the box.

## M10: the rest

Done in stages, like M9:

- **10a, audio ✅**: `devices::virtio::sound` is a virtio-snd card: a playback stream and,
  with `SoundSpec::input`, a recording stream (mono or stereo; S16, S32 or float; 8 to
  96 kHz), set up over the control queue as the spec's state machine has it (set
  parameters, prepare, start, stop, release). Playback transfers are handed to the host at
  once but returned to the guest only once played, and recording transfers once filled,
  so the guest's position in a stream follows the host's audio clock. `audio` has the
  backend interface (`AudioBackend`, `HostStream`) and `audio::CoreAudio`, which plays and
  records through AudioToolbox audio queues on the Mac's default devices. Host progress
  reaches the queues through the card's worker thread and its `DeviceWaker`. `VmSpec::sound`
  adds the card; the Ferro engine does when the VM's **Sound** setting is on, with the
  microphone when **Microphone** is (the app gains the audio-input entitlement for that).
  Suspend saves each stream's state and the transfers in flight; on resume the streams
  are reopened and the saved playback is played again from the guest's buffers, at the
  stream's pace (returning a whole buffer at once looks to ALSA like no progress, and it
  gives up after about a buffer's time).
  Also: `DeviceWaker` work from other threads now waits for the VM to run (a machine-wide
  `WorkGate`, closed until `Vm::run` and while paused), so nothing touches a queue before a
  restored VM's RAM is back, or while a paused VM is being saved.
  Tested on the installed Alpine (`virtio_snd`): `aplay` of 2 to 6 second clips in S16
  stereo and mono, 44.1 and 48 kHz, and float takes their length (+0.1 to 0.3 s to start),
  and a 10-second clip suspended 3 seconds in finishes cleanly after resuming. Recording
  is covered by the unit tests only so far: on a real Mac it needs microphone permission.
- **10b, clipboard ✅**: `devices::virtio::console` is a virtio-console with the multiport
  feature and one named port, set up over its control queues (device ready, port added,
  port ready, named, host end open) and served by a `PortBackend`. `clipboard::Clipboard`
  is that backend for `com.redhat.spice.0`, the port `spice-vdagent` uses (as Apple's
  framework does): it plays the SPICE client's part of the agent protocol (chunks of
  messages; capabilities, clipboard grab, request, data), sharing text on demand both
  ways, with CRLF line ends converted for guests that ask. Text the guest copies is
  fetched at once for `take_guest_text`; `set_host_text` offers the host's. The sound
  card's worker thread became `virtio::QueueWorker`, which the console uses too (a
  request on one queue is answered on another). `VmSpec::clipboard` adds the console; the
  Ferro engine does when the VM's **Clipboard** setting is on, and keeps the clipboard in
  step with the Mac's pasteboard by polling it four times a second (on the window's run
  loop, or a thread of its own when headless; `FERRO_PASTEBOARD` names another pasteboard,
  for tests). Suspend saves the agent's protocol state, so the clipboard works straight
  after resuming.
  Tested on the installed Alpine with Xvfb, `spice-vdagentd`, `spice-vdagent` and `xclip`:
  the guest pastes what the Mac had at boot and what it copies later, the Mac gets what
  the guest copies, and both still work after a suspend and resume in a new process.
  Only text is shared so far, not images or files.
- **10c, nested virtualization**, in two parts:
  - **Hypervisor.framework's GIC ✅**: nested guests can only take interrupts through the
    framework's in-kernel GICv3 (macOS 15), so the VMM can now use it in place of its own
    (`VmSpec::gic`, `GicKind::Hypervisor`; `hypervisor::KernelGic`, created with
    `Hypervisor::create_gic`). Its functions are looked up with `dlsym`, so Ferro still
    loads on macOS 14, where the emulated GIC stays. Device interrupts go to
    `hv_gic_set_spi`; the GIC's registers, the timer's interrupts and `WFI` stay in the
    kernel. vCPUs are created in index order, each with its MPIDR set before the next, and
    none runs until all exist: the framework gives out redistributors in creation order
    (found the hard way: about one firmware boot in three hung, with vCPU 0's timer
    interrupt enabled on vCPU 1's redistributor). Suspend saves the GIC's state and each
    vCPU's ICC registers (the state file format is now version 2). The Ferro engine uses
    it whenever the Mac has it (`FERRO_VMM_GIC=emulated` or `hv` to choose).
    Tested on an M2 with the installed Alpine: firmware boots (15 in a row), with the
    device tree and with ACPI, 2 and 4 vCPUs (timer and IPIs on each), disk, network and
    sound interrupts, and suspend and resume. 4 KiB direct disk reads are 3 to 4 times
    faster than with the emulated GIC.
  - **EL2 (written, not yet run)**: `Hvf::with_el2` creates the VM with EL2 when
    `hv_vm_config_get_el2_supported` says the Mac can (an M3 or newer); `VmSpec::nested`
    starts vCPUs at EL2h, calls PSCI by SMC, and names the GIC's maintenance interrupt in
    the device tree and the MADT. The Ferro engine does when the VM's **Nested
    virtualization** setting is on, now shown for the Ferro engine too. On the M2 it's
    refused with a clear message, as it should be; running KVM in a guest needs an M3 or
    newer Mac to test. Saving a nested VM is refused until its EL2 state is saved too.
- 10d, 3D graphics: virtio-gpu's Venus path to Metal.
