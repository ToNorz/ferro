//! Ferro's virtual machine monitor: ARM64 Linux guests on Apple's Hypervisor.framework.
//!
//! Hypervisor.framework gives a process virtual CPUs and a way to map memory into a guest,
//! and nothing else. This crate supplies the rest of a machine: an interrupt controller,
//! a timer, a serial port, a clock, virtio devices, the PSCI firmware interface, a Linux
//! kernel loader and the device tree that describes it all to the guest.
//!
//! # Using it
//!
//! Describe the machine with a [`VmSpec`], then call [`run`] (on an Apple Silicon Mac),
//! or build a [`Vm`] on a [`hypervisor::Hypervisor`] yourself to get a [`VmHandle`] for
//! controlling it while it runs.
//!
//! # Layout
//!
//! | Module | What it does |
//! |---|---|
//! | [`hypervisor`] | The backend traits, and the Hypervisor.framework backend |
//! | [`audio`] | Audio backends for the virtio sound card: Core Audio |
//! | [`clipboard`] | Clipboard sharing with the guest's SPICE agent |
//! | [`arch`] | ARM64 specifics: exception syndromes, system registers, PSCI, timer, boot, device tree |
//! | [`devices`] | Device models: the bus, GICv3, PL011 UART, PL031 RTC, PL061 GPIO, virtio |
//! | [`display`] | The guest's screen and input: what the host's window shows and sends |
//! | [`fs`] | Shared folders: a FUSE server for virtio-fs, confined to the shared directories |
//! | [`net`] | Network backends for the virtio network card: user-mode NAT through libslirp |
//! | [`layout`] | The guest physical memory map |
//! | `vm`, `vcpu` | Building the machine and running each vCPU |
//!
//! See `docs/ARCHITECTURE.md` for how it fits together and `docs/MILESTONES.md` for what's
//! done and what's next.

#![warn(missing_docs)]

pub mod arch;
pub mod audio;
pub mod clipboard;
pub mod devices;
pub mod display;
mod entropy;
mod error;
pub mod fs;
pub mod hypervisor;
pub mod layout;
pub mod memory;
pub mod net;
pub mod snapshot;
mod spec;
mod vcpu;
mod vm;

pub use error::{Error, Result};
pub use spec::{
    Boot, BootDevice, ConsoleSpec, DiskSpec, FirmwareSpec, GicKind, KernelSpec, MAX_MEMORY_MIB, MIN_MEMORY_MIB, VmSpec,
};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use vm::run;
pub use vm::{ExitReason, Vm, VmHandle};
