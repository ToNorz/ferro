<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/ferro-mark-dark.svg">
    <img src="assets/logo/ferro-mark.svg" alt="Ferro" width="72">
  </picture>
</p>

<h1 align="center">Ferro</h1>

<p align="center">
  A fast, native virtual machine app for Apple Silicon Macs.<br>
  Written in Rust, with VMs running on Apple's own hypervisor, plus QEMU for x86 emulation.
</p>

<p align="center">
  <a href="#license"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue"></a>
  <img alt="Platform: macOS 14+ on Apple Silicon" src="https://img.shields.io/badge/macOS-14%2B%20·%20Apple%20Silicon-lightgrey">
  <img alt="Rust 1.88+" src="https://img.shields.io/badge/rust-1.88%2B-orange">
</p>

---

Ferro is in the spirit of UTM and Parallels. VMs run on **Virtualization.framework**, the
hypervisor built into macOS (the same one UTM's "Apple Virtualization" mode uses), so they
get near-native speed with no QEMU and no kernel extensions. The interface is built with
**[GPUI](https://www.gpui.rs)**, Zed's GPU-accelerated UI framework.

For what Apple's framework can't run, such as x86_64 Windows and Linux, Ferro has a second
engine: it drives **QEMU** (installed separately), emulating x86 machines and running ARM64
guests on Hypervisor.framework.

## Features

- **Linux guests**: boot any ARM64 installer ISO: Ubuntu, Fedora, Debian, Kali, Alpine…
- **macOS guests**: Ferro downloads Apple's latest restore image and installs it, with live progress.
- **Windows guests**: Windows 11 on ARM natively (experimental), or x86 Windows 10/11 emulated.
  Ferro handles Windows 11's TPM and Secure Boot checks for you.
- **x86_64 emulation**: Linux and Windows VMs can be x86_64, run on QEMU. Expect them to be
  much slower than ARM64 guests.
- **Library window**: every VM with its live status. Start, shut down, suspend, force stop, clone, delete.
- **Snapshots**: instant copies of a stopped or suspended VM, including its suspended session.
  Restore or delete them from the VM page.
- **Suspend and resume**: save the whole machine to disk and pick up exactly where you left off.
- **Any disk size**: disks are sparse, so they only use the space the guest writes. Grow them later.
- **A native window per VM** that resizes the guest's display to fit, at a readable size on
  Retina screens. Full screen hides the menu bar and Dock entirely.
- **Easy on memory**: VMs hand memory back to macOS when it runs low.
- **Instant clones** that share disk space until they diverge.
- **Settings** for CPUs, memory, display, networking, shared folders, sound, microphone,
  clipboard sharing, Rosetta and nested virtualization.
- **In-app updates**: when a new release is out on GitHub, the library window offers to
  install it and restart, with running VMs left running. It asks GitHub's public releases
  API and sends nothing about you or your VMs.
- **Isolation**: each VM runs in its own process, so a crashing guest can't take down the app
  or other VMs, and VMs keep running if you quit the app.

## Install

### Download

Download `Ferro-<version>-arm64.dmg` from the
[latest release](https://github.com/tonorz/ferro/releases/latest), open it and drag Ferro
to Applications. A `.zip` is there too, and `SHA256SUMS` lets you check the download:
`shasum -a 256 -c SHA256SUMS`.

If a release says it isn't notarized, macOS blocks the first launch. Open it once from
**System Settings → Privacy & Security → Open Anyway**, or run:

```sh
xattr -dr com.apple.quarantine /Applications/Ferro.app
```

### Build from source

You need an Apple Silicon Mac on macOS 14 or newer, and Rust 1.88 or newer
(`brew install rust` works). Full Xcode isn't required: Ferro compiles its Metal shaders
at runtime.

```sh
git clone https://github.com/tonorz/ferro.git
cd ferro
scripts/bundle.sh                 # builds and signs target/release/Ferro.app
open target/release/Ferro.app
```

## Using Ferro

1. Click **+** (or press ⌘N), pick **Linux**, **Windows** or **macOS**, then set the name,
   CPUs, memory and disk size. For Linux and Windows, also pick the architecture (ARM64 or
   x86_64) and, for ARM64, the engine.
2. **Linux:** choose an ARM64 installer ISO, press **Create**, then **Start**, and install as
   usual in the VM's window. Afterwards, **Eject** the ISO under *Boot*.
3. **Windows:** choose a Windows installer ISO from Microsoft (ARM64 for native speed, x64 for
   emulation), press **Create**, then **Start**, and press a key when the VM's window asks to
   boot from the installer. Afterwards, **Eject** the ISO under *Boot*. See
   [Windows](#windows) below.
4. **macOS:** press **Download & Install**. The sidebar shows the progress. The restore image
   is about 15 GB and is cached in `~/Library/Caches/Ferro`.

Closing a VM's window asks whether to shut it down, suspend it or force it off.

| Shortcut | In a VM's window |
|---|---|
| ⌃⌘F | Enter or leave full screen |
| ⌥⌘P | Pause or resume |
| ⌥⌘Z | Suspend to disk |
| ⌥⌘S | Shut down (press again to force) |
| ⌥⌘. | Force stop |
| ⌥⌘K | Capture system keys such as ⌘Tab for the guest (off by default) |

### Windows

- **Windows 11 setup** needs a TPM and Secure Boot, which these VMs don't have. While an
  installer ISO is attached, Ferro attaches a small extra drive holding an
  `autounattend.xml` that sets Microsoft's `LabConfig` switches to skip those checks, plus
  `BypassNRO`, so you can make a local account without a network. Setup still asks you
  everything else.
- **Drivers:** Windows has no drivers for virtio devices. Attach the
  [virtio-win](https://github.com/virtio-win/virtio-win-pkg-scripts/blob/master/README.md)
  ISO under *Boot ▸ Driver ISO* and install it in the guest for networking (on ARM) and
  shared folders.
- **Engines:** on Apple's framework, Windows on ARM is experimental: it gets a basic display
  without a GPU driver, and no sound. If setup doesn't start, switch *Boot ▸ Engine* to
  QEMU. x86 Windows always runs on QEMU, emulated.

### Emulation and the QEMU engine

x86_64 VMs, and ARM64 VMs set to the QEMU engine, need QEMU:

```sh
brew install qemu        # or: sudo port install qemu
```

Ferro looks in `/opt/homebrew/bin`, `/usr/local/bin`, `/opt/local/bin` and your `PATH`.
Set `FERRO_QEMU_DIR` to use another QEMU. QEMU opens its own window for the VM. Use Ferro's
**Shut Down**, **Suspend** and **Force Stop**: closing QEMU's window turns the VM off at once.

- ARM64 guests run on Hypervisor.framework at near-native speed. x86_64 guests are
  emulated, so they run many times slower. That's fine for older software and light use.
- Networking is QEMU's private NAT: the guest is 10.0.2.15 and reaches the Mac at 10.0.2.2.
  Unlike the Apple engine, that includes services listening only on the Mac's localhost.
- Shared folders work for Linux guests over 9p: `sudo mount -t 9p -o trans=virtio <folder> /mnt`.
- Suspend saves the machine to the bundle. Windows on ARM under QEMU can't be suspended:
  its NVMe disk controller can't be saved.

### Snapshots

On the VM page, **Take Snapshot** saves the VM's disk, firmware and settings. A snapshot of a
suspended VM also keeps its running session. Snapshots are instant and share space with the
VM's disk until it changes. Shut down or suspend the VM before taking or restoring one.

### Inside the guest

- **Shared folders (Linux):** `sudo mount -t virtiofs ferro /mnt`. Each shared folder is a
  subfolder there. macOS guests mount shares automatically at `/Volumes/My Shared Files`.
- **Clipboard (Linux):** install `spice-vdagent`; it needs a desktop session.
- **Rosetta (Linux):** turn it on under *Integration* (Ferro can install Rosetta for you), then
  in the guest run `mount -t virtiofs rosetta /mnt/rosetta` and register
  `/mnt/rosetta/rosetta` with binfmt.
- **More disk:** type a new size and press **Grow Disk**, then grow the partition in the
  guest, for example `sudo growpart /dev/vda 2 && sudo resize2fs /dev/vda2`.

## Security

Guests on the Apple engine are isolated by Virtualization.framework. Guests on the QEMU
engine are isolated by QEMU, which runs as your user without an app sandbox and has a
larger attack surface, so prefer the Apple engine for guests you don't trust. What a
guest can reach on your Mac depends on its settings:

- **Networking** (on by default) gives the internet and any service on your Mac that listens
  on all interfaces.
- **Clipboard sharing** (on by default) lets the guest read what you copy. Turn it off for
  guests you don't trust.
- **Shared folders** are writable unless you mark them read-only.
- **On the QEMU engine, networking** also reaches services that listen only on your Mac's
  localhost (as 10.0.2.2). Turn networking off for untrusted guests on QEMU.
- **Windows guests** have no TPM or Secure Boot, so BitLocker with a TPM and other
  features built on them aren't available inside the guest.
- **Saved states** (a suspended VM) are loaded by the hypervisor on resume. Don't resume a
  VM bundle someone else gave you; discard its saved state first.

VM files are readable only by your account. See [SECURITY.md](SECURITY.md) for the full
security model and how to report a vulnerability.

## How it works

```
src/
  main.rs       Entry point: opens the app, or runs an internal child task (below)
  gui/          The GPUI app
    mod.rs        App setup, state, 2 Hz refresh from disk, VM actions, macOS install jobs
    sidebar.rs    VM list
    detail.rs     VM page: controls and settings
    create.rs     New VM page
    widgets.rs    Setting cards, steppers, banners, progress page
  manager.rs    VM operations: create, start, signal, clone, delete, resize, snapshots, IP lookup
  machine.rs    VmConfig -> VZVirtualMachineConfiguration (all the virtual devices)
  runner.rs     Runs one VM: AppKit window, full screen, menus, memory balloon, suspend/resume
  macos.rs      macOS guests: restore image download, platform setup, installer, progress protocol
  windows.rs    Windows guests: the setup disk that gets Windows 11 past its TPM checks
  qemu.rs       The QEMU engine: finds QEMU, builds its command line, controls it over QMP
  kernel.rs     Unpacks gzip / EFI-zboot Linux kernels for direct kernel boot
  bundle.rs     VM bundles on disk, run locks, sparse disks, APFS clones
  config.rs     VmConfig, stored as config.json
```

**One process per VM.** GPUI owns the app's main thread and run loop, and each VM needs its
own AppKit window for Apple's `VZVirtualMachineView`. So the app re-launches its own binary
to do that work:

| Child process | What it does |
|---|---|
| `ferro --run <name> [--recovery] [--fresh] [--headless]` | Runs one VM in its own window (or headless with a serial console), or runs QEMU for it |
| `ferro --install-macos <name> <ipsw\|latest> <cpus> <mem-MiB> <disk-bytes>` | Installs macOS and streams `@phase` / `@progress` / `@done` / `@error` lines back to the app |
| `ferro --install-rosetta` | Installs Rosetta for Linux |

Each VM process holds an exclusive `flock` on its bundle, so a VM can't be started twice
and corrupt its disk. The app controls running VMs with signals: SIGTERM asks the guest to
shut down, SIGUSR1 suspends it, and SIGUSR2 forces it off. For QEMU VMs, `ferro --run` starts
QEMU as its child and turns these signals into QMP commands over a private Unix socket.

**VM bundles** live in `~/Library/Application Support/Ferro/VMs/<name>.ferrovm/`. Each one
holds `config.json`, `disk.img` (a sparse raw image), the EFI variables or macOS platform
files, a machine identifier, any saved state, `snapshots/`, and `console.log` (the serial
console). Set `FERRO_HOME` to keep VMs somewhere else.

**Signing.** Virtualization.framework only runs binaries signed with the
`com.apple.security.virtualization` entitlement. `cargo run` signs the binary through
`scripts/sign-and-run.sh` (set as cargo's runner in `.cargo/config.toml`).

**GPUI version.** Ferro uses `gpui-kit` 0.11 (GPUI `gpui-pre` 0.3.14). Version 0.12 uses
`str::trim_prefix`, which is still unstable in Rust 1.99.

## Limitations

- x86_64 guests are emulated by QEMU, so they're much slower than ARM64 guests. For x86
  *programs* inside an ARM64 Linux guest, Rosetta is far faster.
- Windows on Apple's Virtualization framework is experimental: no GPU or sound drivers.
- Ferro doesn't ship QEMU; install it yourself to use emulation.
- Bridged networking needs an entitlement only Apple can grant, so only NAT is offered.
- No USB device passthrough, and no live snapshots: suspend or shut down a VM to snapshot it.

## Contributing

Contributions are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, checks and
the release process, and [CHANGELOG.md](CHANGELOG.md) for what has changed. Please follow
the [code of conduct](CODE_OF_CONDUCT.md).

## License

Ferro is licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

at your option. Unless you state otherwise, any contribution you submit for inclusion in
Ferro is licensed as above, without any additional terms or conditions.

The Ferro name and logo (`assets/`) identify this project; please don't use them in a way
that suggests your fork or product is the official Ferro.
