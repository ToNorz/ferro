//! Pausing a running VM, saving it to a file, and building a VM from such a file.
//!
//! Pausing asks every vCPU to stop at the top of its run loop. Each one records its own
//! registers there, since Hypervisor.framework only lets a vCPU's own thread touch them,
//! and waits. vCPUs that are off, or turned on but not started, have no registers to
//! record; their power state is saved instead, and a CPU that's due to start waits until
//! the VM is resumed. With every vCPU still, the devices and RAM can't change underneath
//! the save (devices only do work for vCPUs, or for backends that queue it behind the
//! transports' locks, which saving takes).

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use super::{Irqchip, Machine, Power, Vm, VmHandle};
use crate::arch::aarch64::sysreg::{SAVED, SysReg};
use crate::hypervisor::{Hypervisor, Reg, Vcpu};
use crate::snapshot::{self, MAGIC, StateReader, StateWriter, VERSION};
use crate::spec::VmSpec;
use crate::{Error, Result};

/// RAM is saved in chunks of this size, and chunks of zeros are left out.
const RAM_CHUNK: usize = 1 << 20;
/// Marks the end of the RAM chunks.
const RAM_END: u64 = u64::MAX;

/// A vCPU's architectural state, as recorded when it paused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CpuState {
    pub(crate) x: [u64; 31],
    pub(crate) pc: u64,
    pub(crate) cpsr: u64,
    pub(crate) fpcr: u64,
    pub(crate) fpsr: u64,
    pub(crate) q: [u128; 32],
    /// System registers that could be read, with their values.
    pub(crate) sys: Vec<(SysReg, u64)>,
    /// Whether the virtual timer had fired and was masked until the guest dealt with it.
    pub(crate) vtimer_masked: bool,
    /// The CPU interface registers of the hypervisor's GIC, if the VM has it.
    pub(crate) gic_cpu: Vec<(u16, u64)>,
}

impl CpuState {
    /// Read `vcpu`'s state. Call on its own thread.
    pub(crate) fn capture(vcpu: &impl Vcpu, vtimer_masked: bool) -> Result<CpuState> {
        let mut x = [0; 31];
        for (n, v) in x.iter_mut().enumerate() {
            *v = vcpu.reg(Reg::X(n as u8))?;
        }
        let mut q = [0; 32];
        for (n, v) in q.iter_mut().enumerate() {
            *v = vcpu.simd_reg(n as u8)?;
        }
        // Registers this Mac can't read (pointer authentication keys on some chips, say)
        // are left out; there's nothing to put back for them either.
        let sys = SAVED.iter().filter_map(|&r| vcpu.sys_reg(r).ok().map(|v| (r, v))).collect();
        Ok(CpuState {
            x,
            pc: vcpu.reg(Reg::Pc)?,
            cpsr: vcpu.reg(Reg::Cpsr)?,
            fpcr: vcpu.reg(Reg::Fpcr)?,
            fpsr: vcpu.reg(Reg::Fpsr)?,
            q,
            sys,
            vtimer_masked,
            gic_cpu: vcpu.gic_cpu_regs()?,
        })
    }

    /// Put this state into `vcpu`. Call on its own thread.
    pub(crate) fn apply(&self, vcpu: &mut impl Vcpu) -> Result<()> {
        for &(reg, value) in &self.sys {
            vcpu.set_sys_reg(reg, value)?;
        }
        vcpu.set_gic_cpu_regs(&self.gic_cpu)?;
        for (n, &v) in self.x.iter().enumerate() {
            vcpu.set_reg(Reg::X(n as u8), v)?;
        }
        for (n, &v) in self.q.iter().enumerate() {
            vcpu.set_simd_reg(n as u8, v)?;
        }
        vcpu.set_reg(Reg::Fpcr, self.fpcr)?;
        vcpu.set_reg(Reg::Fpsr, self.fpsr)?;
        vcpu.set_reg(Reg::Pc, self.pc)?;
        vcpu.set_reg(Reg::Cpsr, self.cpsr)?;
        vcpu.set_vtimer_masked(self.vtimer_masked)
    }

