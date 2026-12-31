# Changelog

All notable changes to Ferro are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Ferro uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). While the version is 0.x,
minor releases may change behaviour or the VM bundle format; such changes are called
out under **Changed**.

## [Unreleased]

## [0.9.2] - 2026-12-31

### Fixed

- Fixed inflated Activity Monitor readings for Ferro VMM. macOS now counts a
  guest RAM page once when both Ferro and the guest write to it. The VM process
  still uses some additional memory for display buffers and virtual devices.
- Fixed a black screen when Linux boots without a display manager. Ferro now
  shows the text login and follows switches between the desktop and text consoles.

After updating, shut down any running Ferro VMs and start them again to use
these fixes.

## [0.9.1] - 2026-12-30

### Changed

- Mouse wheel clicks respond immediately, and Ferro spreads fast scrolls over
  several frames in Ferro VMM and Linux VMs on Apple Virtualization. Sustained
  trackpad gestures scroll more slowly. Trackpad Scrolling is on by default
  for Linux on Apple Virtualization. Existing preferences are preserved.

### Fixed

- The library and Settings now use matching backgrounds, selection colors,
  sliders and buttons in light and dark mode.

## [0.9.0] - 2026-12-29

### Changed

- Select a VM in the redesigned library to start or resume it and see its
  status, hardware, disk usage and network details.
- Open **Settings** to configure a VM by category. Adjust memory with a slider,
  choose an engine under System, or open a device or drive directly.
- Save configuration changes with **Save** (⌘S) or discard them with **Cancel**
  (Esc). Ferro checks for changes on disk before saving. Disk resizing,
  snapshot actions and network helper operations still take effect immediately.

## [0.8.0] - 2026-12-28

### Added

- Shared and bridged networking on Apple Virtualization, QEMU and Ferro VMM
  through the bundled socket_vmnet helper. Start or stop it under Network
  with macOS administrator approval and select a bridge interface per VM.
  Start the helper again after restarting your Mac. NAT remains the default.
- Shared VMs can reach each other and the Mac on a private network. Bridged
  VMs join the local network directly and can receive connections from other devices.

## [0.7.0] - 2026-12-27

### Added

- Linux on Apple Virtualization can switch Retina resolution (⌥⌘R) and trackpad
  scrolling while running. Full screen can capture shortcuts and restore the
  previous setting on exit.
- Apple Virtualization and Ferro VMM now offer a fixed memory target per VM.

### Changed

- Automatic memory management ignores brief warnings and keeps a larger share
  of the guest’s memory available under pressure.
- Ferro VMM presents frames in sync with the display and releases the guest
  framebuffer lock before building the image.

## [0.6.0] - 2026-12-20

### Changed

- **A clearer VM manager.** The library, VM pages and setup screens have a more consistent
  layout, with larger operating system artwork and a quick view of each VM's CPU, memory
  and storage.
- **Simpler setup and settings.** Labels and help text explain choices in everyday terms,
  including CPU and memory, saved restore points, shared folders and Windows app support.
- **Try a custom OS.** The Linux setup option now explains how to boot a custom OS from a
  bootable `.iso` file. Choose Apple silicon or Intel / AMD to match the image.

## [0.5.1] - 2026-12-13

### Fixed

- **Ferro-engine VMs give memory back to macOS.** A Ferro-engine VM used to keep every bit
  of memory its guest had ever touched until it shut down, so installing Linux (which reads
  and writes gigabytes through the disk cache) left the VM holding all of its memory. VMs
  now have a memory balloon: memory the guest frees goes back to macOS within seconds, and
  when macOS runs short the guest gives up more, a step at a time, as Apple-engine VMs do.
- **Ferro-engine disk images shrink when the guest frees space.** The disk now accepts
  discard (TRIM), so files deleted in the guest stop taking space on the Mac after
  `sudo fstrim -av`, or the guest's weekly `fstrim.timer`.

VMs suspended with 0.5.0 resume as before, and get both once they restart.

## [0.5.0] - 2026-12-13

### Added

