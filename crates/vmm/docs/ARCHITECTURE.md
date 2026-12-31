# Architecture

How `ferro-vmm` turns Hypervisor.framework's vCPUs and memory mapping into a machine that
boots Linux.

## The layers

```
┌───────────────────────────────────────────────────────────────┐
│ Ferro: src/vmm_engine.rs                                      │  VmConfig → VmSpec, signals,
│                                                               │  reboot loop, console
├───────────────────────────────────────────────────────────────┤
│ vm.rs        builds the machine, starts one thread per vCPU,  │
│              collects the exit reason                         │
│ vcpu.rs      run loop: run the guest, decode the exit, act    │
├──────────────────────────┬────────────────────────────────────┤
│ devices/                 │ arch/aarch64/                      │
│  bus, irq                │  esr     why the guest exited      │
│  gic   (GICv3)           │  sysreg  system register IDs       │
│  pl011 pl031 pl061       │  psci    CPU on/off, power         │
│  virtio (mmio, blk, fs,  │  timer   virtual timer helpers     │
│   gpu, input, net, rng,  │                                    │
│   sound, console)        │                                    │
│                          │  linux   Image loading             │
│                          │  fdt     the device tree           │
├──────────────────────────┴────────────────────────────────────┤
│ hypervisor/  Hypervisor + Vcpu traits                         │
│   hvf/       Hypervisor.framework (macOS, Apple Silicon)      │
│   mock.rs    scripted vCPUs (tests)                           │
├───────────────────────────────────────────────────────────────┤
│ net/         network backends: libslirp user-mode NAT         │
│ audio/       audio backends: Core Audio                       │
│ clipboard.rs the SPICE agent protocol, for clipboard sharing  │
│ display.rs   the guest's screen and input, for the host window│
│ fs/          shared folders: FUSE server for virtio-fs        │
│ memory.rs    guest RAM          layout.rs   the memory map    │
└───────────────────────────────────────────────────────────────┘
```

Only `hypervisor/hvf` talks to Apple's frameworks. Everything above the trait is ordinary
Rust, which is what makes the rest testable on Linux.

## The machine

The guest sees a small ARM64 machine, laid out like QEMU's `virt` board so guest kernels
need nothing special:

| Guest physical address | Size | What | Interrupt (SPI) |
|---|---|---|---|
| `0x0000_0000` | 64 MiB | Flash bank 0: firmware code (firmware boot) | |
| `0x0400_0000` | 64 MiB | Flash bank 1: firmware variables (firmware boot) | |
| `0x0800_0000` | 64 KiB | GICv3 distributor | |
| `0x080A_0000` | 128 KiB per vCPU | GICv3 redistributors | |
| `0x0900_0000` | 4 KiB | PL011 serial port (`ttyAMA0`) | 1 |
| `0x0901_0000` | 4 KiB | PL031 real-time clock | 2 |
| `0x0902_0000` | 24 B | QEMU `fw_cfg` (firmware boot) | |
| `0x0903_0000` | 4 KiB | PL061 GPIO (power button on line 3) | 7 |
| `0x0A00_0000` | 32 × 512 B | virtio-mmio slots | 16 + slot |
| `0x1000_0000` | 752 MiB | PCIe memory window (no devices yet) | 3–6 (INTx) |
| `0x3EFF_0000` | 64 KiB | PCIe I/O window | |
| `0x3F00_0000` | 16 MiB | PCIe ECAM, buses 0–15 | |
| `0x4000_0000` | guest RAM | RAM | |

The constants are in `layout.rs`, and `arch/aarch64/fdt.rs` describes exactly this to the
guest. Changing one without the other is caught by the device tree tests.

On Apple Silicon, `GuestMemory` pairs `hv_vm_allocate` with `hv_vm_deallocate`.
This lets macOS charge a page once when the host fills it (for example during
restore or a disk read) and the guest later writes to it. Mapping it into the
guest with `hv_vm_map` is a separate step. Other platforms use anonymous `mmap`.
Run `cargo test -p ferro-vmm --test ram_accounting -- --ignored --nocapture`
on an Apple Silicon Mac to measure both writes and the subsequent release.

Inside RAM, `arch/aarch64/linux.rs` places the kernel at the start of RAM plus the
`text_offset` from its header, the device tree in the last 2 MiB, and the initrd just
below the device tree.

