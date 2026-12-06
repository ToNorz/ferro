# Changelog

All notable changes to Ferro are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and Ferro uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). While the version is 0.x,
minor releases may change behaviour or the VM bundle format; such changes are called
out under **Changed**.

## [Unreleased]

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

[Unreleased]: https://github.com/tonorz/ferro/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/tonorz/ferro/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/tonorz/ferro/releases/tag/v0.1.0
