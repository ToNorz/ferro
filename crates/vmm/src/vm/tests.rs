//! Whole-VM tests on the mock backend: each vCPU replays a script of exits, and the tests
//! check what the VMM did in response.

use std::time::{Duration, Instant};

use super::*;
use crate::Error;
use crate::arch::aarch64::psci::fid;
use crate::arch::aarch64::sysreg::{CNTV_CTL_EL0, CNTV_CVAL_EL0, ID_AA64PFR0_EL1, MPIDR_EL1, icc, mpidr};
use crate::arch::aarch64::timer::{VTIMER_INTID, ctl};
use crate::devices::pl011::tests::SharedBuf;
use crate::hypervisor::Reg;
use crate::hypervisor::mock::{MockHypervisor, Step};
use crate::spec::ConsoleSpec;
use crate::spec::tests::spec;

const UART_DR: u64 = layout::UART_BASE;
const UART_FR: u64 = layout::UART_BASE + 0x18;

fn system_off() -> Step {
    Step::hvc([fid::SYSTEM_OFF as u64, 0, 0, 0])
}

fn run(cpus: usize, scripts: Vec<Vec<Step>>) -> (Result<ExitReason>, MockHypervisor) {
    let hv = MockHypervisor::new(scripts);
    let result = Vm::new(hv.clone(), spec(cpus)).and_then(Vm::run);
    (result, hv)
}

fn writes(hv: &MockHypervisor, cpu: usize) -> Vec<(Reg, u64)> {
    hv.state(cpu).lock().unwrap().writes.clone()
}

#[test]
fn boots_prints_and_powers_off() {
    let out = SharedBuf::default();
    let mut spec = spec(1);
    spec.console = ConsoleSpec::new(out.clone());
    let hv = MockHypervisor::new(vec![vec![
        Step::mmio_write(UART_DR, 1, b'h' as u64),
        Step::mmio_write(UART_DR, 1, b'i' as u64),
        system_off(),
    ]]);
    let vm = Vm::new(hv.clone(), spec).unwrap();
    assert!(hv.ram_mapped());
    let (entry, dtb) = (vm.machine.boot.entry, vm.machine.boot.dtb);
    assert_eq!(vm.run().unwrap(), ExitReason::PowerOff);
    assert!(!hv.ram_mapped(), "dropping the VM unmaps RAM");
    assert_eq!(&*out.0.lock().unwrap(), b"hi");

    let state = hv.state(0);
    let state = state.lock().unwrap();
    assert_eq!(state.sys_regs[&MPIDR_EL1], mpidr(0));
    assert_eq!(state.sys_regs[&ID_AA64PFR0_EL1], 1 << 24, "advertises a GICv3 CPU interface");
    // Booted per the Linux protocol: x0 = DTB, PC = entry, EL1h with interrupts masked.
    assert_eq!(
        &state.writes[..5],
        &[(Reg::X(0), dtb), (Reg::X(1), 0), (Reg::X(2), 0), (Reg::X(3), 0), (Reg::Pc, entry)]
    );
    assert_eq!(state.regs[&Reg::Cpsr], 0x3c5);
    // Two emulated stores moved the PC on; HVC doesn't need to.
    assert_eq!(state.regs[&Reg::Pc], entry + 8);
    assert_eq!(state.regs[&Reg::X(0)], psci::SUCCESS);
}

#[test]
fn emulates_device_reads_and_unmapped_accesses() {
    let (result, hv) = run(
        1,
        vec![vec![
            Step::mmio_read(UART_FR, 4),
            Step::mmio_write(0x0f00_0000, 4, 7), // nothing there: ignored
            Step::mmio_read(0x0f00_0000, 4),     // nothing there: reads as zero
            system_off(),
        ]],
    );
    assert_eq!(result.unwrap(), ExitReason::PowerOff);
    let w = writes(&hv, 0);
    let x2: Vec<u64> = w.iter().filter(|(r, _)| *r == Reg::X(2)).map(|&(_, v)| v).collect();
    // Reset zeroes x2, then the flag register (TX empty, RX empty), then zero.
    assert_eq!(x2, vec![0, 0x90, 0]);
}

#[test]
fn reports_reset() {
    let (result, _) = run(1, vec![vec![Step::hvc([fid::SYSTEM_RESET as u64, 0, 0, 0])]]);
    assert_eq!(result.unwrap(), ExitReason::Reset);
}

