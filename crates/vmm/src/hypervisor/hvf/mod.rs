//! The Hypervisor.framework backend, for Apple Silicon Macs.
//!
//! Hypervisor.framework keeps one VM per process: [`Hvf::new`] creates it and dropping the
//! [`Hvf`] destroys it. vCPUs belong to the thread that created them, so [`HvfVcpu`] isn't
//! `Send`; its [`HvfKicker`] is, and makes it exit from any thread.
//!
//! The process needs the `com.apple.security.hypervisor` entitlement, or every call fails
//! with `HV_DENIED`.
//!
//! From macOS 15 the VM can have Hypervisor.framework's own GIC ([`gic`]), and on M3 and
//! newer chips its vCPUs can have EL2 ([`Hvf::with_el2`]), for nested virtualization.

mod ffi;
mod gic;

use std::marker::PhantomData;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use self::ffi::*;
use self::gic::{Api, HvGic};
use super::{Access, ExceptionExit, Hypervisor, KernelGic, Kick, MemoryMapper, Reg, Vcpu, VcpuExit};
use crate::arch::aarch64::sysreg::SysReg;
use crate::memory::GuestMemory;
use crate::{Error, Result};

/// Whether this process has a VM, which Hypervisor.framework allows only one of.
static VM_EXISTS: AtomicBool = AtomicBool::new(false);

/// Turn an `hv_return_t` into a `Result`, naming the call that failed.
fn check(call: &'static str, ret: hv_return_t) -> Result<()> {
    if ret == HV_SUCCESS { Ok(()) } else { Err(Error::Hypervisor { call, detail: return_name(ret) }) }
}

/// Use the framework's allocator so a page written by both the VMM and a vCPU
/// counts once in the process footprint. Ordinary mmap can charge both mappings.
pub(crate) fn allocate_ram(len: usize) -> Result<ptr::NonNull<u8>> {
    let mut addr = ptr::null_mut();
    // SAFETY: addr is a valid out-pointer and GuestMemory checked the page alignment.
    check("hv_vm_allocate", unsafe { hv_vm_allocate(&mut addr, len, HV_ALLOCATE_DEFAULT) })?;
    ptr::NonNull::new(addr.cast())
        .ok_or_else(|| Error::Hypervisor { call: "hv_vm_allocate", detail: "returned a null address".into() })
}

/// The range must be a live allocation from `allocate_ram` with no remaining users.
pub(crate) unsafe fn deallocate_ram(host: ptr::NonNull<u8>, len: usize) {
    // SAFETY: the caller owns the original allocation and has finished using it.
    let ret = unsafe { hv_vm_deallocate(host.as_ptr().cast(), len) };
    if ret != HV_SUCCESS {
        log::warn!("hv_vm_deallocate failed: {}", return_name(ret));
    }
}

/// This process's Hypervisor.framework VM.
pub struct Hvf {
    /// Subtracted from the host counter to give the guest's, so the guest's starts near 0.
    vtimer_offset: u64,
    counter_frequency: u64,
    max_vcpus: usize,
    /// The framework's GIC, once [`Hypervisor::create_gic`] has made it.
    gic: OnceLock<Arc<HvGic>>,
    /// Whether vCPUs have EL2.
    el2: bool,
}

impl Hvf {
    /// Create the VM. Fails if this process already has one.
    pub fn new() -> Result<Hvf> {
        Hvf::create(false)
    }

    /// Create the VM with EL2 for its vCPUs, so the guest can run VMs of its own (nested
    /// virtualization). Needs macOS 15 and an M3 or newer chip, and the VM needs the
    /// framework's GIC.
    pub fn with_el2() -> Result<Hvf> {
        if !Hvf::el2_supported() {
            return Err(Error::Config(
                "nested virtualization needs a Mac with an M3 chip or newer, on macOS 15 or later".into(),
            ));
        }
        Hvf::create(true)
    }

    /// Whether this Mac can give vCPUs EL2.
    pub fn el2_supported() -> bool {
        let Some(api) = Api::get() else { return false };
        let mut supported = false;
        // SAFETY: `supported` is a valid out-pointer.
        unsafe { (api.vm_config_get_el2_supported)(&mut supported) == HV_SUCCESS && supported }
    }