## Threads

```
main thread ─── Vm::run ─┬─ vCPU 0 thread: create vCPU, boot, run loop
                         ├─ vCPU 1 thread: create vCPU, wait for PSCI CPU_ON, run loop
                         ├─ …
                         ├─ (with a network) net-slirp thread: poll loop over libslirp
                         ├─ (with sound) virtio-snd thread: returns played and recorded
                         │  transfers when Core Audio's queue threads say so
                         └─ (with a clipboard) virtio-console thread: delivers control
                            replies and the agent's messages to the guest
```

Device threads like the last two are `virtio::QueueWorker`s: poking one only flags work,
and the thread processes the device's queues through its `DeviceWaker`.

- Hypervisor.framework requires a vCPU to be created, run and destroyed on the same
  thread, so each vCPU owns a thread for its whole life. The `Vcpu` trait objects are
  deliberately not `Send`.
- Device models live behind `Mutex`es and run on whichever vCPU thread touched them.
  Device work is short (a register access, a disk request), so this keeps the design
  simple with no separate event loop. Backends that produce work on their own get a
  thread: the network backend (`net/slirp.rs`) owns libslirp, which isn't thread-safe,
  and runs a `poll` loop over its sockets, its timers and a wake-up pipe the vCPUs write
  to when the guest sends a frame.
