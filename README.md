<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo/ferro-mark-dark.svg">
    <img src="assets/logo/ferro-mark.svg" alt="Ferro" width="72">
  </picture>
</p>

<h1 align="center">Ferro</h1>

<p align="center">
  <b>macOS, Windows and Linux, side by side on your Mac.</b><br>
  A fast, native, free virtual machine app built for Apple Silicon.
</p>

<p align="center">
  <a href="https://github.com/tonorz/ferro/releases/latest"><b>Download for Mac</b></a>
  &nbsp;·&nbsp;
  <a href="#get-started-in-a-minute">Get started</a>
  &nbsp;·&nbsp;
  <a href="#features">Features</a>
  &nbsp;·&nbsp;
  <a href="CHANGELOG.md">What's new</a>
</p>

<p align="center">
  <a href="https://github.com/tonorz/ferro/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/tonorz/ferro"></a>
  <img alt="Guests: macOS, Windows, Linux" src="https://img.shields.io/badge/guests-macOS%20·%20Windows%20·%20Linux-success">
  <img alt="Platform: macOS 14+ on Apple Silicon" src="https://img.shields.io/badge/macOS-14%2B%20·%20Apple%20Silicon-lightgrey">
  <a href="#license"><img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue"></a>
</p>

---

Need Windows for that one app? A clean Linux box to break things in? A second copy of macOS
to test a beta without risking your own? **Ferro gives you all three in a couple of clicks**,
each in its own window, running at near-native speed.

Ferro runs your VMs on the hypervisor Apple builds into macOS, so there are no kernel
extensions to install and nothing slowing your Mac down. The app itself is written in Rust
and drawn on the GPU, so it opens instantly and stays out of your way. And when you need
something Apple's hypervisor can't do, like an **x86 Windows or Linux** machine, Ferro
switches to QEMU behind the scenes and keeps the same simple controls.

It's free and open source, with no account, no subscription and no telemetry.

## Why Ferro

- ⚡ **Near-native speed.** ARM64 guests run directly on Apple's Virtualization.framework,
  the same technology behind macOS's own VM support.
- 🖥️ **Every OS you need.** macOS, Windows 11 and any ARM64 Linux, plus x86_64 Windows and
  Linux through emulation.
- 🪄 **Windows 11 without the hoops.** Ferro gets the installer past its TPM and Secure Boot
  checks for you, and lets you set up a local account without signing in.
- 🍎 **macOS in one click.** Ferro downloads Apple's latest restore image and installs it while
  you watch the progress.
- 🧊 **Pause life, pick it up later.** Suspend a VM to disk and resume exactly where you left
  off, even after a restart. Take instant snapshots before you try something risky.
- 🪶 **Light on your Mac.** Disks only take the space the guest actually uses, clones are
  free until they change, and VMs hand memory back to macOS when it runs low.
- 🛡️ **Built to stay up.** Every VM runs in its own process. A crashing guest can't take down
  the app or your other VMs, and VMs keep running even if you quit Ferro.

## Features

### Run anything

| Guest | How it runs | Speed |
|---|---|---|
| **macOS** | Apple Virtualization, installed straight from Apple's restore image (or your own `.ipsw`) | Near-native |
| **Linux (ARM64)** | Apple Virtualization, from any installer ISO: Ubuntu, Fedora, Debian, Kali, Alpine… | Near-native |
| **Windows 11 on ARM** | Apple Virtualization (experimental), or QEMU with hardware acceleration | Near-native |
| **Windows 10/11 (x86_64)** | QEMU emulation | Slower, fine for light use |
| **Linux (x86_64)** | QEMU emulation | Slower, fine for light use |

### Feels like a Mac app

- **A library window** with every VM and its live status. Start, shut down, suspend, force
  stop, clone and delete from one place.
- **A native window per VM** that resizes the guest's display as you resize it, at a
  readable size on Retina screens. Full screen hides the menu bar and Dock completely.
- **Keyboard shortcuts** for everything, and an optional mode that sends ⌘Tab and other
  system keys to the guest.
- **The guest's IP address** right on the VM page, so you can SSH in without hunting for it.
- **In-app updates.** When a new release is out, Ferro offers to install it and restart,
  and your running VMs keep running.

### Built for real work

- **Snapshots** of a stopped or suspended VM, including its running session. Restore or
  delete them any time.
- **Suspend and resume** the whole machine to disk.
- **Instant clones** that share disk space until they diverge.
- **Disks of any size** that grow later when you need more room.
- **Shared folders**, **clipboard sharing**, **sound** and **microphone**.
- **Rosetta for Linux**, so x86 programs run fast inside an ARM64 Linux guest. Ferro can
  install Rosetta for you.
- **Nested virtualization**, so a VM can run VMs of its own.
- **Recovery mode** for macOS guests.

## Install

### Download

