//! The hypervisor backend abstraction.
//!
//! A backend provides what the hardware does: a VM's memory mapping, vCPUs that run guest
//! code until it exits, their registers, and the guest's counter. Everything else in the
//! crate is written against these traits, so the run loop can be tested against
//! [`mock`] on any machine, and only [`hvf`] talks to Apple's Hypervisor.framework.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub mod hvf;
#[cfg(test)]
pub mod mock;

use std::sync::Arc;

use crate::arch::aarch64::sysreg::SysReg;
use crate::devices::irq::IrqSink;
use crate::memory::GuestMemory;
use crate::{Error, Result};

/// A general-purpose or special register of a vCPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reg {
    /// `x0`–`x30`.
    X(u8),
    /// The program counter.
    Pc,
    /// `PSTATE`, as the saved program status register value.
    Cpsr,
    /// The floating-point control register.
    Fpcr,
    /// The floating-point status register.
    Fpsr,
}

/// What a vCPU exited for, as the backend reports it, before the VMM decodes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcpuExit {
    /// Another thread asked the vCPU to stop running ([`Kick::kick`]).
    Canceled,
    /// The guest's virtual timer fired. The backend has masked it.
    VtimerActivated,
    /// The guest took an exception the hypervisor traps.
    Exception(ExceptionExit),
    /// The backend couldn't say why. Carries its reason code.
    Unknown(u32),
}

/// The syndrome and addresses of a trapped exception.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExceptionExit {
    /// The exception syndrome (ESR), decoded by `arch::aarch64::esr`.
    pub syndrome: u64,
    /// The faulting virtual address, for aborts.
    pub virtual_address: u64,
    /// The faulting guest physical address, for aborts.
    pub physical_address: u64,
}

/// Makes a running vCPU exit, from any thread.
pub trait Kick: Send + Sync {
    /// Make the vCPU exit with [`VcpuExit::Canceled`] as soon as possible. If it isn't in
    /// the guest right now, its next run exits straight away.
    fn kick(&self);
}

/// A virtual CPU. Backends may require it to stay on the thread that created it, so it
/// isn't `Send`.
pub trait Vcpu {
    /// Run guest code until the guest exits.
    fn run(&mut self) -> Result<VcpuExit>;
    /// Read a register.
    fn reg(&self, reg: Reg) -> Result<u64>;
    /// Write a register.
    fn set_reg(&mut self, reg: Reg, value: u64) -> Result<()>;
    /// Read a system register.
    fn sys_reg(&self, reg: SysReg) -> Result<u64>;
    /// Write a system register.
    fn set_sys_reg(&mut self, reg: SysReg, value: u64) -> Result<()>;
    /// Read SIMD and floating-point register `q<n>` (0 to 31).
    fn simd_reg(&self, n: u8) -> Result<u128>;
    /// Write SIMD and floating-point register `q<n>`.
    fn set_simd_reg(&mut self, n: u8, value: u128) -> Result<()>;
    /// Assert or deassert the vCPU's IRQ line for its next run.
    fn set_irq_pending(&mut self, pending: bool) -> Result<()>;
    /// Mask or unmask the virtual timer's exits.
    fn set_vtimer_masked(&mut self, masked: bool) -> Result<()>;
    /// A handle other threads can use to make this vCPU exit.
    fn kicker(&self) -> Arc<dyn Kick>;
    /// The CPU interface registers of the hypervisor's own GIC (see [`KernelGic`]), as
    /// (encoding, value), for suspend. Empty without one.
    fn gic_cpu_regs(&self) -> Result<Vec<(u16, u64)>> {
        Ok(Vec::new())
    }
    /// Put back what [`Vcpu::gic_cpu_regs`] read.
    fn set_gic_cpu_regs(&mut self, _regs: &[(u16, u64)]) -> Result<()> {
        Ok(())
    }
}

/// A GICv3 the hypervisor runs itself (Hypervisor.framework's, from macOS 15), in place of
/// the VMM's own (`devices::gic`). Its distributor, redistributors and CPU interface never
/// exit to the VMM, it delivers the guest's timer interrupts itself, and vCPUs wait for
/// interrupts in the hypervisor. It's also the only way to give a guest hypervisor
/// (nested virtualization) a virtual GIC. Devices drive its SPIs through [`IrqSink`].
pub trait KernelGic: IrqSink {
    /// The distributor's and redistributors' state, for suspend. Call while every vCPU is
    /// stopped.
    fn save(&self) -> Result<Vec<u8>>;
    /// Put back what [`KernelGic::save`] returned. Call once every vCPU has been created,
    /// before any runs.
    fn restore(&self, data: &[u8]) -> Result<()>;
}

/// How the guest may use a mapped region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    /// Loads.
    pub read: bool,
    /// Stores. Without it, stores trap as MMIO writes.
    pub write: bool,
    /// Instruction fetches.
    pub exec: bool,
}

impl Access {
    /// Read, write and execute: RAM.
    pub const ALL: Access = Access { read: true, write: true, exec: true };
    /// Read-only: stores trap.
    pub const READ: Access = Access { read: true, write: false, exec: false };
    /// Read and execute: firmware run in place, whose stores trap.
    pub const READ_EXEC: Access = Access { read: true, write: false, exec: true };
}

/// Maps host memory into the VM, from any thread, while it runs. Devices whose memory is
/// sometimes mapped and sometimes trapped (flash) hold one.
pub trait MemoryMapper: Send + Sync {
    /// Map `region` at its guest address with `access`.
    fn map(&self, region: &GuestMemory, access: Access) -> Result<()>;
    /// Remove `region` from the VM, so accesses to it trap as MMIO.
    fn unmap(&self, region: &GuestMemory) -> Result<()>;
}

/// A hypervisor with one VM.
pub trait Hypervisor: Sync {
    /// The backend's vCPU type.
    type Vcpu: Vcpu;

    /// Map guest RAM into the VM, readable, writable and executable.
    fn map_ram(&self, mem: &GuestMemory) -> Result<()>;
    /// Remove guest RAM from the VM.
    fn unmap_ram(&self, mem: &GuestMemory) -> Result<()>;
    /// Something that maps other regions (flash) into the VM, from any thread.
    fn mapper(&self) -> Arc<dyn MemoryMapper>;
    /// Create vCPU number `index` on the calling thread, which must be the thread that runs
    /// it.
    fn create_vcpu(&self, index: usize) -> Result<Self::Vcpu>;
    /// The guest's virtual counter now.
    fn counter(&self) -> u64;
    /// Make the guest's virtual counter read `value` now, for a restored VM to carry on
    /// where it was saved. Takes effect for vCPUs created afterwards.
    fn set_counter(&mut self, value: u64);
    /// The counter's frequency in Hz.
    fn counter_frequency(&self) -> u64;
    /// The most vCPUs this hypervisor can give a VM.
    fn max_vcpus(&self) -> usize;
    /// Create the hypervisor's own GICv3, with its distributor and redistributors at these
    /// guest addresses. Must come before any vCPU is created.
    fn create_gic(&self, _distributor: u64, _redistributors: u64) -> Result<Arc<dyn KernelGic>> {
        Err(Error::Config("this hypervisor has no GIC of its own".into()))
    }
    /// Whether the VM's vCPUs have EL2, so the guest can be a hypervisor itself.
    fn el2(&self) -> bool {
        false
    }
}