    /// Whether this Mac has Hypervisor.framework's GIC (macOS 15).
    pub fn gic_supported() -> bool {
        Api::get().is_some()
    }

    fn create(el2: bool) -> Result<Hvf> {
        if VM_EXISTS.swap(true, Ordering::SeqCst) {
            return Err(Error::Config("this process already runs a VM; Hypervisor.framework allows one".into()));
        }
        let created = if el2 {
            let api = Api::require("EL2")?;
            // SAFETY: creating a configuration object has no preconditions.
            let config = unsafe { (api.vm_config_create)() };
            // SAFETY: `config` is a live VM configuration (or NULL, which the calls refuse).
            let result = unsafe {
                check("hv_vm_config_set_el2_enabled", (api.vm_config_set_el2_enabled)(config, true))
                    .and_then(|()| check("hv_vm_create", hv_vm_create(config)))
            };
            gic::release(config);
            result
        } else {
            // SAFETY: NULL asks for the default configuration.
            check("hv_vm_create", unsafe { hv_vm_create(ptr::null_mut()) })
        };
        if let Err(e) = created {
            VM_EXISTS.store(false, Ordering::SeqCst);
            return Err(e);
        }
        let mut max: u32 = 0;
        // SAFETY: `max` is a valid out-pointer.
        let max_vcpus = match unsafe { hv_vm_get_max_vcpu_count(&mut max) } {
            HV_SUCCESS => max as usize,
            _ => 1,
        };
        let mut timebase = mach_timebase_info::default();
        // SAFETY: `timebase` is a valid out-pointer.
        unsafe { mach_timebase_info(&mut timebase) };
        // Ticks per second: the timebase converts ticks to nanoseconds as numer/denom.
        let counter_frequency = if timebase.numer == 0 {
            24_000_000
        } else {
            1_000_000_000 * timebase.denom as u64 / timebase.numer as u64
        };
        // SAFETY: no preconditions.
        let vtimer_offset = unsafe { mach_absolute_time() };
        Ok(Hvf { vtimer_offset, counter_frequency, max_vcpus, gic: OnceLock::new(), el2 })
    }
}

impl Drop for Hvf {
    fn drop(&mut self) {
        // SAFETY: every vCPU has been destroyed by now: they borrow the `Hvf` and live on
        // threads that have finished.
        let ret = unsafe { hv_vm_destroy() };
        if ret != HV_SUCCESS {
            log::warn!("hv_vm_destroy failed: {}", return_name(ret));
        }
        VM_EXISTS.store(false, Ordering::SeqCst);
    }
}

/// Maps regions into this process's one VM. Hypervisor.framework's mapping calls are
/// VM-wide and may be made from any thread.
struct HvfMapper;

impl MemoryMapper for HvfMapper {
    fn map(&self, region: &GuestMemory, access: Access) -> Result<()> {
        let mut flags = 0;
        for (on, flag) in
            [(access.read, HV_MEMORY_READ), (access.write, HV_MEMORY_WRITE), (access.exec, HV_MEMORY_EXEC)]
        {
            if on {
                flags |= flag;
            }
        }
        // SAFETY: the host range is the region's own page-aligned mapping, which the device
        // owning it keeps alive and unmaps before freeing.
        let ret = unsafe { hv_vm_map(region.host_address().cast(), region.base(), region.size() as usize, flags) };
        check("hv_vm_map", ret)
    }

    fn unmap(&self, region: &GuestMemory) -> Result<()> {
        // SAFETY: unmapping a range has no memory safety preconditions.
        check("hv_vm_unmap", unsafe { hv_vm_unmap(region.base(), region.size() as usize) })
    }
}

impl Hypervisor for Hvf {
    type Vcpu = HvfVcpu;

    fn mapper(&self) -> Arc<dyn MemoryMapper> {
        Arc::new(HvfMapper)
    }