- Another thread (Ferro's signal handler, say) controls a running VM through a
  `VmHandle`: press the power button, force it off, feed console input.

## The run loop

Each vCPU repeats:

1. Tell the vCPU whether its IRQ line is asserted (the GIC knows).
2. `hv_vcpu_run` until the guest exits.
3. Act on the exit:

| Exit | Meaning | What happens |
|---|---|---|
| Data abort, lower EL | The guest touched an address with no RAM behind it: a device register | Decode size, register and direction from the syndrome, route it through the MMIO bus, write back the result, step over the instruction |
| System register trap | An `ICC_*` GIC CPU interface register, or one Hypervisor.framework doesn't handle | The GIC's CPU interface handles `ICC_*`; anything else reads as zero and ignores writes |
| `HVC` / `SMC` | A PSCI call | CPU on/off, affinity info, power off, reset |
| `WFI` | The guest has nothing to do | Sleep until the guest's timer deadline or until something kicks the vCPU |
| Virtual timer | The guest's timer fired | Raise the timer interrupt (PPI 27) in the GIC |
| Canceled | Another thread kicked the vCPU (`hv_vcpus_exit`) | Loop: the new interrupt state or stop request is picked up |

Anything else is a guest error: the VM stops and the error says what the guest did,
where.

## Interrupts

The guest gets a GICv3 at the same addresses either way (`VmSpec::gic`): Hypervisor.framework's
own, from macOS 15, or the VMM's emulation, which works on macOS 14 too. The Ferro engine
uses the framework's whenever the Mac has it.

### Hypervisor.framework's GIC

`hypervisor::KernelGic`, made by `Hypervisor::create_gic` before any vCPU exists
(`hypervisor/hvf/gic.rs`, whose macOS 15 functions are looked up at run time so the binary
still loads on macOS 14):

- The distributor, redistributors and CPU interface never exit to the VMM, the guest's
  timer interrupts are delivered in the kernel, and a vCPU's `WFI` waits there for an
  interrupt. Devices set its SPIs (`hv_gic_set_spi`) from any thread. That makes
  interrupt-heavy work several times faster: 4 KiB direct reads from a virtio disk went
  from 70 to 100 MB/s to 315 to 340 MB/s.
- Its topology is fixed once a vCPU runs, and it gives out redistributors in the order
  vCPUs are created, while guests find theirs by MPIDR affinity. So vCPUs are created one
  after another in index order, each setting its MPIDR before the next, and none runs
  until all exist (`Machine::wait_to_create_vcpu`, `Machine::vcpus_created`). Created out
  of order, vCPU 0 got vCPU 1's redistributor and firmware never saw its timer.
- Suspend saves its state (`hv_gic_state`) and each vCPU's `ICC_*` registers; on resume
  the state goes back once every vCPU exists, before any runs.
- It's the only GIC that can give a guest hypervisor a virtual GIC (ICH registers), so
  nested virtualization needs it.

### The VMM's GIC

`devices/gic` emulates a GICv3:

- The **distributor** and **redistributors** are MMIO devices like any other.
- The **CPU interface** is system registers (`ICC_IAR1_EL1`, `ICC_EOIR1_EL1`,
  `ICC_PMR_EL1`, …). Hypervisor.framework traps them, and the run loop hands them to the
  GIC.
- After every change the GIC works out, for each vCPU, whether an enabled, pending
  interrupt beats the vCPU's priority mask and running priority. If a vCPU's line goes up,
  the GIC kicks it: `hv_vcpus_exit` if it's running, its doorbell if it's in `WFI`.
- Devices raise interrupts through `IrqLine`s, which are just a GIC handle and an
  interrupt number. All device interrupts are level-triggered.

## Time

- The guest's virtual counter is the host's counter (`mach_absolute_time`) minus an
  offset taken at boot, so the guest's clock starts near zero.
- The guest programs its virtual timer directly. With Hypervisor.framework's GIC, the
  kernel delivers its interrupt. With the VMM's, when it fires, Hypervisor.framework
  masks it and exits; the VMM raises PPI 27. After each exit while it's masked, the VMM
  checks whether the guest has dealt with it (`CNTV_CTL_EL0`), lowers the interrupt and
  unmasks the timer, the same scheme QEMU uses.
- On `WFI`, the vCPU thread sleeps until the timer's deadline, converted from counter
  ticks to host time, or until it's kicked.
- Wall-clock time comes from the PL031, which reads the host's clock.

## virtio

`devices/virtio` implements virtio 1.x over MMIO (transport version 2):

- `queue.rs`: split virtqueues, with validation of every index and length the guest
  supplies, loop detection, and indirect descriptor tables. `ChainReader` and
  `ChainWriter` read and write across a chain's buffers as if they were one.
- `mmio.rs`: the transport registers, feature negotiation and the interrupt status
  register.
- `block.rs`, `console.rs`, `fs.rs`, `gpu.rs`, `input.rs`, `net.rs`, `rng.rs`, `sound.rs`:
  the devices. A device implements `VirtioDevice`: its type,
  features, queue sizes, config space and what to do when a queue is notified.

Requests are processed synchronously on the vCPU thread that notified the queue. The
exception is frames for the guest's network card: the backend's thread queues them in
`NetRx` and processes the receive queue itself, through the transport's lock, which
interrupts the guest. Frames that arrive while the guest has no free receive buffers wait
(up to 1024) until its next notify.

Work that starts outside the guest (received frames, key presses, a new resolution, audio
played or recorded) reaches a device through a `DeviceWaker`, attached to its transport
when the VM is built: it locks the transport and processes the queue, or reports a config
change, from the calling thread. It goes through the machine's `WorkGate` first, which
holds such work back until `Vm::run` starts the vCPUs (after a restore, that's once RAM is
back) and while the VM is paused (so a save sees devices and RAM hold still), and does it
when the gate opens. The gate's lock is taken before the transport's.

## Display and input

With a `display::Screen` in the spec, the VM gets three more devices: virtio-gpu, and
virtio-input as a keyboard and as a tablet.

- The GPU (`gpu.rs`) is 2D only. The guest creates resources, attaches pages of its RAM as
  their backing, and asks for rectangles to be copied into them (`TRANSFER_TO_HOST_2D`)
  and shown (`RESOURCE_FLUSH`). Flushes of the resource set as scanout 0 are copied into
  the screen's frame, converted to 32-bit little-endian XRGB, and the screen's generation
  goes up. Commands complete synchronously, so fences are returned already signalled.
- The host's window polls the generation and draws the frame. To resize, it calls
  `Screen::set_size`; the GPU sets `VIRTIO_GPU_EVENT_DISPLAY` and the transport raises a
  config change interrupt, and the guest reads the display info again.
- `Screen::splash` says whether the guest has shown nothing of its own yet in this boot,
  for the host's window to show its own splash meanwhile: from power-on, while the screen
  is black or the firmware's framebuffer still shows its logo (the first small, centred
  thing it draws; text it prints around it doesn't count), until that area changes (a boot
  menu) or the guest's virtio-gpu shows something lit. It's off for a resumed VM.
