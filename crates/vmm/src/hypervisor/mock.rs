//! A scripted backend for tests: each vCPU replays a list of exits, as if the guest had
//! made them, and records what the VMM did to its registers.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::{Access, ExceptionExit, Hypervisor, KernelGic, Kick, MemoryMapper, Reg, Vcpu, VcpuExit};
use crate::arch::aarch64::sysreg::SysReg;
use crate::devices::irq::IrqSink;
use crate::memory::GuestMemory;
use crate::{Error, Result};

/// One scripted exit, and the registers the "guest" set before it.
#[derive(Clone, Debug)]
pub struct Step {
    /// General registers the guest set before exiting.
    pub regs: Vec<(Reg, u64)>,
    /// System registers the guest set before exiting.
    pub sys_regs: Vec<(SysReg, u64)>,
    /// Why it exited.
    pub exit: VcpuExit,
}

const fn exception(class: u64, iss: u64, physical_address: u64) -> VcpuExit {
    VcpuExit::Exception(ExceptionExit {
        syndrome: (class << 26) | (1 << 25) | iss,
        virtual_address: 0,
        physical_address,
    })
}

impl Step {
    /// The guest stores `value` (of `size` bytes) from `x1` to device address `addr`.
    pub fn mmio_write(addr: u64, size: u8, value: u64) -> Step {
        let iss = (1 << 24) | ((size.trailing_zeros() as u64) << 22) | (1 << 16) | (1 << 15) | (1 << 6);
        Step { regs: vec![(Reg::X(1), value)], sys_regs: vec![], exit: exception(0x24, iss, addr) }
    }

    /// The guest loads `size` bytes from device address `addr` into `x2`.
    pub fn mmio_read(addr: u64, size: u8) -> Step {
        let iss = (1 << 24) | ((size.trailing_zeros() as u64) << 22) | (2 << 16) | (1 << 15);
        Step { regs: vec![], sys_regs: vec![], exit: exception(0x24, iss, addr) }
    }

    /// The guest makes an `HVC #0` call with these arguments.
    pub fn hvc(args: [u64; 4]) -> Step {
        let regs = args.iter().enumerate().map(|(i, &v)| (Reg::X(i as u8), v)).collect();
        Step { regs, sys_regs: vec![], exit: exception(0x16, 0, 0) }
    }

    /// The guest reads system register `reg` into `x3`.
    pub fn sysreg_read(reg: SysReg) -> Step {
        let (op0, op1, crn, crm, op2) = reg.fields();
        let iss = ((op0 as u64) << 20)
            | ((op2 as u64) << 17)
            | ((op1 as u64) << 14)
            | ((crn as u64) << 10)
            | (3 << 5)
            | ((crm as u64) << 1)
            | 1;
        Step { regs: vec![], sys_regs: vec![], exit: exception(0x18, iss, 0) }
    }

    /// The guest writes `value` from `x3` to system register `reg`.
    pub fn sysreg_write(reg: SysReg, value: u64) -> Step {
        let Step { exit, .. } = Step::sysreg_read(reg);
        let VcpuExit::Exception(mut e) = exit else { unreachable!() };
        e.syndrome &= !1;
        Step { regs: vec![(Reg::X(3), value)], sys_regs: vec![], exit: VcpuExit::Exception(e) }
    }

    /// The guest makes an `SMC #0` call with these arguments.
    pub fn smc(args: [u64; 4]) -> Step {
        let regs = args.iter().enumerate().map(|(i, &v)| (Reg::X(i as u8), v)).collect();
        Step { regs, sys_regs: vec![], exit: exception(0x17, 0, 0) }
    }

    /// The guest executes `WFI`.
    pub fn wfi() -> Step {
        Step { regs: vec![], sys_regs: vec![], exit: exception(0x01, 0, 0) }
    }

    /// The guest's virtual timer fires.
    pub fn vtimer() -> Step {
        Step { regs: vec![], sys_regs: vec![], exit: VcpuExit::VtimerActivated }
    }

    /// The guest hits `BRK`, an exception the VMM doesn't handle.
    pub fn breakpoint() -> Step {
        Step { regs: vec![], sys_regs: vec![], exit: exception(0x3c, 0, 0) }
    }

    /// The guest accesses device address `addr` with an instruction the syndrome doesn't
    /// describe (ISV clear), such as a load pair.
    pub fn undecodable_mmio(addr: u64) -> Step {
        Step { regs: vec![], sys_regs: vec![], exit: exception(0x24, 1 << 6, addr) }
    }

    /// The same step, with the guest also having set system register `reg` to `value`.
    pub fn with_sys_reg(mut self, reg: SysReg, value: u64) -> Step {
        self.sys_regs.push((reg, value));
        self
    }
}