    fn save(&self, w: &mut StateWriter) {
        self.x.iter().for_each(|&v| w.u64(v));
        for v in [self.pc, self.cpsr, self.fpcr, self.fpsr] {
            w.u64(v);
        }
        self.q.iter().for_each(|&v| w.u128(v));
        w.u64(self.sys.len() as u64);
        for &(reg, value) in &self.sys {
            w.u16(reg.encoding());
            w.u64(value);
        }
        w.bool(self.vtimer_masked);
        w.u64(self.gic_cpu.len() as u64);
        for &(reg, value) in &self.gic_cpu {
            w.u16(reg);
            w.u64(value);
        }
    }

    fn restore(r: &mut StateReader) -> Result<CpuState> {
        let mut x = [0; 31];
        for v in &mut x {
            *v = r.u64()?;
        }
        let (pc, cpsr, fpcr, fpsr) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
        let mut q = [0; 32];
        for v in &mut q {
            *v = r.u128()?;
        }
        let sys = (0..r.count(10)?).map(|_| Ok((SysReg::from_encoding(r.u16()?), r.u64()?))).collect::<Result<_>>()?;
        let vtimer_masked = r.bool()?;
        let gic_cpu = (0..r.count(10)?).map(|_| Ok((r.u16()?, r.u64()?))).collect::<Result<_>>()?;
        Ok(CpuState { x, pc, cpsr, fpcr, fpsr, q, sys, vtimer_masked, gic_cpu })
    }
}

/// How a vCPU thread starts running its vCPU.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Start {
    /// From reset, at `entry` with `x0 = context` (boot, or PSCI `CPU_ON`).
    Fresh { entry: u64, context: u64 },
    /// From a saved state.
    Restore(Box<CpuState>),
}

/// Who's paused.
#[derive(Default)]
pub(crate) struct PauseState {
    /// A pause was asked for and not yet ended.
    requested: bool,
    /// vCPU threads running their vCPUs.
    running: usize,
    /// Of those, the ones stopped for the pause.
    parked: usize,
}

impl Machine {
    /// Whether vCPUs should stop and park.
    pub(crate) fn pausing(&self) -> bool {
        self.pausing.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn pause_state(&self) -> std::sync::MutexGuard<'_, PauseState> {
        self.pause.lock().expect("pause lock poisoned")
    }

    /// Block until vCPU `index` is turned on (and the VM isn't paused), then mark it on.
    /// Returns how to start it, or `None` if the VM is stopping.
    pub(crate) fn wait_for_power_on(&self, index: usize) -> Option<Start> {
        let slot = &self.cpus[index];
        let mut power = slot.power();
        loop {
            if self.stopping() {
                return None;
            }
            if let Power::Starting { entry, context } = *power {
                let mut pause = self.pause_state();
                if !pause.requested {
                    pause.running += 1;
                    *power = Power::On;
                    let restore = slot.restore.lock().expect("restore lock poisoned").take();
                    return Some(match restore {
                        Some(state) => Start::Restore(state),
                        None => Start::Fresh { entry, context },
                    });
                }
            }
            power = slot.power_changed.wait(power).expect("vCPU power lock poisoned");
        }
    }

    /// A vCPU thread stopped running its vCPU (it's off, or the VM is stopping).
    pub(crate) fn leave_running(&self) {
        let mut pause = self.pause_state();
        pause.running -= 1;
        self.pause_changed.notify_all();
    }

    /// Called by vCPU `index`'s thread when a pause is asked for: record its state and wait
    /// until the VM resumes or stops.
    pub(crate) fn park(&self, index: usize, state: CpuState, counter: u64) {
        *self.parked[index].lock().expect("parked lock poisoned") = Some(state);
        *self.paused_counter.lock().expect("counter lock poisoned") = counter;
        let mut pause = self.pause_state();
        pause.parked += 1;
        self.pause_changed.notify_all();
        while pause.requested && !self.stopping() {
            pause = self.pause_changed.wait(pause).expect("pause lock poisoned");
        }
        pause.parked -= 1;
    }

