//! The per-vCPU run loop: run the guest, work out why it stopped, do what it asked.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::arch::aarch64::esr::{self, DataAbort, Exception, SysRegAccess};
use crate::arch::aarch64::psci::{self, Call};
use crate::arch::aarch64::sysreg::{
    CNTV_CTL_EL0, CNTV_CVAL_EL0, ID_AA64PFR0_EL1, ID_AA64PFR0_GIC_MASK, ID_AA64PFR0_GIC_V3, MPIDR_EL1,
    PSTATE_EL1H_MASKED, PSTATE_EL2H_MASKED, mpidr,
};
use crate::arch::aarch64::timer::{self, VTIMER_INTID};
use crate::hypervisor::{ExceptionExit, Hypervisor, Reg, Vcpu, VcpuExit};
use crate::vm::state::{CpuState, Start};
use crate::vm::{CpuWaker, ExitReason, Machine};
use crate::{Error, Result};

/// The register number that means "the zero register" in loads, stores and `MRS`/`MSR`.
const XZR: u8 = 31;
/// Accesses to unmapped device addresses are logged, but only this many, so a guest
/// probing for hardware can't flood the log.
const MAX_UNMAPPED_WARNINGS: usize = 20;
static UNMAPPED_WARNINGS: AtomicUsize = AtomicUsize::new(0);

/// What the run loop does after an exit.
enum Flow {
    /// Run the guest again.
    Continue,
    /// The guest turned this vCPU off (PSCI `CPU_OFF`).
    PowerOff,
}

/// The body of vCPU `index`'s thread: create the vCPU, then run it each time PSCI turns it
/// on, until the VM stops. Errors end the whole VM.
pub(crate) fn run_thread<H: Hypervisor>(hv: &H, machine: &Machine, index: usize) {
    if let Err(e) = run_vcpu(hv, machine, index) {
        machine.fail(e);
    }
}

fn run_vcpu<H: Hypervisor>(hv: &H, machine: &Machine, index: usize) -> Result<()> {
    if !machine.wait_to_create_vcpu(index) {
        return Ok(());
    }
    let mut vcpu = hv.create_vcpu(index)?;
    vcpu.set_sys_reg(MPIDR_EL1, mpidr(index))?;
    // Tell the guest its GIC CPU interface is system registers (which trap to our GIC).
    let pfr0 = vcpu.sys_reg(ID_AA64PFR0_EL1)?;
    vcpu.set_sys_reg(ID_AA64PFR0_EL1, (pfr0 & !ID_AA64PFR0_GIC_MASK) | ID_AA64PFR0_GIC_V3)?;
    let waker = Arc::new(CpuWaker { hv: vcpu.kicker(), doorbell: machine.cpus[index].doorbell.clone() });
    machine.cpus[index].set_waker(waker.clone());
    if let Some(gic) = machine.irqchip.emulated() {
        gic.set_kicker(index, waker);
    }
    if !machine.vcpus_created()? {
        return Ok(());
    }

    let mut runner = Runner { hv, machine, vcpu, index, vtimer_masked: false };
    while let Some(start) = machine.wait_for_power_on(index) {
        let started = match start {
            Start::Fresh { entry, context } => {
                log::debug!("vCPU {index} starting at {entry:#x}");
                runner.reset(entry, context)
            }
            Start::Restore(state) => {
                log::debug!("vCPU {index} resuming at {:#x}", state.pc);
                runner.vtimer_masked = state.vtimer_masked;
                state.apply(&mut runner.vcpu)
            }
        };
        let result = started.and_then(|()| runner.run());
        machine.leave_running();
        if result? {
            return Ok(());
        }
        machine.power_off(index);
        log::debug!("vCPU {index} off");
    }
    Ok(())
}

struct Runner<'a, H: Hypervisor> {
    hv: &'a H,
    machine: &'a Machine,
    vcpu: H::Vcpu,
    index: usize,
    /// Whether the virtual timer has fired and the guest hasn't dealt with it yet. The
    /// backend masks the timer when it fires; the loop unmasks it once the guest has.
    vtimer_masked: bool,
}

