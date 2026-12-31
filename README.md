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
switches to its built-in QEMU behind the scenes and keeps the same simple controls.

It's free and open source, with no account, no subscription and no telemetry.

## Why Ferro

- ⚡ **Near-native speed.** ARM64 guests run directly on Apple's Virtualization.framework,
  the same technology behind macOS's own VM support.
- 🖥️ **Every OS you need.** macOS, Windows 11 and any ARM64 Linux, plus x86_64 Windows and
  Linux through emulation.
- 🍷 **Windows apps without a VM.** Drop an `.exe` on Ferro and it runs right on your Mac
  through Wine, the way CrossOver does: no Windows license, no VM to boot.
- 🪄 **Windows 11 without the hoops.** Ferro gets the installer past its TPM and Secure Boot
  checks for you, and lets you set up a local account without signing in.
- 🍎 **macOS in one click.** Ferro downloads Apple's latest restore image and installs it while
  you watch the progress.
- 🧊 **Pause life, pick it up later.** Suspend a VM to disk and resume exactly where you left
  off, even after a restart. Take instant snapshots before you try something risky.
- 🪶 **Light on your Mac.** Disks only take the space the guest actually uses, clones are
  free until they change, and VMs hand memory back to macOS when it runs low.
- 📦 **Nothing else to install.** QEMU is built in, Wine downloads itself the first time you
  run a Windows program, and Ferro has macOS add Rosetta the moment something needs it.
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
| **Windows programs (.exe)** | Wine, without a VM: Intel code through Rosetta 2, DirectX through Metal | Fast for most apps and many games |

### Feels like a Mac app

- **A library window** with every VM and its live status. Start, shut down, suspend, force
  stop, clone and delete from one place.
- **A native window per VM** that resizes the guest's display as you resize it, at a
  readable size on Retina screens. Full screen hides the menu bar and Dock completely.
- **Keyboard shortcuts** for everything, and an optional mode that sends ⌘Tab and other
  system keys to the guest.
