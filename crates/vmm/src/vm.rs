//! Building a VM and running it to completion.
//!
//! [`Vm::new`] lays out guest RAM, loads the kernel, builds the devices and the device tree.
//! [`Vm::run`] starts one thread per vCPU and returns when the guest powers off or resets,
//! or something stops it. [`VmHandle`] controls a running VM from other threads.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::arch::aarch64::linux::{self, BootLayout};
use crate::arch::aarch64::sysreg::{affinity_of, mpidr_affinity};
use crate::arch::aarch64::{acpi, fdt, psci};
use crate::devices::bus::MmioBus;
use crate::devices::fw_cfg::{self, FwCfg};
use crate::devices::gic::{Gic, GicDistributor, GicRedistributors};
use crate::devices::irq::{IrqLine, IrqSink};
use crate::devices::nvme::Nvme;
use crate::devices::pci::{self, EcamHost, PciBus, PciMmioWindow};
use crate::devices::pflash::Pflash;
use crate::devices::pl011::Pl011;
use crate::devices::pl031::Pl031;
use crate::devices::pl061::{POWER_BUTTON_PIN, Pl061};
use crate::devices::ramfb::{self, Ramfb};
use crate::devices::usb::{Hid, HidInput, HidKind, UsbDevice};
use crate::devices::usb_storage::UsbCdrom;
use crate::devices::virtio::balloon::Balloon;
use crate::devices::virtio::block::Block;
use crate::devices::virtio::console::Console;
use crate::devices::virtio::fs::Fs;
use crate::devices::virtio::gpu::Gpu;
use crate::devices::virtio::input::{self, Input, InputEvent, InputEvents, Kind as InputKind};
use crate::devices::virtio::net::{Net, NetRx};
use crate::devices::virtio::rng::Rng;
use crate::devices::virtio::sound::Sound;
use crate::devices::virtio::{DeviceWaker, GateJob, MmioTransport, VirtioDevice, WorkGate};
use crate::devices::xhci::{SharedXhci, Xhci};
use crate::display::MouseButton;
use crate::hypervisor::{Hypervisor, KernelGic, Kick};
use crate::layout::{self, spi, spi_intid};
use crate::memory::GuestMemory;
use crate::spec::{Boot, BootDevice, GicKind, VmSpec};
use crate::{Error, Result, entropy, vcpu};

/// Why a VM stopped running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// The guest powered off.
    PowerOff,
    /// The guest asked to restart. Build a new VM to boot it again.
    Reset,
    /// [`VmHandle::stop`] stopped it.
    Stopped,
}

/// A vCPU's power state, which PSCI changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Power {
    Off,
    /// `CPU_ON` was called (or it's the boot vCPU); its thread hasn't started it yet.
    Starting {
        entry: u64,
        context: u64,
    },
    On,
}

/// Wakes a vCPU thread that's sleeping in `WFI`.
#[derive(Default)]
pub(crate) struct Doorbell {
    rung: Mutex<bool>,
    cond: Condvar,
}

impl Doorbell {
    pub(crate) fn ring(&self) {
        *self.rung.lock().expect("doorbell lock poisoned") = true;
        self.cond.notify_all();
    }

    /// Forget earlier rings. Call before checking whether to sleep, then [`Doorbell::wait`],
    /// so a ring in between isn't lost.
    pub(crate) fn clear(&self) {
        *self.rung.lock().expect("doorbell lock poisoned") = false;
    }

    /// Sleep until rung or until `timeout` passes.
    pub(crate) fn wait(&self, timeout: Option<Duration>) {
        let rung = self.rung.lock().expect("doorbell lock poisoned");
        let mut rung = match timeout {
            Some(t) => self.cond.wait_timeout_while(rung, t, |r| !*r).expect("doorbell lock poisoned").0,
            None => self.cond.wait_while(rung, |r| !*r).expect("doorbell lock poisoned"),
        };
        *rung = false;
    }
}

/// Makes a vCPU notice something: kicks it out of the guest and rings its doorbell, in
/// case it's in `WFI`.
pub(crate) struct CpuWaker {
    pub(crate) hv: Arc<dyn Kick>,
    pub(crate) doorbell: Arc<Doorbell>,
}

