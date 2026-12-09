//! Ferro's virtual machine monitor: ARM64 Linux guests on Apple's Hypervisor.framework.
//!
//! Hypervisor.framework gives a process virtual CPUs and a way to map memory into a guest,
//! and nothing else. This crate supplies the rest of a machine: an interrupt controller,
//! a timer, a serial port, a clock, virtio devices, the PSCI firmware interface, a Linux
//! kernel loader and the device tree that describes it all to the guest.
//!
//! See `docs/ARCHITECTURE.md` for how it fits together and `docs/MILESTONES.md` for what's
//! done and what's next.

#![warn(missing_docs)]

mod error;

pub use error::{Error, Result};