/// What a mock vCPU's registers and lines looked like, for tests to inspect.
#[derive(Debug, Default)]
pub struct MockState {
    /// General registers, as the guest and the VMM left them.
    pub regs: HashMap<Reg, u64>,
    /// Every register write the VMM made, in order.
    pub writes: Vec<(Reg, u64)>,
    /// System registers.
    pub sys_regs: HashMap<SysReg, u64>,
    /// SIMD and floating-point registers.
    pub simd_regs: HashMap<u8, u128>,
    /// The IRQ line, as last set.
    pub irq_pending: bool,
    /// Every value `set_irq_pending` was given, in order.
    pub irq_history: Vec<bool>,
    /// Whether the virtual timer is masked.
    pub vtimer_masked: bool,
    /// How many times the vCPU was kicked out of the guest.
    pub kicks: usize,
    /// How many exits it has replayed.
    pub runs: usize,
    /// The hypervisor GIC's CPU interface registers.
    pub gic_cpu: Vec<(u16, u64)>,
    /// When it was created, on a clock the backend's vCPUs share.
    pub created_at: usize,
    /// When it first ran, on the same clock.
    pub first_run_at: Option<usize>,
}

/// A stand-in for the hypervisor's own GIC: records SPI levels and what it's given to
/// restore, and saves whatever `state` holds.
#[derive(Default)]
pub struct MockGic {
    /// Each SPI's level, as last set.
    pub levels: Mutex<HashMap<u32, bool>>,
    /// What `save` returns.
    pub state: Mutex<Vec<u8>>,
    /// What `restore` was given.
    pub restored: Mutex<Option<Vec<u8>>>,
}

impl MockGic {
    /// SPI `intid`'s level.
    pub fn level(&self, intid: u32) -> bool {
        self.levels.lock().unwrap().get(&intid).copied().unwrap_or(false)
    }
}

impl IrqSink for MockGic {
    fn set_irq_level(&self, intid: u32, level: bool) {
        self.levels.lock().unwrap().insert(intid, level);
    }
}

impl KernelGic for MockGic {
    fn save(&self) -> Result<Vec<u8>> {
        Ok(self.state.lock().unwrap().clone())
    }

    fn restore(&self, data: &[u8]) -> Result<()> {
        *self.restored.lock().unwrap() = Some(data.to_vec());
        Ok(())
    }
}

/// A backend whose vCPUs replay scripts. Clones share everything, so a test can keep one
/// to inspect after handing another to a VM.
#[derive(Clone, Default)]
pub struct MockHypervisor {
    scripts: Arc<Mutex<HashMap<usize, VecDeque<Step>>>>,
    states: Arc<Mutex<HashMap<usize, Arc<Mutex<MockState>>>>>,
    counter: Arc<AtomicU64>,
    mapped: Arc<AtomicBool>,
    /// What's mapped besides RAM.
    pub mapper: Arc<MockMapper>,
    /// Its own GIC, which `create_gic` hands out if `has_gic`.
    pub gic: Arc<MockGic>,
    has_gic: Arc<AtomicBool>,
    el2: Arc<AtomicBool>,
    clock: Arc<AtomicUsize>,
}

impl MockHypervisor {
    /// A backend where vCPU `i` replays `scripts[i]`.
    pub fn new(scripts: Vec<Vec<Step>>) -> MockHypervisor {
        let scripts = scripts.into_iter().map(VecDeque::from).enumerate().collect();
        MockHypervisor { scripts: Arc::new(Mutex::new(scripts)), ..Default::default() }
    }

    /// Give the backend a GIC of its own.
    pub fn with_gic(self) -> MockHypervisor {
        self.has_gic.store(true, Ordering::SeqCst);
        self
    }

    /// Give the backend EL2 (and a GIC, which nested virtualization needs).
    pub fn with_el2(self) -> MockHypervisor {
        self.el2.store(true, Ordering::SeqCst);
        self.with_gic()
    }

    /// The state of vCPU `index`, once it has been created.
    pub fn state(&self, index: usize) -> Arc<Mutex<MockState>> {
        self.states.lock().unwrap()[&index].clone()
    }

    /// How many times vCPU `index` has run, or 0 if it hasn't been created yet.
    pub fn runs(&self, index: usize) -> usize {
        self.states.lock().unwrap().get(&index).map_or(0, |s| s.lock().unwrap().runs)
    }

    /// Whether guest RAM is mapped.
    pub fn ram_mapped(&self) -> bool {
        self.mapped.load(Ordering::SeqCst)
    }

    /// Set the guest's counter.
    pub fn set_counter(&self, value: u64) {
        self.counter.store(value, Ordering::SeqCst);
    }
}

/// Records what's mapped, by guest address.
#[derive(Default)]
pub struct MockMapper {
    /// Mapped regions by guest address, with their access.
    pub mapped: Mutex<HashMap<u64, Access>>,
}

impl MemoryMapper for MockMapper {
    fn map(&self, region: &GuestMemory, access: Access) -> Result<()> {
        self.mapped.lock().unwrap().insert(region.base(), access);
        Ok(())
    }