    /// Stop every vCPU and wait until they all have.
    pub(crate) fn pause_all(&self) -> Result<()> {
        self.gate.close();
        self.pausing.store(true, std::sync::atomic::Ordering::SeqCst);
        self.pause_state().requested = true;
        for slot in &self.cpus {
            slot.wake();
        }
        let mut pause = self.pause_state();
        while pause.parked < pause.running && !self.stopping() {
            pause = self.pause_changed.wait(pause).expect("pause lock poisoned");
        }
        if self.stopping() {
            return Err(Error::State("the VM stopped while pausing".into()));
        }
        Ok(())
    }

    /// Let every vCPU carry on.
    pub(crate) fn resume_all(&self) {
        self.pausing.store(false, std::sync::atomic::Ordering::SeqCst);
        self.pause_state().requested = false;
        self.pause_changed.notify_all();
        for slot in &self.cpus {
            // Wake any vCPU that was turned on during the pause.
            drop(slot.power());
            slot.power_changed.notify_all();
        }
        self.gate.open();
    }

    /// Wake threads parked or waiting to pause, because the VM is stopping.
    pub(crate) fn wake_paused(&self) {
        drop(self.pause_state());
        self.pause_changed.notify_all();
    }

    /// Everything but RAM, while paused.
    fn save_machine(&self) -> Result<Vec<u8>> {
        let mut w = StateWriter::new();
        w.u64(self.cpus.len() as u64);
        w.u64(self.memory.size());
        for (index, slot) in self.cpus.iter().enumerate() {
            match *slot.power() {
                Power::Off => w.u8(0),
                Power::Starting { entry, context } => {
                    w.u8(1);
                    w.u64(entry);
                    w.u64(context);
                }
                Power::On => {
                    let parked = self.parked[index].lock().expect("parked lock poisoned");
                    let state = parked.as_ref().ok_or_else(|| Error::State(format!("vCPU {index} didn't pause")))?;
                    w.u8(2);
                    state.save(&mut w);
                }
            }
        }
        match &self.irqchip {
            Irqchip::Emulated(gic) => gic.save(&mut w),
            Irqchip::Kernel(gic) => {
                w.str("hv-gicv3");
                w.bytes(&gic.save()?);
            }
        }
        let devices: Vec<_> = self.bus.devices().collect();
        w.u64(devices.len() as u64);
        for (base, device) in devices {
            let mut d = StateWriter::new();
            device.lock().expect("device lock poisoned").save(&mut d);
            w.u64(base);
            w.bytes(&d.into_bytes());
        }
        w.u64(*self.paused_counter.lock().expect("counter lock poisoned"));
        Ok(w.into_bytes())
    }

    /// Write the paused VM to `out`: the header, the machine, then RAM.
    fn write_state(&self, out: &mut impl Write) -> Result<()> {
        let io = |source| Error::Os { context: "writing the saved state", source };
        out.write_all(MAGIC).map_err(io)?;
        out.write_all(&VERSION.to_le_bytes()).map_err(io)?;
        let machine = self.save_machine()?;
        out.write_all(&(machine.len() as u64).to_le_bytes()).map_err(io)?;
        out.write_all(&machine).map_err(io)?;
        let mut chunk = vec![0u8; RAM_CHUNK];
        let mut offset = 0;
        while offset < self.memory.size() {
            let len = RAM_CHUNK.min((self.memory.size() - offset) as usize);
            self.memory.read(self.memory.base() + offset, &mut chunk[..len])?;
            if chunk[..len].iter().any(|&b| b != 0) {
                out.write_all(&offset.to_le_bytes()).map_err(io)?;
                out.write_all(&(len as u64).to_le_bytes()).map_err(io)?;
                out.write_all(&chunk[..len]).map_err(io)?;
            }
            offset += len as u64;
        }
        out.write_all(&RAM_END.to_le_bytes()).map_err(io)?;
        out.flush().map_err(io)
    }
}

impl VmHandle {
    /// Stop every vCPU where it is. The VM keeps its state; [`VmHandle::resume`] carries
    /// on, [`VmHandle::save_state`] writes it out.
    pub fn pause(&self) -> Result<()> {
        self.machine.pause_all()
    }

    /// Whether the VM is paused.
    pub fn is_paused(&self) -> bool {
        self.machine.pausing()
    }

    /// Carry on after [`VmHandle::pause`].
    pub fn resume(&self) {
        self.machine.resume_all();
    }