impl<H: Hypervisor> Runner<'_, H> {
    /// Set up the registers to start executing at `entry` with `x0` = `context`, at EL1
    /// (EL2 with nested virtualization) with interrupts masked and the MMU off, as the boot
    /// protocol and PSCI require.
    fn reset(&mut self, entry: u64, context: u64) -> Result<()> {
        self.vcpu.set_reg(Reg::X(0), context)?;
        for n in 1..=3 {
            self.vcpu.set_reg(Reg::X(n), 0)?;
        }
        self.vcpu.set_reg(Reg::Pc, entry)?;
        self.vcpu.set_reg(Reg::Cpsr, if self.machine.nested { PSTATE_EL2H_MASKED } else { PSTATE_EL1H_MASKED })
    }

    /// Run until the vCPU is turned off (`Ok(false)`) or the VM stops (`Ok(true)`).
    fn run(&mut self) -> Result<bool> {
        loop {
            if self.machine.stopping() {
                return Ok(true);
            }
            if self.machine.pausing() {
                let state = CpuState::capture(&self.vcpu, self.vtimer_masked)?;
                self.machine.park(self.index, state, self.hv.counter());
                continue;
            }
            // The hypervisor's GIC signals the vCPU itself; the VMM's says through its line.
            if let Some(gic) = self.machine.irqchip.emulated() {
                self.vcpu.set_irq_pending(gic.irq_line(self.index))?;
            }
            let exit = self.vcpu.run()?;
            if log::log_enabled!(log::Level::Trace) {
                log::trace!("vCPU {} exit at PC {:#x}: {exit:x?}", self.index, self.vcpu.reg(Reg::Pc).unwrap_or(0));
            }
            let flow = match exit {
                VcpuExit::Canceled => Flow::Continue,
                VcpuExit::VtimerActivated => {
                    match self.machine.irqchip.emulated() {
                        Some(gic) => {
                            gic.set_private_level(self.index, VTIMER_INTID, true);
                            self.vtimer_masked = true;
                        }
                        // The hypervisor's GIC takes the timer's interrupt itself.
                        None => self.vcpu.set_vtimer_masked(false)?,
                    }
                    Flow::Continue
                }
                VcpuExit::Exception(exit) => self.handle_exception(exit)?,
                VcpuExit::Unknown(reason) => {
                    return Err(Error::Guest(format!("vCPU {} exited for an unknown reason ({reason})", self.index)));
                }
            };
            if self.vtimer_masked {
                self.sync_vtimer()?;
            }
            if let Flow::PowerOff = flow {
                return Ok(false);
            }
        }
    }

    /// Once the guest has dealt with its timer, lower the timer interrupt and unmask the
    /// timer so it can fire again.
    fn sync_vtimer(&mut self) -> Result<()> {
        let asserted = timer::interrupt_asserted(self.vcpu.sys_reg(CNTV_CTL_EL0)?);
        if let Some(gic) = self.machine.irqchip.emulated() {
            gic.set_private_level(self.index, VTIMER_INTID, asserted);
        }
        if !asserted {
            self.vcpu.set_vtimer_masked(false)?;
            self.vtimer_masked = false;
        }
        Ok(())
    }

    fn handle_exception(&mut self, exit: ExceptionExit) -> Result<Flow> {
        match Exception::decode(exit.syndrome) {
            Exception::DataAbort(abort) => {
                self.handle_mmio(abort, exit.physical_address)?;
                self.skip_instruction()?;
            }
            Exception::SysReg(access) => {
                self.handle_sysreg(access)?;
                self.skip_instruction()?;
            }
            Exception::Wait { wfe } => {
                self.skip_instruction()?;
                if wfe {
                    std::thread::yield_now();
                } else {
                    self.wait_for_interrupt()?;
                }
            }
            // HVC's return address is already the next instruction; SMC's isn't.
            Exception::Hvc { .. } => return self.handle_psci(),
            Exception::Smc { .. } => {
                self.skip_instruction()?;
                return self.handle_psci();
            }
            Exception::Other { class } => {
                return Err(Error::Guest(format!(
                    "vCPU {} stopped on an unexpected exception: {} (ESR {:#x}) at PC {:#x}",
                    self.index,
                    esr::class_name(class),
                    exit.syndrome,
                    self.vcpu.reg(Reg::Pc).unwrap_or(0)
                )));
            }
        }
        Ok(Flow::Continue)
    }

    fn skip_instruction(&mut self) -> Result<()> {
        let pc = self.vcpu.reg(Reg::Pc)?;
        self.vcpu.set_reg(Reg::Pc, pc + 4)
    }

    fn read_gpr(&self, n: u8) -> Result<u64> {
        if n == XZR { Ok(0) } else { self.vcpu.reg(Reg::X(n)) }
    }

    fn write_gpr(&mut self, n: u8, value: u64) -> Result<()> {
        if n == XZR { Ok(()) } else { self.vcpu.set_reg(Reg::X(n), value) }
    }

    /// Emulate a load or store to a device register.
    fn handle_mmio(&mut self, abort: DataAbort, addr: u64) -> Result<()> {
        if !abort.valid {
            return Err(Error::Guest(format!(
                "vCPU {} accessed device memory at {addr:#x} with an instruction that can't be emulated (PC {:#x})",
                self.index,
                self.vcpu.reg(Reg::Pc).unwrap_or(0)
            )));
        }
        let size = abort.size as usize;
        let mapped = if abort.write {
            let value = self.read_gpr(abort.rt)?;
            self.machine.bus.write(addr, &value.to_le_bytes()[..size])
        } else {
            let mut bytes = [0; 8];
            let mapped = self.machine.bus.read(addr, &mut bytes[..size]);
            let mut value = u64::from_le_bytes(bytes);
            if abort.sign_extend {
                let shift = 64 - 8 * size as u32;
                value = (((value << shift) as i64) >> shift) as u64;
            }
            if !abort.sixty_four {
                value &= 0xffff_ffff;
            }
            self.write_gpr(abort.rt, value)?;
            mapped
        };
        if !mapped && UNMAPPED_WARNINGS.fetch_add(1, Ordering::Relaxed) < MAX_UNMAPPED_WARNINGS {
            let kind = if abort.write { "write to" } else { "read from" };
            log::warn!("vCPU {}: {size}-byte {kind} {addr:#x}, where there's no device", self.index);
        }
        Ok(())
    }

    /// Emulate `MRS`/`MSR` of a register the hypervisor trapped: the GIC's CPU interface,
    /// or something that reads as zero and ignores writes.
    fn handle_sysreg(&mut self, access: SysRegAccess) -> Result<()> {
        let gic = self.machine.irqchip.emulated();
        if access.read {
            let value = gic.and_then(|gic| gic.sysreg_read(self.index, access.reg)).unwrap_or_else(|| {
                log::debug!("vCPU {}: read of unhandled system register {:?}", self.index, access.reg);
                0
            });
            self.write_gpr(access.rt, value)
        } else {
            let value = self.read_gpr(access.rt)?;
            if !gic.is_some_and(|gic| gic.sysreg_write(self.index, access.reg, value)) {
                log::debug!("vCPU {}: write of unhandled system register {:?}", self.index, access.reg);
            }
            Ok(())
        }
    }

    /// `WFI`: sleep until an interrupt is signalled, the guest's timer is due, or the VM
    /// stops. With the hypervisor's GIC, the hypervisor does the waiting in the guest's
    /// `WFI`, and only knows what's pending, so this returns at once.
    fn wait_for_interrupt(&mut self) -> Result<()> {
        let slot = &self.machine.cpus[self.index];
        slot.doorbell.clear();
        let Some(gic) = self.machine.irqchip.emulated() else { return Ok(()) };
        if gic.irq_line(self.index) || self.machine.stopping() {
            return Ok(());
        }
        // While the timer is masked its interrupt is already with the GIC, so only another
        // interrupt can end the wait.
        let timeout = if self.vtimer_masked {
            None
        } else {
            let ctl = self.vcpu.sys_reg(CNTV_CTL_EL0)?;
            let cval = self.vcpu.sys_reg(CNTV_CVAL_EL0)?;
            match timer::ticks_until_interrupt(ctl, cval, self.hv.counter()) {
                // Due now: running the guest again makes the timer fire.
                Some(0) => return Ok(()),
                Some(ticks) => Some(timer::ticks_to_duration(ticks, self.hv.counter_frequency())),
                None => None,
            }
        };
        slot.doorbell.wait(timeout);
        Ok(())
    }

    /// Carry out a PSCI call and put the result in `x0`.
    fn handle_psci(&mut self) -> Result<Flow> {
        let mut args = [0; 4];
        for (n, arg) in args.iter_mut().enumerate() {
            *arg = self.vcpu.reg(Reg::X(n as u8))?;
        }
        let call = psci::decode(args);
        let m = self.machine;
        let result = match call {
            Call::Version => psci::PSCI_VERSION_1_0,
            Call::SmcccVersion => psci::SMCCC_VERSION_1_1,
            Call::Features { function } => psci::features(function),
            Call::MigrateInfoType => psci::MIGRATE_INFO_NOT_REQUIRED,
            Call::CpuSuspend => {
                // Every suspend is treated as standby, which PSCI allows.
                self.wait_for_interrupt()?;
                psci::SUCCESS
            }
            Call::CpuOff => return Ok(Flow::PowerOff),
            Call::CpuOn { target, entry, context } => m.cpu_on(target, entry, context),
            Call::AffinityInfo { target, level: 0 } => m.affinity_info(target),
            Call::AffinityInfo { .. } => psci::INVALID_PARAMETERS,
            Call::SystemOff => {
                log::info!("the guest powered off");
                m.request_exit(ExitReason::PowerOff);
                psci::SUCCESS
            }
            Call::SystemReset => {
                log::info!("the guest restarted");
                m.request_exit(ExitReason::Reset);
                psci::SUCCESS
            }
            Call::Unsupported { function } => {
                log::debug!("vCPU {}: unsupported firmware call {function:#x}", self.index);
                psci::NOT_SUPPORTED
            }
        };
        self.vcpu.set_reg(Reg::X(0), result)?;
        Ok(Flow::Continue)
    }
}