    fn unmap(&self, region: &GuestMemory) -> Result<()> {
        self.mapped.lock().unwrap().remove(&region.base());
        Ok(())
    }
}

impl Hypervisor for MockHypervisor {
    type Vcpu = MockVcpu;

    fn mapper(&self) -> Arc<dyn MemoryMapper> {
        self.mapper.clone()
    }

    fn map_ram(&self, _mem: &GuestMemory) -> Result<()> {
        self.mapped.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn unmap_ram(&self, _mem: &GuestMemory) -> Result<()> {
        self.mapped.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn create_vcpu(&self, index: usize) -> Result<MockVcpu> {
        let script = self.scripts.lock().unwrap().remove(&index).unwrap_or_default();
        let created_at = self.clock.fetch_add(1, Ordering::SeqCst);
        let state = Arc::new(Mutex::new(MockState { created_at, ..MockState::default() }));
        self.states.lock().unwrap().insert(index, state.clone());
        Ok(MockVcpu { index, script, state, clock: self.clock.clone() })
    }

    fn counter(&self) -> u64 {
        self.counter.load(Ordering::SeqCst)
    }

    fn set_counter(&mut self, value: u64) {
        self.counter.store(value, Ordering::SeqCst);
    }

    fn counter_frequency(&self) -> u64 {
        24_000_000
    }

    fn max_vcpus(&self) -> usize {
        64
    }

    fn create_gic(&self, _distributor: u64, _redistributors: u64) -> Result<Arc<dyn KernelGic>> {
        if !self.has_gic.load(Ordering::SeqCst) {
            return Err(Error::Config("the mock has no GIC".into()));
        }
        Ok(self.gic.clone())
    }

    fn el2(&self) -> bool {
        self.el2.load(Ordering::SeqCst)
    }
}

/// A vCPU that replays its script.
pub struct MockVcpu {
    index: usize,
    script: VecDeque<Step>,
    state: Arc<Mutex<MockState>>,
    clock: Arc<AtomicUsize>,
}

impl Vcpu for MockVcpu {
    fn run(&mut self) -> Result<VcpuExit> {
        let step = self
            .script
            .pop_front()
            .ok_or_else(|| Error::Guest(format!("mock vCPU {} ran out of script", self.index)))?;
        let mut state = self.state.lock().unwrap();
        state.runs += 1;
        if state.first_run_at.is_none() {
            state.first_run_at = Some(self.clock.fetch_add(1, Ordering::SeqCst));
        }
        for (reg, value) in step.regs {
            state.regs.insert(reg, value);
        }
        for (reg, value) in step.sys_regs {
            state.sys_regs.insert(reg, value);
        }
        Ok(step.exit)
    }

    fn reg(&self, reg: Reg) -> Result<u64> {
        Ok(self.state.lock().unwrap().regs.get(&reg).copied().unwrap_or(0))
    }

    fn set_reg(&mut self, reg: Reg, value: u64) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.regs.insert(reg, value);
        state.writes.push((reg, value));
        Ok(())
    }

    fn sys_reg(&self, reg: SysReg) -> Result<u64> {
        Ok(self.state.lock().unwrap().sys_regs.get(&reg).copied().unwrap_or(0))
    }

    fn set_sys_reg(&mut self, reg: SysReg, value: u64) -> Result<()> {
        self.state.lock().unwrap().sys_regs.insert(reg, value);
        Ok(())
    }

    fn simd_reg(&self, n: u8) -> Result<u128> {
        Ok(self.state.lock().unwrap().simd_regs.get(&n).copied().unwrap_or(0))
    }

    fn set_simd_reg(&mut self, n: u8, value: u128) -> Result<()> {
        self.state.lock().unwrap().simd_regs.insert(n, value);
        Ok(())
    }

    fn set_irq_pending(&mut self, pending: bool) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.irq_pending = pending;
        state.irq_history.push(pending);
        Ok(())
    }

    fn set_vtimer_masked(&mut self, masked: bool) -> Result<()> {
        self.state.lock().unwrap().vtimer_masked = masked;
        Ok(())
    }

    fn kicker(&self) -> Arc<dyn Kick> {
        Arc::new(MockKicker(self.state.clone()))
    }

    fn gic_cpu_regs(&self) -> Result<Vec<(u16, u64)>> {
        Ok(self.state.lock().unwrap().gic_cpu.clone())
    }

    fn set_gic_cpu_regs(&mut self, regs: &[(u16, u64)]) -> Result<()> {
        self.state.lock().unwrap().gic_cpu = regs.to_vec();
        Ok(())
    }
}

struct MockKicker(Arc<Mutex<MockState>>);

impl Kick for MockKicker {
    fn kick(&self) {
        self.0.lock().unwrap().kicks += 1;
    }
}