- With a screen, the serial port isn't the default console (no `/chosen/stdout-path`, no
  SPCR), so Linux makes the screen its console and a distribution's boot splash
  (Plymouth) shows, as on a PC. Without one, the serial port is.
- The input devices (`input.rs`) describe themselves in evdev terms through their config
  space. `VmHandle::key` and friends queue events, each group ending in `SYN_REPORT`, and
  wake the event queue; events wait while the guest has no buffers posted. The tablet
  reports absolute positions from 0 to `POINTER_MAX`.

## Sound

`devices/virtio/sound.rs` is a virtio-snd card with a playback stream and, optionally, a
recording stream; `audio/` has the backends. The driver sets a stream's format, prepares
it (the card opens a `HostStream` on the backend), starts and stops it, and releases it
(the host stream is closed and its transfers returned) over the control queue.

Playback transfers on the TX queue are written to the host stream straight away but held
until the host has played up to their end, then returned with their status; the guest
counts a period as played when its transfer comes back, so its position follows the
host's audio clock. Recording transfers on the RX queue are held until the host has
captured enough to fill them. Host progress happens on Core Audio's threads, which only
flag the card's worker thread; it processes the TX and RX queues through the card's
`DeviceWaker`, never from inside a Core Audio callback, so a vCPU stopping a stream (which
waits out the callbacks) can't deadlock with it.

`audio::CoreAudio` uses an AudioToolbox audio queue per stream: playback buffers are
enqueued as the guest sends them and come back once played; recording buffers are
re-enqueued as they fill, their bytes kept (up to twice the guest's buffer) until the guest
takes them. Audio queues convert the guest's format and rate to the device's.

## Clipboard

`devices/virtio/console.rs` is a virtio-console with one named port. With the multiport
feature, the driver and device set the port up over a pair of control queues (the driver
says it's ready, the device adds port 0, the driver says the port is ready, the device
sends its name and says the host end is connected), and the driver reports when a program
in the guest opens or closes it (`/dev/virtio-ports/<name>` in Linux). Bytes flow on the
port's own two queues, to and from a `PortBackend`. Control replies, and bytes the backend
has for the guest, go out from the console's worker thread, since a queue's handler can
only return buffers on its own queue.

`clipboard.rs` is the backend for `com.redhat.spice.0`, where `spice-vdagentd` talks the
SPICE agent protocol: chunks (port, size, at most 2048 bytes) carrying messages (type and
size). The VMM is the SPICE client: when the guest's agent announces its capabilities it
answers with its own (clipboard by demand), and then each side grabs the clipboard when it
copies and asks the other for the data when it pastes. The VMM asks for the guest's text
as soon as it grabs, so the host's side only polls `take_guest_text`; `set_host_text`
grabs for the host and answers the guest's requests. The Ferro engine polls the Mac's
pasteboard change count to call these, skipping the change it made itself.

## Shared folders

`devices/virtio/fs.rs` carries FUSE requests; `fs/server.rs` answers them. The root is
virtual and lists the shared directories. Every other node is a host directory, held open
(so it survives renames on the host), or a file reached through its parent directory and
name. All host calls are `*at` calls relative to an open directory of the share, with names
that are one path component and with symlinks never followed; the guest sees symlinks as
symlinks and resolves them itself. Names and attributes may be cached by the guest for one
second, so changes made on the Mac show up within that. `fs/host.rs` translates macOS error
numbers, open flags and device numbers to Linux's.

## Networking

`net/` connects the virtio-net card to a backend. The one Ferro uses is libslirp, the
user-mode TCP/IP stack behind QEMU's `-netdev user`, loaded with `dlopen` from the path the
caller gives (Ferro ships it with its QEMU). The guest gets QEMU's network: 10.0.2.15 by
DHCP, the host and gateway at 10.0.2.2, DNS at 10.0.2.3, IPv6 on fec0::/64. Its
connections become ordinary sockets in the VMM's process, so there are no privileges or
entitlements involved, and port forwards (`net::PortForward`) let the Mac reach services
in the guest. The card offers no offloads yet: the guest checksums and segments its own
traffic.

## Firmware boot

With `Boot::Firmware`, the machine boots EDK2's `ArmVirtQemu` build, which expects QEMU's
virt board; this machine's layout is that board's, so the firmware needs no changes.

- `devices/pflash.rs`: two CFI flash banks with Intel's command set. In read-array mode a
  bank is mapped into the guest (`hypervisor::MemoryMapper`), executable for the code
  bank, so the firmware runs in place and reads its variables with any instruction; stores
  trap as commands. A command that leaves read-array mode unmaps the bank so its status
  reads trap too, and returning to read-array mode maps it again. Program and erase write
  through to the variable file.
- `devices/fw_cfg.rs`: QEMU's `fw_cfg`, with DMA, serving `bootorder` (the disks to boot
  from, which EDK2 applies on every boot) and `etc/ramfb`.
