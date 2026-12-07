# Security policy

## Supported versions

Ferro is young, so only the latest release gets security fixes. Please update before
reporting.

## Reporting a vulnerability

Please **don't** open a public issue. Report it privately through GitHub's
[private vulnerability reporting](https://github.com/tonorz/ferro/security/advisories/new)
(the **Security** tab → **Report a vulnerability**).

Include what you found, how to reproduce it, and what an attacker could do with it.
You can expect an acknowledgement within a week. Once a fix is released, you'll be
credited in the advisory and the changelog, unless you'd rather not be.

## Security model

Knowing what Ferro does and doesn't protect against helps you decide whether something
is a vulnerability.

**What isolates guests.** Each VM runs on Apple's Virtualization.framework, in a separate
`ferro --run` process plus Apple's sandboxed virtual machine service. Ferro doesn't
emulate hardware itself, so guest-to-host escapes are generally bugs in macOS. Report
those to Apple, though we'd like to hear about them too.

VMs on the **QEMU engine** (all x86_64 VMs, and ARM64 VMs set to use it) are different:
QEMU emulates their hardware in a process that runs as you, with no app sandbox. A
guest-to-host escape there is a QEMU bug; report it to the
[QEMU project](https://www.qemu.org/contribute/security-process/). Ferro talks to QEMU over
a Unix socket in a randomly named directory only your account can open, and QEMU holds the
VM's run lock, so a VM can't be started twice on the same disk even if Ferro is killed.

**Saved states and bundles from others.** Resuming a suspended VM hands its saved state
file to Virtualization.framework or QEMU to parse. Treat a VM bundle from someone else like
any untrusted file: discard its saved state before starting it.

**Windows guests** run without a TPM or Secure Boot. Ferro's setup disk only turns off
Windows 11's install-time checks for them; it changes nothing on the Mac.

**What a guest can reach**, depending on its settings:

| Setting | What the guest gets | Default |
|---|---|---|
| Networking (NAT) | The internet, and services on the Mac that listen on all interfaces. On the QEMU engine, also services that listen only on the Mac's localhost | On |
| Shared folders | Read and write access to the folders you share (unless marked read-only) | None shared |
| Clipboard sharing | The Mac's clipboard, both ways, once spice-vdagent runs in the guest | On |
| Microphone | Audio from the Mac's microphone | Off |
| Rosetta | Apple's Rosetta translator, read-only | Off |

For a guest you don't trust, turn off clipboard sharing and networking, and share
folders read-only or not at all.

**On the Mac.** VM bundles under `~/Library/Application Support/Ferro/VMs` hold guest
disks, saved sessions (the guest's memory) and snapshots. Ferro makes them readable only
by your account. Anyone who can run code as your macOS user can read and control your VMs;
that's out of scope.

**Builds** are ad-hoc signed with the hardened runtime and a single entitlement,
`com.apple.security.virtualization`. Release builds aren't notarized, so macOS asks you to
confirm the first launch.