#[test]
fn answers_firmware_queries() {
    let (result, hv) = run(
        1,
        vec![vec![
            Step::hvc([fid::VERSION as u64, 0, 0, 0]),
            Step::hvc([0x8400_00ff, 0, 0, 0]),
            Step::hvc([fid::FEATURES as u64, fid::CPU_ON_64 as u64, 0, 0]),
            system_off(),
        ]],
    );
    assert_eq!(result.unwrap(), ExitReason::PowerOff);
    let x0: Vec<u64> = writes(&hv, 0).iter().filter(|(r, _)| *r == Reg::X(0)).map(|&(_, v)| v).skip(1).collect();
    assert_eq!(x0, vec![psci::PSCI_VERSION_1_0, psci::NOT_SUPPORTED, psci::SUCCESS, psci::SUCCESS]);
}

#[test]
fn starts_secondary_vcpus_with_cpu_on() {
    let entry = layout::RAM_BASE + 0x1000;
    let (result, hv) = run(
        2,
        vec![
            // vCPU 0 starts vCPU 1, then idles until the VM ends.
            vec![Step::hvc([fid::CPU_ON_64 as u64, mpidr(1), entry, 0x1234]), Step::wfi()],
            // vCPU 1 says hello and powers the machine off.
            vec![Step::mmio_write(UART_DR, 1, b'!' as u64), system_off()],
        ],
    );
    assert_eq!(result.unwrap(), ExitReason::PowerOff);
    assert_eq!(hv.state(0).lock().unwrap().regs[&Reg::X(0)], psci::SUCCESS);
    let w = writes(&hv, 1);
    assert_eq!(&w[..5], &[(Reg::X(0), 0x1234), (Reg::X(1), 0), (Reg::X(2), 0), (Reg::X(3), 0), (Reg::Pc, entry)]);
    assert_eq!(hv.state(1).lock().unwrap().sys_regs[&MPIDR_EL1], mpidr(1));
}

#[test]
fn tracks_power_states() {
    let vm = Vm::new(MockHypervisor::default(), spec(2)).unwrap();
    let m = vm.handle().machine().clone();
    let entry = layout::RAM_BASE;
    assert_eq!(m.affinity_info(mpidr(1)), psci::affinity::OFF);
    assert_eq!(m.affinity_info(mpidr(0)), psci::affinity::ON_PENDING);
    assert_eq!(m.cpu_on(mpidr(7), entry, 0), psci::INVALID_PARAMETERS);
    assert_eq!(m.cpu_on(mpidr(1), 0x10, 0), psci::INVALID_ADDRESS);
    assert_eq!(m.cpu_on(mpidr(1), entry, 5), psci::SUCCESS);
    assert_eq!(m.cpu_on(mpidr(1), entry, 5), psci::ON_PENDING);
    assert_eq!(m.affinity_info(mpidr(1)), psci::affinity::ON_PENDING);
    assert_eq!(m.wait_for_power_on(1), Some(super::state::Start::Fresh { entry, context: 5 }));
    assert_eq!(m.affinity_info(mpidr(1)), psci::affinity::ON);
    assert_eq!(m.cpu_on(mpidr(1), entry, 5), psci::ALREADY_ON);
    m.power_off(1);
    assert_eq!(m.affinity_info(mpidr(1)), psci::affinity::OFF);
    vm.handle().stop();
    assert_eq!(m.wait_for_power_on(1), None, "a stopping VM starts nothing");
}

#[test]
fn cpu_off_parks_the_vcpu() {
    let entry = layout::RAM_BASE + 0x2000;
    let hv = MockHypervisor::new(vec![
        // vCPU 0 starts vCPU 1, then idles until the VM is stopped.
        vec![Step::hvc([fid::CPU_ON_64 as u64, mpidr(1), entry, 1]), Step::wfi()],
        // vCPU 1 turns itself off straight away.
        vec![Step::hvc([fid::CPU_OFF as u64, 0, 0, 0])],
    ]);
    let vm = Vm::new(hv.clone(), spec(2)).unwrap();
    let handle = vm.handle();
    let watcher = {
        let hv = hv.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut parked = false;
            while Instant::now() < deadline {
                parked = hv.runs(1) == 1 && handle.machine().affinity_info(mpidr(1)) == psci::affinity::OFF;
                if parked {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            handle.stop();
            parked
        })
    };
    assert_eq!(vm.run().unwrap(), ExitReason::Stopped);
    assert!(watcher.join().unwrap(), "vCPU 1 ran once and was then off");
}