    /// Write the paused VM to `path` (replacing it only once the new file is complete),
    /// for [`Vm::restore`] to build it again, even in another process.
    pub fn save_state(&self, path: &Path) -> Result<()> {
        if !self.machine.pausing() {
            return Err(Error::State("the VM must be paused to save it".into()));
        }
        if self.machine.nested {
            // Its EL2 state (and the GIC's hypervisor registers) aren't saved yet.
            return Err(Error::State("VMs with nested virtualization can't be saved yet".into()));
        }
        let tmp = path.with_extension("saving");
        let file_err = |source| Error::File { path: tmp.clone(), source };
        let file = File::create(&tmp).map_err(file_err)?;
        let mut out = BufWriter::with_capacity(4 << 20, file);
        let result = self.machine.write_state(&mut out).and_then(|()| {
            let file = out.into_inner().map_err(|e| Error::File { path: tmp.clone(), source: e.into_error() })?;
            file.sync_all().map_err(file_err)
        });
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        std::fs::rename(&tmp, path).map_err(|source| Error::File { path: path.to_owned(), source })
    }

    /// Suspend to disk: pause, save to `path`, and stop. [`Vm::run`] returns
    /// [`super::ExitReason::Stopped`]. If saving fails, the VM carries on running.
    pub fn suspend(&self, path: &Path) -> Result<()> {
        self.pause()?;
        if let Err(e) = self.save_state(path) {
            self.resume();
            return Err(e);
        }
        self.stop();
        Ok(())
    }
}

/// Whether the device at `base` is a virtio-mmio slot, which a saved state can lack: a device
/// added after the VM was saved (such as a newer VMM's balloon). Its guest was told only about
/// the slots it had, so it never touches the new one. (A device that changed kind is still
/// refused: each saved virtio device names its type.)
fn virtio_slot_added(base: u64) -> bool {
    let slots = crate::layout::VIRTIO_MMIO_BASE
        ..crate::layout::VIRTIO_MMIO_BASE + crate::layout::VIRTIO_MMIO_SLOTS as u64 * crate::layout::VIRTIO_MMIO_SIZE;
    slots.contains(&base)
}