- `devices/ramfb.rs` displays the firmware framebuffer configured through `etc/ramfb`.
  Linux can keep using it for text consoles after selecting an empty virtio-gpu
  scanout. The GPU takes over on its first visible update. While the desktop is
  idle, Ferro checks for fresh console output to detect virtual terminal switches.
- `devices/pci.rs`: an empty PCIe host bridge. EDK2 applies the host's boot order only if a
  PCI root bridge exists, and PCI devices will need it.
- The vCPU starts at flash address 0 with the device tree at the start of RAM, where
  ArmVirtQemu looks for it. The firmware passes the tree on to the OS it boots.

## Suspend

`vm/state.rs` pauses and saves a VM, and builds one from a saved file. A pause sets a flag
and kicks every vCPU; each stops at the top of its run loop, records its registers on its
own thread (Hypervisor.framework allows nothing else) and waits. A vCPU due to start under
PSCI waits for the pause to end, so it's saved as starting rather than half-started. With
every vCPU still, `save_state` writes the vCPUs, the GIC, each bus device's
`MmioDevice::save` (virtio transports pass on to `VirtioDevice::save`), the guest counter,
and RAM's non-zero chunks. `Vm::restore` builds the machine from the same spec as usual,
puts all of that back over it, and starts each vCPU from its saved registers instead of
from reset.

## Nested virtualization

With `VmSpec::nested`, the VM is created with EL2 (`Hvf::with_el2`, macOS 15 on an M3 or
newer) and gets Hypervisor.framework's GIC. vCPUs start at EL2h, so a Linux guest boots
as a hypervisor and can run KVM. PSCI is then called with `SMC`, since a guest at EL2
that made an `HVC` would call its own vectors; the device tree's `psci` node and the
FADT say so. The device tree's GIC node and the MADT's GICC entries name the GIC's
maintenance interrupt (PPI 9, ID 25), which KVM needs, and the timer's EL2 interrupt
(PPI 10) is already listed. Saving such a VM is refused for now (its EL2 registers and the
GIC's ICH registers aren't saved).

## Lifecycle

- `Vm::new` maps RAM, loads the kernel and initrd, builds devices, writes the device tree.
- `Vm::run` starts the vCPU threads and returns an `ExitReason` when the guest powers off
  (`PowerOff`), resets (`Reset`) or is stopped from outside (`Stopped`).
- Stopping sets a flag every vCPU checks, kicks every vCPU and rings every doorbell.
- Dropping the `Vm` unmaps RAM and destroys the Hypervisor.framework VM, so a reset can
  build a fresh one in the same process.

## Errors and safety

- Fallible APIs return `ferro_vmm::Error`, which says what failed and where (the
  Hypervisor.framework call and its error, the guest address, the file).
- The guest is untrusted. Every guest-supplied address, length and index goes through
  bounds-checked accessors in `memory.rs` and `queue.rs`; a bad one fails that request,
  not the VMM.
- `unsafe` is confined to the Hypervisor.framework bindings and the RAM mapping, each
  block with a `SAFETY` comment.

## Testing

```sh
cargo test -p ferro-vmm
```

runs on Linux and macOS and covers the decoders, the GIC, every device model, the
virtqueue, the kernel loader, the device tree, and the vCPU loop end to end against
`hypervisor::mock`, a backend whose vCPUs replay scripted exits.

To try the real backend on an Apple Silicon Mac, create a Linux VM in Ferro with a kernel
set under its boot settings, pick the **Ferro** engine, and start it. Its serial console
goes to `console.log` in the VM's bundle (or to the terminal with
`ferro --run <name> --headless`). Any ARM64 distro kernel works: for example Ubuntu's
`vmlinuz` and `initrd` from its cloud images, with `console=ttyAMA0 root=/dev/vda1`.