impl Kick for CpuWaker {
    fn kick(&self) {
        self.hv.kick();
        self.doorbell.ring();
    }
}

/// One vCPU's shared state.
pub(crate) struct CpuSlot {
    power: Mutex<Power>,
    power_changed: Condvar,
    pub(crate) doorbell: Arc<Doorbell>,
    waker: Mutex<Option<Arc<CpuWaker>>>,
    /// A saved state to start from instead of reset, for a restored VM.
    restore: Mutex<Option<Box<state::CpuState>>>,
}

impl CpuSlot {
    fn new(power: Power) -> CpuSlot {
        CpuSlot {
            power: Mutex::new(power),
            power_changed: Condvar::new(),
            doorbell: Arc::new(Doorbell::default()),
            waker: Mutex::new(None),
            restore: Mutex::new(None),
        }
    }

    fn power(&self) -> MutexGuard<'_, Power> {
        self.power.lock().expect("vCPU power lock poisoned")
    }

    pub(crate) fn set_waker(&self, waker: Arc<CpuWaker>) {
        *self.waker.lock().expect("vCPU waker lock poisoned") = Some(waker);
    }

    fn wake(&self) {
        match &*self.waker.lock().expect("vCPU waker lock poisoned") {
            Some(waker) => waker.kick(),
            None => self.doorbell.ring(),
        }
    }
}

/// How the VM ended, recorded by whichever thread ended it first.
enum Outcome {
    Exit(ExitReason),
    Error(crate::Error),
}

/// Everything the vCPU threads share: memory, devices, and vCPU states.
pub(crate) struct Machine {
    pub(crate) memory: Arc<GuestMemory>,
    pub(crate) bus: MmioBus,
    pub(crate) irqchip: Irqchip,
    /// Whether the vCPUs have EL2 (nested virtualization).
    pub(crate) nested: bool,
    /// With the hypervisor's GIC: how many vCPUs have been created, and whether all have
    /// (and the GIC's saved state, if any, is back), so they may run.
    created: Mutex<(usize, bool)>,
    created_changed: Condvar,
    /// The hypervisor's GIC's state from a saved VM, put back once every vCPU exists.
    pub(crate) kernel_gic_state: Mutex<Option<Vec<u8>>>,
    pub(crate) uart: Arc<Mutex<Pl011>>,
    pub(crate) gpio: Arc<Mutex<Pl061>>,
    keyboard: Option<Arc<InputEvents>>,
    tablet: Option<Arc<InputEvents>>,
    /// The USB keyboard and tablet, when input is USB.
    usb_hid: Option<(HidInput, HidInput)>,
    /// The firmware's framebuffer and the screen it's copied onto.
    ramfb: Option<(Arc<Ramfb>, crate::display::Screen)>,
    pub(crate) cpus: Vec<CpuSlot>,
    pub(crate) boot: BootLayout,
    stopping: AtomicBool,
    outcome: Mutex<Option<Outcome>>,
    /// Pausing (see `state`): the flag vCPUs check, who's parked, and what they recorded.
    pausing: AtomicBool,
    /// Holds back device work from other threads while the VM isn't running.
    gate: Arc<WorkGate>,
    pause: Mutex<state::PauseState>,
    pause_changed: Condvar,
    parked: Vec<Mutex<Option<state::CpuState>>>,
    paused_counter: Mutex<u64>,
}

/// The guest's interrupt controller.
pub(crate) enum Irqchip {
    /// The VMM's own GICv3.
    Emulated(Arc<Gic>),
    /// The hypervisor's.
    Kernel(Arc<dyn KernelGic>),
}

impl Irqchip {
    /// The VMM's GIC, if that's the one the guest has.
    pub(crate) fn emulated(&self) -> Option<&Arc<Gic>> {
        match self {
            Irqchip::Emulated(gic) => Some(gic),
            Irqchip::Kernel(_) => None,
        }
    }

    /// Where device interrupts go.
    fn sink(&self) -> Arc<dyn IrqSink> {
        match self {
            Irqchip::Emulated(gic) => gic.clone(),
            Irqchip::Kernel(gic) => gic.clone(),
        }
    }
}