#[test]
fn delivers_the_virtual_timer_through_the_gic() {
    let hv = MockHypervisor::new(vec![vec![
        // The timer fires.
        Step::vtimer().with_sys_reg(CNTV_CTL_EL0, ctl::ENABLE | ctl::ISTATUS),
        // The guest acknowledges the interrupt...
        Step::sysreg_read(icc::IAR1_EL1),
        // ...masks the timer and ends the interrupt.
        Step::sysreg_write(icc::EOIR1_EL1, VTIMER_INTID as u64)
            .with_sys_reg(CNTV_CTL_EL0, ctl::ENABLE | ctl::IMASK | ctl::ISTATUS),
        system_off(),
    ]]);
    let vm = Vm::new(hv.clone(), spec(1)).unwrap();
    boot_gic(vm.machine.irqchip.emulated().unwrap(), 1);
    assert_eq!(vm.run().unwrap(), ExitReason::PowerOff);

    let state = hv.state(0);
    let state = state.lock().unwrap();
    // Not pending at boot, pending once the timer fired, then handled.
    assert_eq!(state.irq_history, vec![false, true, false, false]);
    assert!(state.writes.contains(&(Reg::X(3), VTIMER_INTID as u64)), "IAR1 returned the timer's INTID");
    assert!(!state.vtimer_masked, "the timer is unmasked once the guest has dealt with it");
}

#[test]
fn wfi_returns_when_the_timer_is_due() {
    let hv = MockHypervisor::new(vec![vec![
        // Already due: no sleep at all.
        Step::wfi().with_sys_reg(CNTV_CTL_EL0, ctl::ENABLE).with_sys_reg(CNTV_CVAL_EL0, 500),
        // Due in 24,000 ticks = 1 ms at 24 MHz.
        Step::wfi().with_sys_reg(CNTV_CVAL_EL0, 1000 + 24_000),
        system_off(),
    ]]);
    hv.set_counter(1000);
    let start = Instant::now();
    let result = Vm::new(hv, spec(1)).and_then(Vm::run);
    assert_eq!(result.unwrap(), ExitReason::PowerOff);
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn stop_wakes_a_sleeping_vcpu() {
    let hv = MockHypervisor::new(vec![vec![Step::wfi()]]);
    let vm = Vm::new(hv, spec(1)).unwrap();
    let handle = vm.handle();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        handle.stop();
    });
    assert_eq!(vm.run().unwrap(), ExitReason::Stopped);
    stopper.join().unwrap();
}

#[test]
fn unexpected_exceptions_end_the_vm() {
    let (result, _) = run(1, vec![vec![Step::breakpoint()]]);
    let Err(Error::Guest(message)) = result else { panic!("expected a guest error, got {result:?}") };
    assert!(message.contains("BRK"), "{message}");

    let (result, _) = run(1, vec![vec![Step::undecodable_mmio(UART_DR)]]);
    let Err(Error::Guest(message)) = result else { panic!("expected a guest error, got {result:?}") };
    assert!(message.contains("can't be emulated"), "{message}");
}

/// Set the GIC up the way Linux does, through its registers.
fn boot_gic(gic: &Arc<Gic>, cpus: usize) {
    use crate::devices::bus::MmioDevice;
    let mut dist = GicDistributor(gic.clone());
    let mut redist = GicRedistributors(gic.clone());
    dist.write(0x0000, &0b1_0010u32.to_le_bytes()); // GICD_CTLR: ARE, enable group 1
    for cpu in 0..cpus as u64 {
        let frame = cpu * layout::GIC_REDIST_SIZE;
        redist.write(frame + 0x14, &0u32.to_le_bytes()); // GICR_WAKER: awake
        redist.write(frame + 0x1_0080, &u32::MAX.to_le_bytes()); // GICR_IGROUPR0: group 1
        redist.write(frame + 0x1_0100, &(1u32 << VTIMER_INTID).to_le_bytes()); // GICR_ISENABLER0
        assert!(gic.sysreg_write(cpu as usize, icc::PMR_EL1, 0xf0));
        assert!(gic.sysreg_write(cpu as usize, icc::IGRPEN1_EL1, 1));
    }
}

#[test]
fn virtio_devices_take_slots_in_order() {
    let disk = std::env::temp_dir().join(format!("ferro-vmm-vm-disk-{}", std::process::id()));
    std::fs::write(&disk, vec![0; 1 << 20]).unwrap();
    let mut spec = spec(1);
    spec.disks = vec![crate::DiskSpec { path: disk.clone(), read_only: true }];
    spec.entropy = true;
    let hv = MockHypervisor::new(vec![vec![
        Step::mmio_read(layout::virtio_mmio_base(0) + 8, 4), // DeviceID
        Step::mmio_read(layout::virtio_mmio_base(1) + 8, 4),
        Step::mmio_read(layout::virtio_mmio_base(2), 4), // MagicValue of an empty slot
        system_off(),
    ]]);
    let result = Vm::new(hv.clone(), spec).and_then(Vm::run);
    std::fs::remove_file(&disk).unwrap();
    assert_eq!(result.unwrap(), ExitReason::PowerOff);
    let x2: Vec<u64> = writes(&hv, 0).iter().filter(|(r, _)| *r == Reg::X(2)).map(|&(_, v)| v).collect();
    assert_eq!(x2, vec![0, 2, 4, 0], "block in slot 0, entropy in slot 1, nothing in slot 2");
}

