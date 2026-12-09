//! Everything specific to ARM64: system registers, exception decoding, PSCI, the timer,
//! loading Linux, and the device tree.

pub mod acpi;
pub mod aml;
pub mod esr;
pub mod fdt;
pub mod linux;
pub mod psci;
pub mod sysreg;
pub mod timer;