impl Machine {
    /// With the hypervisor's GIC, called by vCPU `index`'s thread before it creates its
    /// vCPU: wait for its turn, since the hypervisor gives out redistributors in the order
    /// vCPUs are created, and the guest finds its own by its MPIDR's affinity. Created out
    /// of order, vCPU 0 would get vCPU 1's redistributor, and firmware (which only sets up
    /// vCPU 0's) would never see its timer's interrupt. Returns `false` if the VM is
    /// stopping.
    pub(crate) fn wait_to_create_vcpu(&self, index: usize) -> bool {
        if self.irqchip.emulated().is_some() {
            return true;
        }
        let mut created = self.created.lock().expect("vCPU creation lock poisoned");
        while created.0 < index {
            if self.stopping() {
                return false;
            }
            created = self
                .created_changed
                .wait_timeout(created, Duration::from_millis(50))
                .expect("vCPU creation lock poisoned")
                .0;
        }
        true
    }

    /// With the hypervisor's GIC, called by each vCPU thread once it has created its vCPU
    /// and set its MPIDR:
    /// wait until every vCPU exists (the GIC's topology is fixed once one runs), and put
    /// the GIC's saved state back before any runs. Returns `false` if the VM is stopping.
    pub(crate) fn vcpus_created(&self) -> Result<bool> {
        let Irqchip::Kernel(gic) = &self.irqchip else { return Ok(true) };
        let mut created = self.created.lock().expect("vCPU creation lock poisoned");
        created.0 += 1;
        self.created_changed.notify_all();
        if created.0 == self.cpus.len() {
            if let Some(state) = self.kernel_gic_state.lock().expect("GIC state lock poisoned").take() {
                gic.restore(&state)?;
            }
            created.1 = true;
            self.created_changed.notify_all();
        }
        while !created.1 {
            if self.stopping() {
                return Ok(false);
            }
            created = self
                .created_changed
                .wait_timeout(created, Duration::from_millis(50))
                .expect("vCPU creation lock poisoned")
                .0;
        }
        Ok(true)
    }

    /// Whether the VM is shutting down; every vCPU thread should return.
    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// End the VM: record why (unless something already did) and make every vCPU notice.
    pub(crate) fn request_exit(&self, reason: ExitReason) {
        self.finish(Outcome::Exit(reason));
    }

    /// End the VM because of an error.
    pub(crate) fn fail(&self, error: crate::Error) {
        log::error!("{error}");
        self.finish(Outcome::Error(error));
    }

    fn finish(&self, outcome: Outcome) {
        self.outcome.lock().expect("outcome lock poisoned").get_or_insert(outcome);
        self.stopping.store(true, Ordering::SeqCst);
        for slot in &self.cpus {
            // Take the power lock so a thread about to wait for CPU_ON sees `stopping`.
            drop(slot.power());
            slot.power_changed.notify_all();
            slot.wake();
        }
        self.wake_paused();
    }

    /// PSCI `CPU_OFF` for vCPU `index`.
    pub(crate) fn power_off(&self, index: usize) {
        *self.cpus[index].power() = Power::Off;
    }

    fn cpu_index(&self, target: u64) -> Option<usize> {
        let affinity = affinity_of(target);
        (0..self.cpus.len()).find(|&i| mpidr_affinity(i) == affinity)
    }

    /// PSCI `CPU_ON`.
    pub(crate) fn cpu_on(&self, target: u64, entry: u64, context: u64) -> u64 {
        let Some(index) = self.cpu_index(target) else { return psci::INVALID_PARAMETERS };
        if !self.memory.contains(entry, 4) {
            return psci::INVALID_ADDRESS;
        }
        let slot = &self.cpus[index];
        let mut power = slot.power();
        match *power {
            Power::On => psci::ALREADY_ON,
            Power::Starting { .. } => psci::ON_PENDING,
            Power::Off => {
                *power = Power::Starting { entry, context };
                slot.power_changed.notify_all();
                psci::SUCCESS
            }
        }
    }