#[test]
fn a_missing_disk_image_fails_to_build() {
    let mut spec = spec(1);
    spec.disks = vec![crate::DiskSpec { path: "/nonexistent/ferro.img".into(), read_only: false }];
    let Err(Error::File { path, .. }) = Vm::new(MockHypervisor::default(), spec) else {
        panic!("expected a file error")
    };
    assert_eq!(path, std::path::Path::new("/nonexistent/ferro.img"));
}

#[test]
fn the_power_button_is_pressed_then_released() {
    let vm = Vm::new(MockHypervisor::default(), spec(1)).unwrap();
    let m = vm.handle().machine().clone();
    let pin = |m: &Machine| {
        let mut data = [0; 4];
        assert!(m.bus.read(layout::GPIO_BASE + 0x3fc, &mut data));
        data[0] & (1 << crate::devices::pl061::POWER_BUTTON_PIN) != 0
    };
    assert!(!pin(&m));
    vm.handle().power_button();
    assert!(pin(&m), "pressed");
    let deadline = Instant::now() + Duration::from_secs(5);
    while pin(&m) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!pin(&m), "released");
}

#[test]
fn the_hypervisors_gic_takes_device_interrupts_and_waits_for_them() {
    use crate::devices::bus::MmioDevice;
    let hv = MockHypervisor::new(vec![vec![
        // Not on the bus: the hypervisor handles the GIC's registers.
        Step::mmio_read(layout::GIC_DIST_BASE + 4, 4),
        // Returns at once: the hypervisor waits in WFI itself.
        Step::wfi(),
        system_off(),
    ]])
    .with_gic();
    let mut s = spec(1);
    s.gic = GicKind::Hypervisor;
    let vm = Vm::new(hv.clone(), s).unwrap();
    assert!(vm.machine.irqchip.emulated().is_none());
    // A device's interrupt goes to the hypervisor's GIC: the PL011's receive interrupt.
    vm.machine.uart.lock().unwrap().write(0x38, &(1u32 << 4).to_le_bytes());
    vm.handle().console_input(b"x");
    assert!(hv.gic.level(layout::spi_intid(layout::spi::UART)));
    assert_eq!(vm.run().unwrap(), ExitReason::PowerOff);
    let state = hv.state(0);
    let state = state.lock().unwrap();
    assert!(state.irq_history.is_empty(), "the VMM never drives the vCPU's IRQ line");
    assert_eq!(state.regs[&Reg::X(2)], 0, "the unmapped read reads as zero");
}

#[test]
fn the_hypervisors_gic_creates_every_vcpu_in_order_before_any_runs() {
    // Its topology is fixed once a vCPU runs, so vCPU 0 waits for the others to exist; and
    // it hands out redistributors in creation order, so they're created in index order.
    for _ in 0..20 {
        let hv = MockHypervisor::new(vec![vec![system_off()]]).with_gic();
        let mut s = spec(4);
        s.gic = GicKind::Hypervisor;
        assert_eq!(Vm::new(hv.clone(), s).and_then(Vm::run).unwrap(), ExitReason::PowerOff);
        let first_run = hv.state(0).lock().unwrap().first_run_at.unwrap();
        for cpu in 1..4 {
            let created = hv.state(cpu).lock().unwrap().created_at;
            assert!(created < first_run, "vCPU {cpu} created first");
            assert!(
                hv.state(cpu - 1).lock().unwrap().created_at < created,
                "vCPU {cpu} created after vCPU {}",
                cpu - 1
            );
        }
    }
}

#[test]
fn the_hypervisors_gic_needs_a_hypervisor_with_one() {
    let mut s = spec(1);
    s.gic = GicKind::Hypervisor;
    assert!(Vm::new(MockHypervisor::new(vec![]), s).is_err());
}

#[test]
fn nested_guests_start_at_el2_and_call_psci_with_smc() {
    let mut s = spec(1);
    s.nested = true;
    assert!(Vm::new(MockHypervisor::new(vec![vec![]]).with_gic(), s).is_err(), "the hypervisor has no EL2");

    let hv = MockHypervisor::new(vec![vec![Step::smc([fid::SYSTEM_OFF as u64, 0, 0, 0])]]).with_el2();
    let mut s = spec(1);
    s.nested = true;
    let vm = Vm::new(hv.clone(), s).unwrap();
    assert!(vm.machine.irqchip.emulated().is_none(), "nested virtualization takes the hypervisor's GIC");
    assert_eq!(vm.run().unwrap(), ExitReason::PowerOff);
    let cpsr = writes(&hv, 0).into_iter().find(|(r, _)| *r == Reg::Cpsr).unwrap().1;
    assert_eq!(cpsr, 0x3c9, "EL2h, interrupts masked");
}