- **The Ferro engine.** Ferro now has a virtual machine monitor of its own, written in Rust
  on Hypervisor.framework (`crates/vmm`, the `ferro-vmm` crate). Pick **Ferro** under
  *Boot ▸ Engine* for an ARM64 Linux VM and install it from an ISO, as with the other
  engines. Its VMs get:
  - UEFI boot of installer ISOs and installed systems, with a glowing Ferro logo while the
    firmware starts and then the distribution's own boot logo; or a kernel and initrd
    booted directly.
  - A window with a display, keyboard and mouse (USB ones, so the firmware's menus and GRUB
    take them too). The guest's resolution follows the window, the mouse needs no
    capturing, and full screen keeps the menu bar out of the way.
  - Networking on a private NAT, like the QEMU engine's (the guest is 10.0.2.15 and reaches
    the Mac at 10.0.2.2), through the libslirp that comes with Ferro's QEMU.
  - Shared folders over virtio-fs with Ferro's own file server: `mount -t virtiofs ferro
    /mnt` in the guest, as on the Apple engine.
  - Sound through Core Audio, keeping time with the Mac's audio clock, and the microphone
    when **Microphone** is on.
  - Clipboard sharing with a guest running `spice-vdagent`, as on the Apple engine.
  - **Pause**, and **Suspend** to disk, resumed on the next start; snapshots of a suspended
    VM keep its session.
  - On macOS 15 and later, Hypervisor.framework's own interrupt controller, which makes disk
    and network I/O several times faster.
  - Nested virtualization on M3 and newer Macs with macOS 15 (new, and not yet tested on
    such a Mac).
- Linux VMs can choose a kernel and initrd to boot directly under *Boot*, on any engine.

### Changed

- Ferro.app is signed with the `com.apple.security.hypervisor` entitlement as well, which
  the Ferro engine needs, and `com.apple.security.device.audio-input`, for Ferro-engine VMs
  with **Microphone** on.
- Ferro is now a Cargo workspace: the app, and `crates/vmm`.
- Ad hoc signed builds leave the app off the hardened runtime, as they already did for
  QEMU, so it can load QEMU's libslirp. Developer ID builds are unchanged.

## [0.4.0] - 2026-12-08

### Added

- **Windows apps without a VM.** Ferro runs Windows programs (`.exe`, `.msi`, `.bat`,
  `.lnk`) directly on the Mac with Wine, as CrossOver does. Their Intel code runs through
  Rosetta 2 and their DirectX graphics through Metal. Programs live in **bottles**, separate
  Windows setups listed under *Windows Apps* in the sidebar. A bottle's page lists what its
  installers put in the Start menu, opens Wine's tools, and offers DXVK graphics, MSync, AVX
  and the Metal HUD. Drop an `.exe` on the window to run it.
- **Download Wine** fetches WineHQ's macOS build of Wine Staging and checks it against the
  SHA-256 GitHub lists, since Homebrew no longer offers Wine. A Wine in `/Applications`,
  Apple's Game Porting Toolkit or `FERRO_WINE_DIR` works too.
- Before running a program, Ferro reads its header and explains why Wine can't run it if
  it's 16-bit, DOS, ARM-only or a DLL. It also says when a program needs .NET or
  DirectX 12, and suggests DXVK for DirectX 9 to 11 games.

- **QEMU is built in.** Ferro.app now ships its own QEMU 11, compiled from source for
  macOS 14 and later by `scripts/build-qemu.sh`, so x86_64 VMs and the QEMU engine need
  nothing installed. Each release publishes its complete source as
  `Ferro-<version>-qemu-sources.tar`. `FERRO_QEMU_DIR` still picks another QEMU.
- **Wine downloads by itself** the first time you open Windows Apps. A program started
  meanwhile runs as soon as Wine is ready.
- **Rosetta installs by itself** when a Windows program or a Linux VM with Rosetta first
  needs it, through Apple's installer, which asks you to accept Apple's license. Turning
  on Rosetta for a Linux VM no longer needs a separate Install button.

### Changed

- Ferro's download grows by about 17 MB for the built-in QEMU (about 200 MB installed,
  most of it the zero padding of QEMU's 64 MB ARM firmware images).
- A VM suspended on Homebrew's QEMU may cold boot instead of resuming on Ferro's QEMU.

### Fixed

- x86_64 VMs and VMs on the QEMU engine failed to start with QEMU 11, including
  Homebrew's current QEMU, which rejects the `process=` part of Ferro's `-name` option on macOS.

### Security

- Programs in bottles aren't sandboxed: Wine runs them as you, with access to your files.
  The README and SECURITY.md say so, and recommend a Windows VM for programs you don't trust.

## [0.3.0] - 2026-12-07

### Added

- **Windows guests.** Pick **Windows** when creating a VM and choose an installer ISO.
  Windows 11 on ARM runs natively on Apple's Virtualization framework (experimental),
  with its disk on NVMe so setup finds it without extra drivers. While an installer is
  attached, Ferro also attaches a small setup disk whose `autounattend.xml` sets
  Microsoft's `LabConfig` switches, so Windows 11 installs without a TPM or Secure Boot,
  and `BypassNRO`, so a local account works offline. An optional driver ISO slot takes
  the virtio-win drivers.
- **x86_64 emulation.** Linux and Windows VMs can be x86_64. Apple's frameworks can't run
  x86 machines, so these run on QEMU (from Homebrew or MacPorts), which Ferro starts and
  controls: Shut Down, Force Stop and Suspend work as for other VMs. Suspend saves the
  machine state into the bundle and Resume restores it.
- **QEMU engine for ARM64 guests.** Linux and Windows on ARM can run on QEMU with
  Hypervisor.framework acceleration instead of Apple's Virtualization framework, under
  *Boot ▸ Engine*. It's a fallback for guests the Apple engine doesn't boot.

### Changed

- VM configs gain `arch`, `engine` and `driver_iso`. Older configs read as ARM64 on the
  Apple engine, as before.

### Security

- QEMU's control socket lives in a randomly named private directory, and QEMU inherits
  the VM's run lock, so a VM can't be started twice on the same disk even if Ferro's VM
  process is killed.
- Ferro only runs QEMU from absolute paths, and values from `config.json` (MAC address,
  shared folder names, file paths) can't add options to QEMU's command line.
- Documented what's different about QEMU VMs: their NAT reaches services on the Mac's
  localhost, and QEMU runs without an app sandbox. Also documented that Windows guests
  have no TPM or Secure Boot, and that saved states from other people's bundles shouldn't
  be resumed.

## [0.2.1] - 2026-12-06

### Changed

- VMs show the Linux or Apple logo for their guest OS, in the sidebar, on the VM page and
  when choosing an OS for a new VM. The Ferro mark appears in the sidebar and on the
  empty library screen.
- The VM and New Virtual Machine pages keep their settings in a centered column instead of
  stretching across wide windows. The status pill takes the status color, and a running VM
  shows a clearer note that setting changes apply on its next start.
- **Show in Finder** moved from the VM page's header to its Files section.
- Hints and messages say more plainly what each setting does. Creating a Linux VM without
  an installer ISO now says to attach one before starting it.

## [0.2.0] - 2026-12-06

### Added

- In-app updates: the library window checks GitHub for a newer release when it opens and
  once a day after that. **Update Now** downloads it, checks it against the release's
  SHA256SUMS and code signature, swaps it in for the installed Ferro.app and restarts.
  Running VMs keep running. Copies Ferro can't replace (run from a disk image, or from a
  folder you can't write to) link to the release page instead. Dismissing the notice
  hides that release until the app is opened again. Ferro 0.1.x can't update itself, so
  download this release by hand; updates after it install from the app.

### Changed

- VMs hand memory back to macOS sooner and more gently. Ferro now starts taking memory from
  a running guest once macOS has less than 20% of its memory free, instead of waiting for a
  memory pressure warning, and moves an eighth of the VM's memory at a time instead of
  jumping straight to a half or a quarter. The guest gets memory back the same way once
  macOS has 35% free again. A guest never goes below a quarter of its memory, or 1 GB.
- The full screen hint matches Capture System Keys: with it off, it shows ⌃⌘F; with it on,
  it says to swipe between spaces with three fingers (or four, following the trackpad
  setting), or to move the pointer to the top of the screen if swiping is turned off.
  Turning Capture System Keys on or off in full screen shows the hint again.

## [0.1.1] - 2026-12-06

### Changed

- Capture System Keys is now off by default. Turn it on with Machine ▸ Capture System Keys
  (⌥⌘K). While it's on, the menu bar can slide in during full screen, so the Machine menu
  stays reachable.

### Fixed

- Window shortcuts (⌃⌘F, ⌥⌘P, ⌥⌘Z, ⌥⌘S, ⌥⌘., ⌥⌘K) now work while the guest has the
  keyboard. Before, the VM view sent them to the guest.
- Full screen keeps the menu bar and Dock hidden after switching away from the VM and back.

## [0.1.0] - 2026-12-06

First public release.

### Added

- Linux guests: boot any ARM64 installer ISO, attached as a USB drive, with EFI firmware.
- macOS guests: download Apple's latest restore image (or use an `.ipsw`) and install it,
  with live progress.
- Library window built with GPUI: every VM with its live status; start, shut down,
  suspend, force stop, clone and delete.
- Settings: CPUs, memory, disk, display, networking, installer ISO, shared folders,
  sound, microphone, clipboard sharing, Rosetta and nested virtualization.
- Suspend to disk and resume exactly where you left off.
- Snapshots: instant APFS copies of a stopped or suspended VM's disk, firmware state and
  settings (including its suspended session), with restore and delete.
- Disks of any size from 8 GB to 16 TB when creating a VM, and growing existing disks to
  any larger size. Disks are sparse and only use space the guest writes.
- A native window per VM that resizes the guest display to fit. Full screen hides the
  menu bar, title bar and Dock, and shows how to leave it (⌃⌘F).
- Linux guests render at one guest pixel per point, so installers and desktops are a
  readable size on Retina screens.
- Memory ballooning: VMs give memory back to macOS while it is under memory pressure.
- Memory is capped at three quarters of the Mac's RAM.
- Instant clones (APFS copy-on-write), and the guest's IP address from macOS's DHCP leases.
- Each VM runs in its own process, so a crashing guest can't take down the app or other VMs.
- App icon and logo.
- Releases as a drag-to-install DMG and a zip, with SHA-256 checksums and build provenance
  attestations, built by GitHub Actions from version tags on `main`.

### Security

- VM bundles (disks, saved sessions, snapshots) are readable only by their owner.
- Builds are signed with the hardened runtime and only the virtualization entitlement.

[Unreleased]: https://github.com/tonorz/ferro/compare/v0.9.2...HEAD
[0.9.2]: https://github.com/tonorz/ferro/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/tonorz/ferro/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/tonorz/ferro/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/tonorz/ferro/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/tonorz/ferro/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/tonorz/ferro/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/tonorz/ferro/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/tonorz/ferro/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/tonorz/ferro/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/tonorz/ferro/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/tonorz/ferro/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/tonorz/ferro/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/tonorz/ferro/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/tonorz/ferro/releases/tag/v0.1.0