    /// PSCI `AFFINITY_INFO` at level 0.
    pub(crate) fn affinity_info(&self, target: u64) -> u64 {
        let Some(index) = self.cpu_index(target) else { return psci::INVALID_PARAMETERS };
        match *self.cpus[index].power() {
            Power::On => psci::affinity::ON,
            Power::Starting { .. } => psci::affinity::ON_PENDING,
            Power::Off => psci::affinity::OFF,
        }
    }
}

/// Controls a running VM from another thread.
#[derive(Clone)]
pub struct VmHandle {
    machine: Arc<Machine>,
}

impl VmHandle {
    /// Stop the VM now, as if its power were cut. [`Vm::run`] returns
    /// [`ExitReason::Stopped`].
    pub fn stop(&self) {
        self.machine.request_exit(ExitReason::Stopped);
    }

    /// Press the power button. Linux shuts down cleanly in response, and [`Vm::run`]
    /// returns [`ExitReason::PowerOff`] once it has. A guest that ignores the button keeps
    /// running: follow up with [`VmHandle::stop`] after a timeout.
    pub fn power_button(&self) {
        let gpio = self.machine.gpio.clone();
        gpio.lock().expect("GPIO lock poisoned").set_input(POWER_BUTTON_PIN, true);
        // Release it a moment later, as a finger would.
        let spawned = std::thread::Builder::new().name("power-button".into()).spawn(move || {
            std::thread::sleep(POWER_BUTTON_PRESS);
            gpio.lock().expect("GPIO lock poisoned").set_input(POWER_BUTTON_PIN, false);
        });
        if let Err(e) = spawned {
            log::warn!("couldn't start the power button release thread: {e}");
        }
    }

    /// Type `bytes` on the serial console.
    pub fn console_input(&self, bytes: &[u8]) {
        self.machine.uart.lock().expect("UART lock poisoned").queue_input(bytes);
    }

    /// Press (`pressed`) or release a key on the guest's keyboard. `code` is a Linux key
    /// code (`KEY_*` in `linux/input-event-codes.h`). Does nothing without a display.
    pub fn key(&self, code: u16, pressed: bool) {
        log::trace!("key {code} {}", if pressed { "down" } else { "up" });
        if let Some((kbd, _)) = &self.machine.usb_hid
            && let Some(usage) = crate::devices::usb::hid_usage(code)
        {
            kbd.key(usage, pressed);
        }
        if let Some(kbd) = &self.machine.keyboard {
            kbd.send(&[InputEvent { kind: input::code::EV_KEY, code, value: pressed as u32 }]);
        }
    }

    /// Move the guest's pointer to (`x`, `y`), each from 0 to [`crate::display::POINTER_MAX`]
    /// across the screen.
    pub fn mouse_move(&self, x: u32, y: u32) {
        log::trace!("pointer at ({x}, {y})");
        if let Some((_, tablet)) = &self.machine.usb_hid {
            tablet.move_to(x.min(0x7fff) as u16, y.min(0x7fff) as u16);
        }
        if let Some(tablet) = &self.machine.tablet {
            let max = crate::display::POINTER_MAX;
            tablet.send(&[
                InputEvent { kind: input::code::EV_ABS, code: input::code::ABS_X, value: x.min(max) },
                InputEvent { kind: input::code::EV_ABS, code: input::code::ABS_Y, value: y.min(max) },
            ]);
        }
    }

    /// Press or release a mouse button.
    pub fn mouse_button(&self, button: MouseButton, pressed: bool) {
        if let Some((_, tablet)) = &self.machine.usb_hid {
            let n = match button {
                MouseButton::Left => 0,
                MouseButton::Right => 1,
                MouseButton::Middle => 2,
            };
            tablet.button(n, pressed);
        }
        if let Some(tablet) = &self.machine.tablet {
            let code = match button {
                MouseButton::Left => input::code::BTN_LEFT,
                MouseButton::Right => input::code::BTN_RIGHT,
                MouseButton::Middle => input::code::BTN_MIDDLE,
            };
            tablet.send(&[InputEvent { kind: input::code::EV_KEY, code, value: pressed as u32 }]);
        }
    }