Grab `Ferro-<version>-arm64.dmg` from the
[latest release](https://github.com/tonorz/ferro/releases/latest), open it and drag Ferro
to Applications. That's it. A `.zip` is there too, and `SHA256SUMS` lets you check the
download: `shasum -a 256 -c SHA256SUMS`.

You need an Apple Silicon Mac (M1 or newer) running macOS 14 Sonoma or later.

If a release says it isn't notarized, macOS blocks the first launch. Open it once from
**System Settings → Privacy & Security → Open Anyway**, or run:

```sh
xattr -dr com.apple.quarantine /Applications/Ferro.app
```

### Want x86 or the QEMU engine?

ARM64 guests on Apple's engine need nothing else. For x86_64 VMs, or ARM64 VMs set to the
QEMU engine, install QEMU once:

```sh
brew install qemu        # or: sudo port install qemu
```

### Build from source

You need Rust 1.88 or newer (`brew install rust` works). Full Xcode isn't required: Ferro
compiles its Metal shaders at runtime.

```sh
git clone https://github.com/tonorz/ferro.git
cd ferro
scripts/bundle.sh                 # builds and signs target/release/Ferro.app
open target/release/Ferro.app
```

## Get started in a minute

1. Click **+** (or press ⌘N) and pick **macOS**, **Windows** or **Linux**. Set a name,
   CPUs, memory and disk size. For Windows and Linux, also pick the architecture (ARM64 or
   x86_64) and, for ARM64, the engine.
2. **macOS:** press **Download & Install** and watch the progress in the sidebar. The restore
   image is about 15 GB and is cached in `~/Library/Caches/Ferro`, so the next one is faster.
3. **Windows:** choose a Windows installer ISO from Microsoft (ARM64 for native speed, x64 for
   emulation), press **Create**, then **Start**, and press a key when asked to boot from the
   installer. See [Windows tips](#windows-tips) below.
4. **Linux:** choose an installer ISO, press **Create**, then **Start**, and install as usual.

When setup is done, **Eject** the installer ISO under *Boot*. Closing a VM's window asks
whether to shut it down, suspend it or force it off.

| Shortcut | In a VM's window |
|---|---|
| ⌃⌘F | Enter or leave full screen |
| ⌥⌘P | Pause or resume |
| ⌥⌘Z | Suspend to disk |
| ⌥⌘S | Shut down (press again to force) |
| ⌥⌘. | Force stop |
| ⌥⌘K | Capture system keys such as ⌘Tab for the guest (off by default) |

## Guides

### Windows tips

- **Windows 11 setup** normally needs a TPM and Secure Boot, which these VMs don't have.
  While an installer ISO is attached, Ferro adds a small extra drive with an
  `autounattend.xml` that sets Microsoft's `LabConfig` switches to skip those checks, plus
  `BypassNRO`, so you can make a local account without a network. Setup still asks you
  everything else.
- **Drivers:** Windows has no built-in drivers for virtio devices. Attach the
  [virtio-win](https://github.com/virtio-win/virtio-win-pkg-scripts/blob/master/README.md)
  ISO under *Boot ▸ Driver ISO* and install it in the guest for networking (on ARM) and
  shared folders.
- **Engines:** on Apple's framework, Windows on ARM is experimental: it gets a basic display
  without a GPU driver, and no sound. If setup doesn't start, switch *Boot ▸ Engine* to
  QEMU. x86 Windows always runs on QEMU, emulated.

### Emulation and the QEMU engine

Ferro looks for QEMU in `/opt/homebrew/bin`, `/usr/local/bin`, `/opt/local/bin` and your
`PATH`. Set `FERRO_QEMU_DIR` to use another QEMU. QEMU opens its own window for the VM. Use
Ferro's **Shut Down**, **Suspend** and **Force Stop**: closing QEMU's window turns the VM
off at once.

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

## Privacy and security

Ferro has no accounts and collects nothing. To check for updates it asks GitHub's public
releases API, and it sends nothing about you or your VMs. VM files are readable only by
your account.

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

See [SECURITY.md](SECURITY.md) for the full security model and how to report a vulnerability.

## Good to know

- x86_64 guests are emulated by QEMU, so they're much slower than ARM64 guests. For x86
  *programs* inside an ARM64 Linux guest, Rosetta is far faster.
- Windows on Apple's Virtualization framework is experimental: no GPU or sound drivers.
- Ferro doesn't ship QEMU; install it yourself to use emulation.
- Bridged networking needs an entitlement only Apple can grant, so only NAT is offered.
- No USB device passthrough, and no live snapshots: suspend or shut down a VM to snapshot it.

## Under the hood

Ferro's interface is built with **[GPUI](https://www.gpui.rs)**, Zed's GPU-accelerated UI
framework. VMs run on **Virtualization.framework**, or on **QEMU** with
Hypervisor.framework acceleration for ARM64 and full emulation for x86_64.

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
  update.rs     In-app updates: checks GitHub releases, verifies and installs the new app
  kernel.rs     Unpacks gzip / EFI-zboot Linux kernels for direct kernel boot
  bundle.rs     VM bundles on disk, run locks, sparse disks, APFS clones
  config.rs     VmConfig, stored as config.json
  util.rs       Small helpers for bridging Rust and Foundation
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

## Contributing

Ferro is young and moving fast, and contributions are very welcome. See
[CONTRIBUTING.md](CONTRIBUTING.md) for setup, checks and the release process, and
[CHANGELOG.md](CHANGELOG.md) for what has changed. Please follow the
[code of conduct](CODE_OF_CONDUCT.md).

## License

Ferro is licensed under either of

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

at your option. Unless you state otherwise, any contribution you submit for inclusion in
Ferro is licensed as above, without any additional terms or conditions.

The Ferro name and logo (`assets/`) identify this project; please don't use them in a way
that suggests your fork or product is the official Ferro.