    fn map_ram(&self, mem: &GuestMemory) -> Result<()> {
        let flags = HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC;
        // SAFETY: the host range is guest RAM's own page-aligned mapping, which outlives the
        // VM's use of it: the VM unmaps it before it's freed.
        let ret = unsafe { hv_vm_map(mem.host_address().cast(), mem.base(), mem.size() as usize, flags) };
        check("hv_vm_map", ret)
    }

    fn unmap_ram(&self, mem: &GuestMemory) -> Result<()> {
        // SAFETY: unmapping a range has no memory safety preconditions.
        check("hv_vm_unmap", unsafe { hv_vm_unmap(mem.base(), mem.size() as usize) })
    }

    fn create_gic(&self, distributor: u64, redistributors: u64) -> Result<Arc<dyn KernelGic>> {
        let gic = Arc::new(HvGic::create(distributor, redistributors)?);
        self.gic.set(gic.clone()).map_err(|_| Error::Config("the VM already has a GIC".into()))?;
        Ok(gic)
    }

    fn el2(&self) -> bool {
        self.el2
    }

    fn create_vcpu(&self, _index: usize) -> Result<HvfVcpu> {
        let mut id: hv_vcpu_t = 0;
        let mut exit: *const hv_vcpu_exit_t = ptr::null();
        // SAFETY: both out-pointers are valid; NULL asks for the default configuration.
        check("hv_vcpu_create", unsafe { hv_vcpu_create(&mut id, &mut exit, ptr::null_mut()) })?;
        let vcpu = HvfVcpu { id, exit, gic: self.gic.get().cloned(), _not_send: PhantomData };
        // SAFETY: `id` is a vCPU this thread owns.
        check("hv_vcpu_set_vtimer_offset", unsafe { hv_vcpu_set_vtimer_offset(id, self.vtimer_offset) })?;
        Ok(vcpu)
    }

    fn counter(&self) -> u64 {
        // SAFETY: no preconditions.
        unsafe { mach_absolute_time() }.wrapping_sub(self.vtimer_offset)
    }

    fn set_counter(&mut self, value: u64) {
        // SAFETY: no preconditions.
        self.vtimer_offset = unsafe { mach_absolute_time() }.wrapping_sub(value);
    }

    fn counter_frequency(&self) -> u64 {
        self.counter_frequency
    }

    fn max_vcpus(&self) -> usize {
        self.max_vcpus
    }
}

/// A Hypervisor.framework vCPU. Lives and dies on the thread that created it.
pub struct HvfVcpu {
    id: hv_vcpu_t,
    /// Where the framework writes why the vCPU exited. Valid while the vCPU exists.
    exit: *const hv_vcpu_exit_t,
    /// The framework's GIC, if the VM has it.
    gic: Option<Arc<HvGic>>,
    /// vCPUs must stay on their thread; the raw pointer above already makes this `!Send`,
    /// but say so explicitly.
    _not_send: PhantomData<*const ()>,
}

impl HvfVcpu {
    fn hv_reg(reg: Reg) -> hv_reg_t {
        match reg {
            Reg::X(n) => {
                debug_assert!(n <= 30, "x{n} doesn't exist");
                HV_REG_X0 + n as hv_reg_t
            }
            Reg::Pc => HV_REG_PC,
            Reg::Cpsr => HV_REG_CPSR,
            Reg::Fpcr => HV_REG_FPCR,
            Reg::Fpsr => HV_REG_FPSR,
        }
    }
}

impl Vcpu for HvfVcpu {
    fn run(&mut self) -> Result<VcpuExit> {
        // SAFETY: this thread owns the vCPU.
        check("hv_vcpu_run", unsafe { hv_vcpu_run(self.id) })?;
        // SAFETY: the framework filled in the exit structure, which lives as long as the vCPU.
        let exit = unsafe { *self.exit };
        Ok(match exit.reason {
            HV_EXIT_REASON_CANCELED => VcpuExit::Canceled,
            HV_EXIT_REASON_VTIMER_ACTIVATED => VcpuExit::VtimerActivated,
            HV_EXIT_REASON_EXCEPTION => VcpuExit::Exception(ExceptionExit {
                syndrome: exit.exception.syndrome,
                virtual_address: exit.exception.virtual_address,
                physical_address: exit.exception.physical_address,
            }),
            other => VcpuExit::Unknown(other),
        })
    }