    /// Turn the wheel: `dy` notches up (positive) or down, `dx` right (positive) or left.
    pub fn scroll(&self, dx: i32, dy: i32) {
        if let Some((_, tablet)) = &self.machine.usb_hid
            && dy != 0
        {
            tablet.wheel(dy);
        }
        if let Some(tablet) = &self.machine.tablet {
            let mut events = Vec::new();
            if dy != 0 {
                events.push(InputEvent { kind: input::code::EV_REL, code: input::code::REL_WHEEL, value: dy as u32 });
            }
            if dx != 0 {
                events.push(InputEvent { kind: input::code::EV_REL, code: input::code::REL_HWHEEL, value: dx as u32 });
            }
            if !events.is_empty() {
                tablet.send(&events);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn machine(&self) -> &Arc<Machine> {
        &self.machine
    }
}

/// How often the firmware's framebuffer is copied to the screen.
const RAMFB_INTERVAL: Duration = Duration::from_millis(33);

/// How long a power button press lasts.
const POWER_BUTTON_PRESS: Duration = Duration::from_millis(100);

/// A VM, built and ready to run.
pub struct Vm<H: Hypervisor> {
    hv: H,
    machine: Arc<Machine>,
}

impl<H: Hypervisor> Vm<H> {
    /// Build the VM `spec` describes on hypervisor `hv`.
    pub fn new(hv: H, spec: VmSpec) -> Result<Vm<H>> {
        spec.validate(hv.max_vcpus())?;
        if spec.nested && !hv.el2() {
            return Err(Error::Config("nested virtualization needs a hypervisor with EL2 (Hvf::with_el2)".into()));
        }
        let (has_xhci, usb_hid_count) = (spec.has_xhci(), spec.usb_hid_count());
        let memory = Arc::new(GuestMemory::new(layout::RAM_BASE, spec.memory_mib << 20)?);
        let mut bus = MmioBus::new();
        let mut ramfb_display = None;
        let (boot, cmdline) = match &spec.boot {
            Boot::Kernel(kernel) => {
                (linux::load(&memory, &kernel.image, kernel.initrd.as_deref())?, kernel.cmdline.as_str())
            }
            Boot::Firmware(firmware) => {
                // ArmVirtQemu runs from flash at 0 and finds the device tree at the start of
                // RAM, as on QEMU's virt board.
                let mapper = hv.mapper();
                let size = layout::FLASH_BANK_SIZE;
                let code = Pflash::read_only(layout::FLASH_BASE, size, &firmware.code, mapper.clone())?;
                let vars = Pflash::backed_by(layout::FLASH_BASE + size, size, &firmware.vars, mapper)?;
                for bank in [code, vars] {
                    let (base, size) = bank.range();
                    bus.insert(base, size, Arc::new(Mutex::new(bank)))?;
                }
                // Virtio disks take the first virtio slots, in order; NVMe disks the first PCI
                // slots.
                let paths: Vec<fw_cfg::BootPath> = firmware
                    .boot_order
                    .iter()
                    .map(|d| match *d {
                        BootDevice::Virtio(i) => fw_cfg::BootPath::VirtioMmio(layout::virtio_mmio_base(i)),
                        // NVMe controllers take the first PCI slots, then the XHCI controller,
                        // whose ports hold the HID devices and then the DVD drives.
                        BootDevice::Nvme(i) => fw_cfg::BootPath::Nvme(i),
                        BootDevice::UsbDvd(i) => {
                            fw_cfg::BootPath::UsbStorage { slot: spec.nvme.len(), port: spec.usb_hid_count() + i + 1 }
                        }
                    })
                    .collect();
                // No boot order at all rather than an empty one: given an empty one, EDK2
                // connects only the devices it lists, which is none, and has nothing to boot.
                let mut files = Vec::new();
                if !paths.is_empty() {
                    files.push(fw_cfg::File::read_only("bootorder", fw_cfg::boot_order(&paths)));
                }
                if firmware.acpi {
                    let tables = acpi::build(&acpi::Machine {
                        cpus: spec.cpus,
                        virtio_slots: spec.virtio_count(),
                        nested: spec.nested,
                        serial_console: spec.display.is_none(),
                    });
                    files.push(fw_cfg::File::read_only(acpi::TABLES_FILE, tables.tables));
                    files.push(fw_cfg::File::read_only(acpi::RSDP_FILE, tables.rsdp));
                    files.push(fw_cfg::File::read_only(acpi::LOADER_FILE, tables.loader));
                }
                if let Some(screen) = &spec.display {
                    let fb = Arc::new(Ramfb::default());
                    let config = fb.clone();
                    files.push(fw_cfg::File::writable(
                        "etc/ramfb",
                        ramfb::CONFIG_LEN,
                        Box::new(move |d| config.configure(d)),
                    ));
                    ramfb_display = Some((fb, screen.clone()));
                }
                let fw_cfg = FwCfg::new(files, memory.clone());
                bus.insert(layout::FW_CFG_BASE, fw_cfg::SIZE, Arc::new(Mutex::new(fw_cfg)))?;
                let layout = BootLayout {
                    entry: layout::FLASH_BASE,
                    kernel_end: memory.base(),
                    dtb: memory.base(),
                    initrd: None,
                };
                (layout, "")
            }
        };

        // The GIC: the VMM's own, on the bus, or the hypervisor's, which handles its registers
        // itself (at the same addresses).
        let irqchip = match spec.gic_kind() {
            GicKind::Emulated => {
                let gic = Gic::new(spec.cpus, spi::COUNT);
                let dist = Arc::new(Mutex::new(GicDistributor(gic.clone())));
                bus.insert(layout::GIC_DIST_BASE, layout::GIC_DIST_SIZE, dist)?;
                let redist_size = spec.cpus as u64 * layout::GIC_REDIST_SIZE;
                let redist = Arc::new(Mutex::new(GicRedistributors(gic.clone())));
                bus.insert(layout::GIC_REDIST_BASE, redist_size, redist)?;
                Irqchip::Emulated(gic)
            }
            GicKind::Hypervisor => Irqchip::Kernel(hv.create_gic(layout::GIC_DIST_BASE, layout::GIC_REDIST_BASE)?),
        };
        let sink = irqchip.sink();
        let irq = |spi: u32| IrqLine::new(sink.clone(), spi_intid(spi));
        let uart = Arc::new(Mutex::new(Pl011::new(spec.console.output, irq(spi::UART))));

        bus.insert(layout::UART_BASE, layout::PRIMECELL_SIZE, uart.clone())?;
        bus.insert(layout::RTC_BASE, layout::PRIMECELL_SIZE, Arc::new(Mutex::new(Pl031::new())))?;
        let pci = Arc::new(Mutex::new(PciBus::default()));
        bus.insert(layout::PCIE_ECAM_BASE, layout::PCIE_ECAM_SIZE, Arc::new(Mutex::new(EcamHost(pci.clone()))))?;
        bus.insert(layout::PCIE_MMIO_BASE, layout::PCIE_MMIO_SIZE, Arc::new(Mutex::new(PciMmioWindow(pci.clone()))))?;
        for (i, disk) in spec.nvme.iter().enumerate() {
            let nvme = Nvme::open(&disk.path, disk.read_only, &format!("FERRO{i:04}"), memory.clone())?;
            let mut pci = pci.lock().expect("PCI lock poisoned");
            let irq = irq(pci::intx_spi(pci.next_slot()));
            pci.add(Box::new(nvme), irq);
        }
        // Holds back device work from other threads while the VM isn't running.
        let gate = Arc::new(WorkGate::default());
        let mut usb_hid = None;
        if has_xhci {
            let (kbd, tablet) = (HidInput::default(), HidInput::default());
            let mut devices: Vec<Box<dyn UsbDevice>> = Vec::new();
            if usb_hid_count > 0 {
                devices.push(Box::new(Hid::new(HidKind::Keyboard, kbd.clone())));
                devices.push(Box::new(Hid::new(HidKind::Tablet, tablet.clone())));
                usb_hid = Some((kbd.clone(), tablet.clone()));
            }
            for iso in &spec.usb_storage {
                devices.push(Box::new(UsbCdrom::open(iso)?));
            }
            let xhci = Arc::new(Mutex::new(Xhci::new(devices, memory.clone())));
            // New input: retry the transfers that were waiting for it, through the gate, so
            // nothing changes while the VM is paused or being saved. Weak, so the window's
            // handle doesn't keep the controller alive.
            let weak = Arc::downgrade(&xhci);
            let poll: GateJob = Arc::new(move || {
                if let Some(x) = weak.upgrade() {
                    x.lock().expect("xhci lock poisoned").poll();
                }
            });
            for input in [&kbd, &tablet] {
                let (gate, poll) = (gate.clone(), poll.clone());
                *input.wake.lock().expect("HID wake lock poisoned") = Some(Box::new(move || gate.run_job(&poll)));
            }
            let mut pci = pci.lock().expect("PCI lock poisoned");
            let irq = irq(pci::intx_spi(pci.next_slot()));
            pci.add(Box::new(SharedXhci(xhci)), irq);
        }
        let gpio = Arc::new(Mutex::new(Pl061::new(irq(spi::GPIO))));
        bus.insert(layout::GPIO_BASE, layout::PRIMECELL_SIZE, gpio.clone())?;

        // virtio devices take slots from 0 up: disks in order, then the entropy source, the
        // network card, shared folders, the display's GPU, keyboard and tablet, the sound card and
        // the clipboard's console.
        // Devices with work that arrives from another thread get a waker attached to their transport.
        let mut virtio: Vec<(Box<dyn VirtioDevice>, Option<DeviceWaker>)> = Vec::new();
        for (i, disk) in spec.disks.iter().enumerate() {
            virtio.push((Box::new(Block::open(&disk.path, disk.read_only, &format!("ferro-disk{i}"))?), None));
        }
        if spec.entropy {
            virtio.push((Box::new(Rng), None));
        }
        if let Some(net) = spec.net {
            let rx = Arc::new(NetRx::new());
            let tx = net.backend.start(rx.clone())?;
            let waker = rx.waker.clone();
            virtio.push((Box::new(Net::new(net.mac, rx, tx)), Some(waker)));
        }
        for fs in &spec.filesystems {
            virtio.push((Box::new(Fs::new(fs)), None));
        }
        let (mut keyboard, mut tablet) = (None, None);
        if let Some(screen) = &spec.display {
            let gpu = Gpu::with_display(screen.clone(), ramfb_display.is_some());
            virtio.push((Box::new(gpu), Some(screen.waker().clone())));
            // A fresh boot: the guest hasn't shown anything yet.
            screen.set_splash(true);
        }
        if spec.display.is_some() && !spec.usb_input {
            for (kind, slot) in [(InputKind::Keyboard, &mut keyboard), (InputKind::Tablet, &mut tablet)] {
                let events = Arc::new(InputEvents::default());
                let waker = events.waker.clone();
                virtio.push((Box::new(Input::new(kind, events.clone())), Some(waker)));
                *slot = Some(events);
            }
        }
        if let Some(sound) = &spec.sound {
            let card = Sound::new(sound)?;
            let waker = card.waker();
            virtio.push((Box::new(card), Some(waker)));
        }
        if let Some(clipboard) = &spec.clipboard {
            let console = Console::new(clipboard.clone())?;
            let waker = console.waker();
            virtio.push((Box::new(console), Some(waker)));
        }
        // Last, so VMs saved before there was a balloon keep their devices' slots.
        if let Some(control) = &spec.balloon {
            virtio.push((Box::new(Balloon::new(control.clone())), Some(control.waker.clone())));
        }
        let virtio_slots = virtio.len();
        for (slot, (device, waker)) in virtio.into_iter().enumerate() {
            let irq = irq(spi::VIRTIO_MMIO_BASE + slot as u32);
            let transport = Arc::new(Mutex::new(MmioTransport::new(device, memory.clone(), irq)));
            if let Some(waker) = waker {
                waker.attach(&transport, gate.clone());
            }
            bus.insert(layout::virtio_mmio_base(slot), layout::VIRTIO_MMIO_SIZE, transport)?;
        }

        let mut rng_seed = [0; 32];
        entropy::fill(&mut rng_seed)?;
        let dtb = fdt::build(&fdt::MachineDescription {
            cpus: spec.cpus,
            memory: (memory.base(), memory.size()),
            cmdline,
            initrd: boot.initrd,
            flash: matches!(spec.boot, Boot::Firmware(_)),
            rng_seed,
            virtio_slots,
            nested: spec.nested,
            serial_console: spec.display.is_none(),
        })?;
        memory.write(boot.dtb, &dtb)?;

        let cpus = (0..spec.cpus)
            .map(|i| {
                CpuSlot::new(if i == 0 { Power::Starting { entry: boot.entry, context: boot.dtb } } else { Power::Off })
            })
            .collect();
        hv.map_ram(&memory)?;
        let machine = Machine {
            memory,
            bus,
            irqchip,
            nested: spec.nested,
            created: Mutex::new((0, false)),
            created_changed: Condvar::new(),
            kernel_gic_state: Mutex::new(None),
            uart,
            gpio,
            keyboard,
            tablet,
            usb_hid,
            ramfb: ramfb_display,
            cpus,
            boot,
            stopping: AtomicBool::new(false),
            outcome: Mutex::new(None),
            pausing: AtomicBool::new(false),
            gate,
            pause: Mutex::new(state::PauseState::default()),
            pause_changed: Condvar::new(),
            parked: (0..spec.cpus).map(|_| Mutex::new(None)).collect(),
            paused_counter: Mutex::new(0),
        };
        Ok(Vm { hv, machine: Arc::new(machine) })
    }

    /// A handle for controlling the VM while it runs.
    pub fn handle(&self) -> VmHandle {
        VmHandle { machine: self.machine.clone() }
    }

    /// Run the VM until it powers off, resets or is stopped.
    pub fn run(self) -> Result<ExitReason> {
        let (hv, machine) = (&self.hv, &self.machine);
        let boot = &machine.boot;
        log::info!(
            "booting {} vCPU(s), {} MiB: entry at {:#x}, device tree at {:#x}",
            machine.cpus.len(),
            machine.memory.size() >> 20,
            boot.entry,
            boot.dtb
        );
        // From here on, devices may take work from other threads too (after a restore, RAM
        // is back by now).
        machine.gate.open();
        std::thread::scope(|scope| {
            if let Some((fb, screen)) = &machine.ramfb {
                let spawned = std::thread::Builder::new().name("ramfb".into()).spawn_scoped(scope, move || {
                    while !machine.stopping() {
                        fb.refresh(&machine.memory, screen);
                        // While the desktop is visible, only check for a VT switch.
                        let interval = if screen.gpu_active() { Duration::from_millis(200) } else { RAMFB_INTERVAL };
                        std::thread::sleep(interval);
                    }
                });
                if let Err(e) = spawned {
                    log::warn!("couldn't start the firmware display thread: {e}");
                }
            }
            for index in 0..machine.cpus.len() {
                let spawned = std::thread::Builder::new()
                    .name(format!("vcpu{index}"))
                    .spawn_scoped(scope, move || vcpu::run_thread(hv, machine, index));
                if let Err(e) = spawned {
                    machine.fail(crate::Error::Os { context: "starting a vCPU thread", source: e });
                }
            }
        });
        match self.machine.outcome.lock().expect("outcome lock poisoned").take() {
            Some(Outcome::Exit(reason)) => Ok(reason),
            Some(Outcome::Error(e)) => Err(e),
            None => Ok(ExitReason::Stopped),
        }
    }
}

impl<H: Hypervisor> Drop for Vm<H> {
    fn drop(&mut self) {
        if let Err(e) = self.hv.unmap_ram(&self.machine.memory) {
            log::warn!("unmapping guest RAM: {e}");
        }
    }
}

/// Build and run a VM on this Mac's Hypervisor.framework, until it powers off or resets.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn run(spec: VmSpec) -> Result<ExitReason> {
    use crate::hypervisor::hvf::Hvf;
    let hv = if spec.nested { Hvf::with_el2()? } else { Hvf::new()? };
    Vm::new(hv, spec)?.run()
}

pub(crate) mod state;

#[cfg(test)]
mod tests;
