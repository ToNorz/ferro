# Changelog

All notable changes to Ferro are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Ferro uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). While the version is 0.x,
minor releases may change behaviour or the VM bundle format; such changes are called
out under **Changed**.

## [Unreleased]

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

[Unreleased]: https://github.com/tonorz/ferro/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/tonorz/ferro/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/tonorz/ferro/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/tonorz/ferro/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/tonorz/ferro/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/tonorz/ferro/releases/tag/v0.1.0