    fn reg(&self, reg: Reg) -> Result<u64> {
        let mut value = 0;
        // SAFETY: this thread owns the vCPU; `value` is a valid out-pointer.
        check("hv_vcpu_get_reg", unsafe { hv_vcpu_get_reg(self.id, Self::hv_reg(reg), &mut value) })?;
        Ok(value)
    }

    fn set_reg(&mut self, reg: Reg, value: u64) -> Result<()> {
        // SAFETY: this thread owns the vCPU.
        check("hv_vcpu_set_reg", unsafe { hv_vcpu_set_reg(self.id, Self::hv_reg(reg), value) })
    }

    fn sys_reg(&self, reg: SysReg) -> Result<u64> {
        let mut value = 0;
        // SAFETY: this thread owns the vCPU; `value` is a valid out-pointer.
        check("hv_vcpu_get_sys_reg", unsafe { hv_vcpu_get_sys_reg(self.id, reg.encoding(), &mut value) })?;
        Ok(value)
    }

    fn set_sys_reg(&mut self, reg: SysReg, value: u64) -> Result<()> {
        // SAFETY: this thread owns the vCPU.
        check("hv_vcpu_set_sys_reg", unsafe { hv_vcpu_set_sys_reg(self.id, reg.encoding(), value) })
    }

    fn simd_reg(&self, n: u8) -> Result<u128> {
        let mut value = 0u128;
        // SAFETY: this thread owns the vCPU; `value` is a valid, aligned 16-byte out-pointer.
        check("hv_vcpu_get_simd_fp_reg", unsafe { hv_vcpu_get_simd_fp_reg(self.id, n as u32, &mut value) })?;
        Ok(value)
    }

    fn set_simd_reg(&mut self, n: u8, value: u128) -> Result<()> {
        // SAFETY: this thread owns the vCPU; `value` is a valid 16-byte value the shim loads.
        check("hv_vcpu_set_simd_fp_reg", unsafe { ferro_hv_vcpu_set_simd_fp_reg(self.id, n as u32, &value) })
    }

    fn set_irq_pending(&mut self, pending: bool) -> Result<()> {
        // SAFETY: this thread owns the vCPU.
        let ret = unsafe { hv_vcpu_set_pending_interrupt(self.id, HV_INTERRUPT_TYPE_IRQ, pending) };
        check("hv_vcpu_set_pending_interrupt", ret)
    }

    fn set_vtimer_masked(&mut self, masked: bool) -> Result<()> {
        // SAFETY: this thread owns the vCPU.
        check("hv_vcpu_set_vtimer_mask", unsafe { hv_vcpu_set_vtimer_mask(self.id, masked) })
    }

    fn kicker(&self) -> Arc<dyn Kick> {
        Arc::new(HvfKicker { id: self.id })
    }

    fn gic_cpu_regs(&self) -> Result<Vec<(u16, u64)>> {
        self.gic.as_ref().map_or(Ok(Vec::new()), |gic| gic.cpu_regs(self.id))
    }

    fn set_gic_cpu_regs(&mut self, regs: &[(u16, u64)]) -> Result<()> {
        self.gic.as_ref().map_or(Ok(()), |gic| gic.set_cpu_regs(self.id, regs))
    }
}

impl Drop for HvfVcpu {
    fn drop(&mut self) {
        // SAFETY: this thread owns the vCPU, and nothing uses it after this.
        let ret = unsafe { hv_vcpu_destroy(self.id) };
        if ret != HV_SUCCESS {
            log::warn!("hv_vcpu_destroy failed: {}", return_name(ret));
        }
    }
}

/// Makes an [`HvfVcpu`] exit, from any thread.
pub struct HvfKicker {
    id: hv_vcpu_t,
}

impl Kick for HvfKicker {
    fn kick(&self) {
        // SAFETY: `hv_vcpus_exit` may be called from any thread; the array is one valid ID.
        // A vCPU that has gone away just makes it return an error, which doesn't matter here.
        unsafe { hv_vcpus_exit(&self.id, 1) };
    }
}