- **[Networking](#networking)** with NAT, Shared, Bridged and Off on every engine. The VM page shows
  the guest's IP address when macOS provides a DHCP lease.
- **In-app updates.** When a new release is out, Ferro offers to install it and restart,
  and your running VMs keep running.

### Built for real work

- **Snapshots** of a stopped or suspended VM, including its running session. Restore or
  delete them any time.
- **Suspend and resume** the whole machine to disk.
- **Instant clones** that share disk space until they diverge.
- **Disks of any size** that grow later when you need more room.
- **Shared folders**, **clipboard sharing**, **sound** and **microphone**.
- **Rosetta for Linux**, so x86 programs run fast inside an ARM64 Linux guest. Turning it on
  installs Rosetta on your Mac if it isn't there yet.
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

Everything Ferro needs comes with it. QEMU, which runs x86_64 machines and the QEMU
engine, is inside the app. Wine, for Windows programs, downloads by itself (about 230 MB)
the first time you run one, so people who only use VMs never download it. Rosetta can't
ship inside any app because it's part of macOS. When a Windows program or a Linux VM with
Rosetta needs it, Ferro has Apple's installer add it, and macOS asks you once to accept
Apple's license.

### Build from source

You need Rust 1.88 or newer (`brew install rust` works). Full Xcode isn't required: Ferro
compiles its Metal shaders at runtime.

```sh
git clone https://github.com/tonorz/ferro.git
cd ferro
scripts/build-qemu.sh             # optional: builds the QEMU that goes inside the app
scripts/bundle.sh                 # builds and signs target/release/Ferro.app
open target/release/Ferro.app
```

`scripts/build-qemu.sh` compiles QEMU and its libraries from pinned sources for macOS 14 and
later, into `target/qemu`. It needs Python 3.11 or newer and `pkg-config`
(`brew install python pkgconf`), and takes a few minutes the first time. Without it,
`bundle.sh` makes an app without QEMU, which falls back to a QEMU from Homebrew.
`cargo run` uses `target/qemu` too. The bundle script also calls `scripts/build-vmnet.sh`
to download a checksum-pinned source archive and build the network helper with
the Xcode command line tools. The archive is cached in `target/vmnet`.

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
| ⌥⌘R | Toggle Retina resolution for Linux on Apple Virtualization |
| ⌥⌘P | Pause or resume |
| ⌥⌘Z | Suspend to disk |
| ⌥⌘S | Shut down (press again to force) |
| ⌥⌘. | Force stop |
| ⌥⌘K | Capture system keys such as ⌘Tab for the guest (off by default) |

## Guides

### Editing a virtual machine

Select the VM in the library and open **Settings**. Choose a category in the
sidebar, then use **Save** (⌘S) to apply changes or **Cancel** (Esc) to discard
them. Resizing a disk, managing snapshots and starting or stopping network
helpers take effect immediately.

### Linux desktop on Apple Virtualization

Use the VM window’s **View** menu to try these settings for the current session.
To keep a setting for future starts, open **Settings → Display** for Retina or **Settings → Input** for trackpad and shortcut options.

- **Retina Resolution** requests the display’s backing pixels. On a 2× screen, a
  900 × 540 window requests 1800 × 1080 pixels. Try 200% scaling in Linux for
  readable text. This draws four times as many pixels, which may slow down a
  software renderer. Press ⌥⌘R again for standard resolution. Some guests ignore
  resize requests, especially during installation.
- **Trackpad Scrolling** converts precise mouse and trackpad movement, including
  momentum, into paced wheel steps. It defaults to on and respects saved settings.
  Standard mouse wheels always keep single clicks immediate and spread fast
  bursts over several frames. Linux sees a USB pointer.
- **Capture shortcuts in full screen** under **Input** sends system shortcuts to
  Linux when you enter full screen. Move the pointer to the top and choose
  **Machine → Capture System Keys** to release them. Leaving full screen restores
  the previous capture setting.

### Memory on Apple Virtualization and Ferro VMM

Automatic memory management waits for two consecutive warnings before asking the
guest to release memory. It keeps at least 75% of the configured target under
ordinary pressure. Critical pressure triggers an immediate request and allows a
50% floor. The target never goes below 1 GB for guests configured with at least
1 GB. These are requests to the guest driver.

**Settings → System → Fixed memory** keeps the full target. Leave enough memory for
macOS and other apps. On an 8 GB Mac, try one 4 GB VM with automatic management
first. Fixed memory can increase swapping on the Mac.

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

### Windows apps without a VM

Many Windows programs don't need all of Windows. Under **Windows Apps** in the sidebar
(or ⇧⌘N, or just drop an `.exe` on the window), Ferro runs them directly on your Mac with
[Wine](https://www.winehq.org), the same technology inside CrossOver. There's no virtual
PC: the program is a normal Mac process, its Intel code is translated by Rosetta 2 once and
cached, and its DirectX graphics are translated to Metal.

1. **Nothing to install.** The first time you open Windows Apps, Ferro downloads WineHQ's
   macOS build of Wine Staging by itself (about 230 MB) and checks it against the SHA-256
   GitHub lists. If Rosetta isn't on your Mac yet, Ferro has macOS install it, and you
   accept Apple's license once. A program you start meanwhile runs as soon as both are ready.
   Homebrew no longer offers Wine, but Ferro also uses one you installed yourself in
   `/Applications` (`Wine Staging.app` and so on), Apple's Game Porting Toolkit, or the
   folder in `FERRO_WINE_DIR`.
2. **Make a bottle.** A bottle is a separate Windows setup with its own C: drive and
   registry, so programs in one can't break another. Choose an installer when you create it
   and Ferro runs it straight away.
3. **Run things.** What installers add to the Start menu shows up under **Programs**. Use
   **Add Program…** for programs that need no installing, or drop any `.exe`, `.msi`, `.bat`
   or `.lnk` on a bottle's page to run it there.

Before running a program, Ferro reads its header: it warns about ones Wine can't run
(16-bit, DOS, ARM-only or DLLs) and points out ones that need .NET or DirectX 12.

**Graphics & Performance**, per bottle:

- **Graphics: Automatic** uses Wine's own DirectX translation, or D3DMetal (DirectX 11 and
  12 straight to Metal) on Wine builds that include Apple's Game Porting Toolkit.
  **DXVK** runs DirectX 9 to 11 over Vulkan and MoltenVK, which is often much faster in
  games. Download a [DXVK-macOS](https://github.com/Gcenx/DXVK-macOS/releases) release,
  unpack it and choose its folder. Ferro copies it into the bottle when a program starts.
- **MSync** (on by default) is CrossOver's faster thread synchronization, on Wine builds
  that have it.
- **AVX** has Rosetta report AVX and AVX2 (macOS 15 and later), which some recent games need.
- **Metal HUD** shows the frame rate and GPU time.

Ferro also turns off Wine's debug logging, which otherwise slows every call that logs.
To troubleshoot, set `FERRO_WINE_DEBUG` (for example to `err+all`) and use **Open Log**
on the bottle's page. **Quit All** asks every program in a bottle to close. Press it again,
or **Force Quit**, to stop them at once.

Not everything works: programs with kernel-level anti-cheat or copy protection, and some
newer games, won't run in Wine. For those, use a Windows VM. Check the
[Wine AppDB](https://appdb.winehq.org) for how well a program runs.

### Networking

Shut down the VM and open **Settings → Network → Connection**. Apple Virtualization, QEMU
and Ferro VMM all support the same four choices. The VM keeps its MAC address
when you switch engines or networks.

| Mode | How the guest connects |
| --- | --- |
| **Off** | No network card. |
| **NAT** (default) | Uses the engine's built-in internet sharing. Apple uses macOS NAT. QEMU and Ferro use a private network per VM. |
| **Shared** | Your Mac and VMs using the same helper can reach each other on a private network. macOS provides DHCP and shares the Mac's internet connection. |
| **Bridged** | The VM joins the LAN through the selected Mac interface. Other devices can reach it. Look up its address in the guest or on your router. |

**Shared and Bridged setup** takes place in Ferro.app. The app includes
[socket_vmnet](https://github.com/lima-vm/socket_vmnet) to access
[Apple's vmnet framework](https://developer.apple.com/documentation/vmnet).

1. Choose **Shared** or **Bridged**. For Bridged, check the selected interface,
   such as Wi-Fi (`en0`). If it goes away, select a new one explicitly.
2. Click **Start helper** and approve the macOS administrator prompt.
3. Start the VM. Other VMs on the same network can reuse the helper.

The helper runs for your account until you restart your Mac or click **Stop helper**.
It stays available when you quit Ferro or update the app. Each bridged interface
has its own helper. Shut down VMs using that network before stopping it. After
a Mac restart, start the helper again before starting those VMs. NAT and Off
need no helper or administrator approval.

**External helpers and development builds.** Ferro also recognizes existing
socket_vmnet sockets at `/var/run/socket_vmnet` for Shared and
`/var/run/socket_vmnet.bridged.en0` for Bridged on `en0`. Set `FERRO_VMNET_DIR`
to an absolute directory when launching Ferro to use only external sockets in
that directory. Ferro leaves their management to you. Use `scripts/bundle.sh`
to try the administrator approval flow. A plain `cargo run` uses external sockets.

### Emulation and the QEMU engine

Ferro comes with QEMU 11, built for macOS 14 and later with just what Ferro uses: the ARM64
and x86_64 machines, Hypervisor.framework, the Cocoa display, CoreAudio, user-mode
networking and 9p shared folders. Set `FERRO_QEMU_DIR` to use another QEMU. If Ferro's own
copy is missing, it looks in `/opt/homebrew/bin`, `/usr/local/bin`, `/opt/local/bin` and
your `PATH`. QEMU opens its own window for the VM. Use
Ferro's **Shut Down**, **Suspend** and **Force Stop**: closing QEMU's window turns the VM
off at once.

- ARM64 guests run on Hypervisor.framework at near-native speed. x86_64 guests are
  emulated, so they run many times slower. That's fine for older software and light use.
- With the default **NAT** setting, the guest is 10.0.2.15 and reaches the Mac at 10.0.2.2.
  Unlike the Apple engine, that includes services listening only on the Mac's localhost.
- Shared folders work for Linux guests over 9p: `sudo mount -t 9p -o trans=virtio <folder> /mnt`.
- Suspend saves the machine to the bundle. Windows on ARM under QEMU can't be suspended:
  its NVMe disk controller can't be saved.

### The Ferro engine

Ferro also has a virtual machine monitor of its own, written in Rust on Hypervisor.framework
([`crates/vmm`](crates/vmm/README.md)). Pick **Ferro** under *Boot ▸ Engine* for an ARM64
Linux VM and attach an installer ISO, as with the other engines. It's a separate engine, so
the Apple and QEMU engines work as before. It runs Linux guests; Windows isn't supported on
it yet.

- It boots through UEFI firmware (the EDK2 that comes with Ferro's QEMU): an attached ISO
  first, then the installed system. The firmware's settings and boot entries are kept in
  `ferro-vars.fd` in the VM's bundle. A glowing Ferro logo shows while the firmware starts,
  then the boot menu and the distribution's own boot logo.
- Or it boots a kernel directly, if you choose one (`vmlinuz` or `Image`) and its initrd
  under *Boot*. The command line defaults to `root=/dev/vda1 rw` (set
  `kernel_boot.cmdline` in the VM's `config.json` to change it), and `console=ttyAMA0` is
  always added.
- The VM opens in a window with a display, keyboard and mouse: USB ones, which the firmware's
  menus and GRUB take too (virtio ones for a kernel booted directly). The guest's resolution
  follows the window (one guest pixel per point), the pointer moves in and out freely with
  nothing to capture, and full screen (⌃⌘F) keeps the menu bar out of the way. The Machine
  menu pauses, suspends, shuts down (by pressing the guest's power button) and forces off.
- In a window the screen is the guest's console. The serial port's output (the firmware and
  boot menus) goes to `console.log` in the VM's bundle; `ferro --run <name> --headless` runs
  the VM with only the serial console, in the terminal.
- Its disk is `/dev/vda`, with installer ISOs read-only after it, plus an entropy source.
  The disk image only takes up the space the guest uses: it accepts TRIM, so after
  `sudo fstrim -av` in the guest (or its weekly `fstrim.timer`) the space of deleted files
  goes back to the Mac.
- The RAM setting limits guest memory. Activity Monitor also counts the VM process's
  own memory, including virtual devices and display buffers. The guest's
  `virtio_balloon` driver reports free pages for macOS to reclaim. The reported
  footprint may take time to fall. With automatic memory management, Ferro can
  also ask the guest to release memory under pressure.
- With **NAT** selected, the guest gets a virtio network card on a private NAT, like the QEMU
  engine's: it's 10.0.2.15 by DHCP and reaches the Mac at 10.0.2.2. It uses the libslirp
  that comes with Ferro's QEMU.
- Shared folders work as on the Apple engine: `sudo mount -t virtiofs ferro /mnt` in the
  guest shows each one as a subfolder, read-only ones included.
- With **Sound** on, the guest gets a virtio sound card that plays through the Mac's
  default output (Linux's `virtio_snd` driver, in distribution kernels), and records from
  its microphone if **Microphone** is on too.
- With **Clipboard** on, text copied on the Mac can be pasted in the guest and the other way
  round, through `spice-vdagent` in the guest, as on the Apple engine.
- On macOS 15 and later the guest gets Hypervisor.framework's own interrupt controller,
  which makes interrupt-heavy work (disk and network I/O) much faster.
  `FERRO_VMM_GIC=emulated` goes back to the VMM's own.
- **Suspend** saves the VM to disk and starting it again resumes it, as on the other
  engines; snapshots of a suspended VM keep its session. Network connections don't
  survive a suspend, but the guest keeps its address.
- **Nested virtualization** (M3 or newer Macs, macOS 15) is new and hasn't been tested on
  such a Mac yet.
- `FERRO_VMM_LOG=debug` makes the VM's run log say more about what the VMM is doing.

### Snapshots

In **Settings → Snapshots**, **Save Restore Point** saves the VM's disk, firmware and settings. A snapshot of a
suspended VM also keeps its running session. Snapshots are instant and share space with the
VM's disk until it changes. Shut down or suspend the VM before taking or restoring one.

### Inside the guest

- **Shared folders (Linux):** `sudo mount -t virtiofs ferro /mnt`. Each shared folder is a
  subfolder there. macOS guests mount shares automatically at `/Volumes/My Shared Files`.
- **Clipboard (Linux):** install `spice-vdagent`; it needs a desktop session.
- **Rosetta (Linux):** turn it on under *Integration* (Ferro installs Rosetta if needed), then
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
- **NAT on QEMU and Ferro VMM** also reaches services that listen only on your Mac's
  localhost (as 10.0.2.2). Turn networking off for untrusted guests.
- **Shared** lets other VMs on that network reach the guest. **Bridged** exposes
  the guest to the LAN. Check the guest firewall before joining a network.
- **Windows guests** have no TPM or Secure Boot, so BitLocker with a TPM and other
  features built on them aren't available inside the guest.
- **Saved states** (a suspended VM) are loaded by the hypervisor on resume. Don't resume a
  VM bundle someone else gave you; discard its saved state first.
- **Windows apps in bottles aren't isolated.** Wine isn't a sandbox: a program in a bottle
  runs as you and can reach all your files, like any app you install. Only run programs you
  trust there, and use a Windows VM for the rest.

See [SECURITY.md](SECURITY.md) for the full security model and how to report a vulnerability.

## Good to know

- x86_64 guests are emulated by QEMU, so they're much slower than ARM64 guests. For x86
  *programs* inside an ARM64 Linux guest, Rosetta is far faster.
- Windows on Apple's Virtualization framework is experimental: no GPU or sound drivers.
- VMs suspended while running on Homebrew's QEMU may not resume on Ferro's built-in QEMU,
  which is a different version. They cold boot instead.
- Wine runs many Windows programs but not all of them. Anything with kernel-level
  anti-cheat needs a real Windows VM, and so do ARM-only Windows programs.
- No USB device passthrough, and no live snapshots: suspend or shut down a VM to snapshot it.

## Under the hood

Ferro's interface is built with **[GPUI](https://www.gpui.rs)**, Zed's GPU-accelerated UI
framework. VMs run on **Virtualization.framework**, on **QEMU** with
Hypervisor.framework acceleration for ARM64 and full emulation for x86_64, or on Ferro's own
VMM (`crates/vmm`), which builds the machine itself on Hypervisor.framework. Windows
programs run on **Wine**, without a VM.

```
src/
  main.rs       Entry point: opens the app, or runs an internal child task (below)
  gui/          The GPUI app
    mod.rs        App setup, state, 2 Hz refresh from disk, VM actions, macOS install jobs
    sidebar.rs    VM and bottle lists
    detail.rs     VM page: controls and settings
    create.rs     New VM page
    apps.rs       Windows apps: bottle page, new bottle page, Wine download progress
    widgets.rs    Setting cards, steppers, banners, progress page
  manager.rs    VM operations: create, start, signal, clone, delete, resize, snapshots, IP lookup
  machine.rs    VmConfig -> VZVirtualMachineConfiguration (all the virtual devices)
  scroll.rs     Converts trackpad motion into Linux wheel events
  runner.rs     Runs one VM: AppKit window, full screen, menus, memory balloon, suspend/resume
  memory_watch.rs  Shrinks and grows a VM's memory balloon as macOS needs memory (both own engines)
  macos.rs      macOS guests: restore image download, platform setup, installer, progress protocol
  windows.rs    Windows guests: the setup disk that gets Windows 11 past its TPM checks
  qemu.rs       The QEMU engine: finds QEMU, builds its command line, controls it over QMP
  vmm_engine.rs The Ferro engine: runs a VM on crates/vmm, turns signals into power button presses
  wine.rs       The Wine engine: finds Wine, sets up a bottle's environment, runs and stops programs
  wine_install.rs  Ferro's own Wine: downloads, verifies and unpacks WineHQ's macOS build
  bottle.rs     Bottles on disk: settings, Wine prefix, Start menu programs, run lock
  pe.rs         Reads Windows programs' headers: CPU, console or windowed, .NET, DirectX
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
| `ferro --install-rosetta` | Installs Rosetta (with Apple's installer and license prompt) |
| `ferro --run-exe <bottle> <program> [args…]` | Runs a Windows program in a bottle with Wine |

Each VM process holds an exclusive `flock` on its bundle, so a VM can't be started twice
and corrupt its disk. The app controls running VMs with signals: SIGTERM asks the guest to
shut down, SIGUSR1 suspends it, and SIGUSR2 forces it off. For QEMU VMs, `ferro --run` starts
QEMU as its child and turns these signals into QMP commands over a private Unix socket. On
the Ferro engine the VM runs inside `ferro --run` itself, and SIGTERM presses its power button.

Bottles work the same way. The first `ferro --run-exe` in a bottle holds its lock and stays
until every Windows program in it has exited (`wineserver -w`), so a launcher that starts a
game and quits still shows as running. It turns SIGTERM into ending the Windows session
(`wineboot --end-session`) and SIGUSR2 into `wineserver -k`.

**VM bundles** live in `~/Library/Application Support/Ferro/VMs/<name>.ferrovm/`. Each one
holds `config.json`, `disk.img` (a sparse raw image), the EFI variables or macOS platform
files, a machine identifier, any saved state, `snapshots/`, and `console.log` (the serial
console). Set `FERRO_HOME` to keep VMs somewhere else.

**Bottles** live in `~/Library/Application Support/Ferro/Bottles/<name>.ferrobottle/`, each
holding `bottle.json`, the Wine prefix in `prefix/`, and `run.log`. Ferro's own Wine is in
`~/Library/Application Support/Ferro/Wine/`. With `FERRO_HOME` set, both move into it.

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

Ferro.app includes [socket_vmnet](https://github.com/lima-vm/socket_vmnet)
under Apache 2.0. Its license and source information are in
`Ferro.app/Contents/Resources/socket_vmnet`.

Ferro.app includes [QEMU](https://www.qemu.org), which is free software under the GNU GPL,
version 2, along with glib (LGPL 2.1+), pixman (MIT) and libslirp (BSD). Their licenses are
in `Ferro.app/Contents/Resources/qemu/LICENSES`, and each release publishes their complete
source as `Ferro-<version>-qemu-sources.tar`. Wine, which Ferro downloads separately, is
under the LGPL 2.1+.

The Ferro name and logo (`assets/`) identify this project; please don't use them in a way
that suggests your fork or product is the official Ferro.