impl<H: Hypervisor> Vm<H> {
    /// Build the VM `spec` describes, in the state saved at `path` by
    /// [`VmHandle::save_state`], ready to [`Vm::run`] from where it was. `spec` must
    /// describe the same machine (vCPUs, memory, devices) as when it was saved; its kernel
    /// or firmware is only used to build it and is then overwritten.
    pub fn restore(hv: H, spec: VmSpec, path: &Path) -> Result<Vm<H>> {
        let file_err = |source| Error::File { path: path.to_owned(), source };
        let mut input = BufReader::with_capacity(4 << 20, File::open(path).map_err(file_err)?);
        let mut magic = [0u8; MAGIC.len() + 4];
        input.read_exact(&mut magic).map_err(file_err)?;
        if !snapshot::is_state_file(&magic) {
            return Err(snapshot::bad(format!("{} isn't a Ferro VMM state file", path.display())));
        }
        let version = u32::from_le_bytes(magic[MAGIC.len()..].try_into().expect("4 bytes"));
        if version != VERSION {
            return Err(snapshot::bad(format!("it was saved by another version of the VMM (format {version})")));
        }
        let mut len = [0u8; 8];
        input.read_exact(&mut len).map_err(file_err)?;
        let len = u64::from_le_bytes(len);
        if len > 1 << 34 {
            return Err(snapshot::bad("the saved machine state is implausibly large"));
        }
        let mut machine = vec![0u8; len as usize];
        input.read_exact(&mut machine).map_err(file_err)?;
        let mut r = StateReader::new(&machine);

        let cpus = r.u64()? as usize;
        let memory = r.u64()?;
        if cpus != spec.cpus || memory != spec.memory_mib << 20 {
            return Err(snapshot::bad(format!(
                "it was saved with {cpus} vCPUs and {} MiB, but the VM now has {} and {} MiB",
                memory >> 20,
                spec.cpus,
                spec.memory_mib
            )));
        }
        let mut powers = Vec::with_capacity(cpus);
        for _ in 0..cpus {
            powers.push(match r.u8()? {
                0 => (Power::Off, None),
                1 => (Power::Starting { entry: r.u64()?, context: r.u64()? }, None),
                2 => (Power::Starting { entry: 0, context: 0 }, Some(Box::new(CpuState::restore(&mut r)?))),
                _ => return Err(snapshot::bad("unknown saved vCPU power state")),
            });
        }
        // The rest of the machine's state is read into the VM once it's built.
        let gic_and_devices = &machine[machine.len() - r.remaining()..];
        let screen = spec.display.clone();
        let vm = Vm::new(hv, spec)?;
        // Resumed, the guest's screen is back as it was: no splash.
        if let Some(screen) = screen {
            screen.set_splash(false);
        }
        let m = &vm.machine;
        for (slot, (power, restore)) in m.cpus.iter().zip(powers) {
            *slot.power() = power;
            *slot.restore.lock().expect("restore lock poisoned") = restore;
        }
        let mut r = StateReader::new(gic_and_devices);
        match &m.irqchip {
            Irqchip::Emulated(gic) => gic.restore(&mut r)?,
            Irqchip::Kernel(_) => {
                // Put back once every vCPU exists, before any runs (`Machine::vcpus_created`).
                r.expect_tag("hv-gicv3")?;
                *m.kernel_gic_state.lock().expect("GIC state lock poisoned") = Some(r.bytes()?.to_vec());
            }
        }
        let devices: Vec<_> = m.bus.devices().collect();
        let saved_count = r.count(16)?;
        let mut saved = Vec::with_capacity(saved_count);
        for _ in 0..saved_count {
            saved.push((r.u64()?, r.bytes()?));
        }
        let mut saved = saved.into_iter().peekable();
        for (base, device) in devices {
            match saved.peek() {
                Some(&(saved_base, bytes)) if saved_base == base => {
                    saved.next();
                    let mut d = StateReader::new(bytes);
                    device.lock().expect("device lock poisoned").restore(&mut d)?;
                    d.finish(&format!("device at {base:#x}"))?;
                }
                // A virtio slot added since the VM was saved (a newer VMM's device, say): the
                // guest was never told about it, so it stays as built.
                _ if virtio_slot_added(base) => {}
                Some(&(saved_base, _)) => {
                    return Err(snapshot::bad(format!(
                        "the saved state has a device at {saved_base:#x} where this VM has one at {base:#x}"
                    )));
                }
                None => return Err(snapshot::bad("the VM has different devices from when it was suspended")),
            }
        }
        if saved.next().is_some() {
            return Err(snapshot::bad("the VM has different devices from when it was suspended"));
        }
        let counter = r.u64()?;
        r.finish("machine")?;

        // RAM: zeros except for the chunks saved.
        m.memory.zero(m.memory.base(), m.memory.size() as usize)?;
        let mut chunk = Vec::new();
        loop {
            let mut header = [0u8; 8];
            input.read_exact(&mut header).map_err(file_err)?;
            let offset = u64::from_le_bytes(header);
            if offset == RAM_END {
                break;
            }
            input.read_exact(&mut header).map_err(file_err)?;
            let len = u64::from_le_bytes(header);
            if len > RAM_CHUNK as u64 || offset.checked_add(len).is_none_or(|end| end > m.memory.size()) {
                return Err(snapshot::bad("a saved RAM chunk is outside guest RAM"));
            }
            chunk.resize(len as usize, 0);
            input.read_exact(&mut chunk).map_err(file_err)?;
            m.memory.write(m.memory.base() + offset, &chunk)?;
        }
        let mut vm = vm;
        vm.hv.set_counter(counter);
        Ok(vm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hypervisor::mock::{MockHypervisor, MockVcpu};

    #[test]
    fn cpu_state_round_trips() {
        let hv = MockHypervisor::new(vec![vec![]]);
        let mut vcpu: MockVcpu = hv.create_vcpu(0).unwrap();
        for n in 0..31 {
            vcpu.set_reg(Reg::X(n), 100 + n as u64).unwrap();
        }
        vcpu.set_reg(Reg::Pc, 0x4008_0000).unwrap();
        vcpu.set_reg(Reg::Fpsr, 0x10).unwrap();
        vcpu.set_simd_reg(31, u128::MAX - 1).unwrap();
        vcpu.set_sys_reg(SAVED[2], 0x30d0_0801).unwrap();
        vcpu.set_gic_cpu_regs(&[(0xc230, 0xf0), (0xc667, 1)]).unwrap();
        let state = CpuState::capture(&vcpu, true).unwrap();
        assert_eq!(state.sys.len(), SAVED.len(), "the mock can read them all");

        let mut w = StateWriter::new();
        state.save(&mut w);
        let bytes = w.into_bytes();
        let back = CpuState::restore(&mut StateReader::new(&bytes)).unwrap();
        assert_eq!(back, state);

        hv.set_counter(5);
        let mut fresh = hv.create_vcpu(1).unwrap();
        back.apply(&mut fresh).unwrap();
        assert_eq!(fresh.reg(Reg::X(30)).unwrap(), 130);
        assert_eq!(fresh.reg(Reg::Pc).unwrap(), 0x4008_0000);
        assert_eq!(fresh.simd_reg(31).unwrap(), u128::MAX - 1);
        assert_eq!(fresh.sys_reg(SAVED[2]).unwrap(), 0x30d0_0801);
        assert_eq!(fresh.gic_cpu_regs().unwrap(), vec![(0xc230, 0xf0), (0xc667, 1)]);
        assert_eq!(hv.counter(), 5);
    }

    #[test]
    fn saves_and_restores_the_hypervisors_gic() {
        use crate::arch::aarch64::psci::fid;
        use crate::hypervisor::mock::Step;
        use crate::spec::GicKind;
        use crate::spec::tests::spec;
        let kernel_spec = || {
            let mut s = spec(1);
            s.gic = GicKind::Hypervisor;
            s
        };
        let path = std::env::temp_dir().join(format!("ferro-vmm-gic-{}.state", std::process::id()));
        let hv = MockHypervisor::new(vec![vec![]]).with_gic();
        *hv.gic.state.lock().unwrap() = b"the GIC's own bytes".to_vec();
        let vm = Vm::new(hv, kernel_spec()).unwrap();
        // Saved before vCPU 0 has run, so it has no registers to record yet.
        vm.machine.write_state(&mut File::create(&path).unwrap()).unwrap();
        drop(vm);

        let off = Step::hvc([fid::SYSTEM_OFF as u64, 0, 0, 0]);
        let hv = MockHypervisor::new(vec![vec![off]]).with_gic();
        let back = Vm::restore(hv.clone(), kernel_spec(), &path).unwrap();
        assert!(hv.gic.restored.lock().unwrap().is_none(), "not until every vCPU exists");
        assert_eq!(back.run().unwrap(), super::super::ExitReason::PowerOff);
        assert_eq!(hv.gic.restored.lock().unwrap().as_deref(), Some(&b"the GIC's own bytes"[..]));

        // A VM with the VMM's own GIC can't take it.
        assert!(Vm::restore(MockHypervisor::new(vec![]), spec(1), &path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_vm_saved_without_a_balloon_resumes_with_one() {
        use crate::devices::virtio::balloon::BalloonControl;
        use crate::spec::tests::spec;
        let path = std::env::temp_dir().join(format!("ferro-vmm-balloon-{}.state", std::process::id()));
        let vm = Vm::new(MockHypervisor::new(vec![vec![]]), spec(1)).unwrap();
        vm.machine.write_state(&mut File::create(&path).unwrap()).unwrap();
        drop(vm);

        let mut with_balloon = spec(1);
        with_balloon.balloon = Some(BalloonControl::new());
        assert!(Vm::restore(MockHypervisor::new(vec![]), with_balloon, &path).is_ok(), "a new virtio slot");

        // The other way round, a device the VM no longer has, is refused.
        let mut with_balloon = spec(1);
        with_balloon.balloon = Some(BalloonControl::new());
        let vm = Vm::new(MockHypervisor::new(vec![vec![]]), with_balloon).unwrap();
        vm.machine.write_state(&mut File::create(&path).unwrap()).unwrap();
        drop(vm);
        assert!(Vm::restore(MockHypervisor::new(vec![]), spec(1), &path).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
