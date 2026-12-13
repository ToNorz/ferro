//! An XHCI (USB 3 era) host controller with USB 2.0 ports, on PCIe: how the guest reaches
//! the USB devices in `usb`.
//!
//! The driver gives the controller a command ring, an event ring (through a segment table)
//! and a device context base address array in guest memory, and rings doorbells. Commands
//! (enable a slot, address a device, configure its endpoints, …) and transfers (control
//! transfers on endpoint 0, and transfer descriptors on the others) are run synchronously
//! when a doorbell is rung; results go to the event ring, and INTx is raised while
//! interrupter 0 has an interrupt pending. An IN transfer the device has no data for (an
//! idle keyboard) stays on its ring until the device has something, when the host side
//! asks the controller to look again ([`Xhci::poll`]).

use std::sync::Arc;

use super::irq::IrqLine;
use super::pci::{BarSpec, PciFunction};
use super::usb::{Setup, Transfer, UsbDevice};
use super::{read_le, write_le};
use crate::memory::GuestMemory;
use crate::snapshot::{self, StateReader, StateWriter};

/// Ports (one device each) and device slots.
const PORTS: usize = 8;
const SLOTS: usize = 8;
/// BAR size, and where each register group starts in it.
const BAR_SIZE: u64 = 0x1_0000;
const CAP_LENGTH: u64 = 0x40;
const OP: u64 = CAP_LENGTH;
const RUNTIME: u64 = 0x1000;
const DOORBELLS: u64 = 0x2000;
/// The extended capability list (a USB 2.0 Supported Protocol capability), at this offset.
const EXT_CAPS: u64 = 0x8000;

/// TRB types.
mod trb {
    pub const NORMAL: u32 = 1;
    pub const SETUP: u32 = 2;
    pub const DATA: u32 = 3;
    pub const STATUS: u32 = 4;
    pub const LINK: u32 = 6;
    pub const EVENT_DATA: u32 = 7;
    pub const NOOP: u32 = 8;
    pub const ENABLE_SLOT: u32 = 9;
    pub const DISABLE_SLOT: u32 = 10;
    pub const ADDRESS_DEVICE: u32 = 11;
    pub const CONFIGURE_ENDPOINT: u32 = 12;
    pub const EVALUATE_CONTEXT: u32 = 13;
    pub const RESET_ENDPOINT: u32 = 14;
    pub const STOP_ENDPOINT: u32 = 15;
    pub const SET_TR_DEQUEUE: u32 = 16;
    pub const RESET_DEVICE: u32 = 17;
    pub const NOOP_COMMAND: u32 = 23;
    pub const TRANSFER_EVENT: u32 = 32;
    pub const COMMAND_COMPLETION: u32 = 33;
    pub const PORT_STATUS_CHANGE: u32 = 34;

    /// Control bits.
    pub const CYCLE: u32 = 1 << 0;
    pub const TOGGLE_CYCLE: u32 = 1 << 1;
    pub const ISP: u32 = 1 << 2;
    pub const CHAIN: u32 = 1 << 4;
    pub const IOC: u32 = 1 << 5;
    pub const IDT: u32 = 1 << 6;
}

/// Completion codes.
mod cc {
    pub const SUCCESS: u32 = 1;
    pub const TRB_ERROR: u32 = 5;
    pub const STALL: u32 = 6;
    pub const NO_SLOTS: u32 = 9;
    pub const SLOT_NOT_ENABLED: u32 = 11;
    pub const SHORT_PACKET: u32 = 13;
    pub const CONTEXT_STATE: u32 = 19;
}

/// PORTSC bits.
mod portsc {
    pub const CCS: u32 = 1 << 0;
    pub const PED: u32 = 1 << 1;
    pub const PR: u32 = 1 << 4;
    pub const PP: u32 = 1 << 9;
    pub const CSC: u32 = 1 << 17;
    pub const PEC: u32 = 1 << 18;
    pub const WRC: u32 = 1 << 19;
    pub const PRC: u32 = 1 << 21;
    /// The write-1-to-clear change bits.
    pub const CHANGES: u32 = CSC | PEC | WRC | 1 << 20 | PRC | 1 << 22 | 1 << 23;
}

/// A ring the controller consumes (command or transfer).
#[derive(Clone, Copy, Debug, Default)]
struct Ring {
    dequeue: u64,
    cycle: bool,
}

#[derive(Clone, Copy, Debug)]
struct Trb {
    addr: u64,
    param: u64,
    status: u32,
    control: u32,
}

impl Trb {
    fn kind(&self) -> u32 {
        (self.control >> 10) & 0x3f
    }
}

impl Ring {
    /// The TRB at the dequeue pointer if the guest has made it ready, following links.
    fn peek(&mut self, mem: &GuestMemory) -> Option<Trb> {
        for _ in 0..16 {
            let mut b = [0u8; 16];
            mem.read(self.dequeue, &mut b).ok()?;
            let t = Trb {
                addr: self.dequeue,
                param: u64::from_le_bytes(b[0..8].try_into().unwrap()),
                status: u32::from_le_bytes(b[8..12].try_into().unwrap()),
                control: u32::from_le_bytes(b[12..16].try_into().unwrap()),
            };
            if (t.control & trb::CYCLE != 0) != self.cycle {
                return None;
            }
            if t.kind() == trb::LINK {
                self.dequeue = t.param & !0xf;
                if t.control & trb::TOGGLE_CYCLE != 0 {
                    self.cycle = !self.cycle;
                }
                continue;
            }
            return Some(t);
        }
        None
    }

    fn advance(&mut self) {
        self.dequeue += 16;
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Endpoint {
    ring: Ring,
    /// Configured (endpoint 0 once the device is addressed).
    enabled: bool,
    /// Halted by a stall, until a Reset Endpoint command.
    halted: bool,
    /// Stopped by a Stop Endpoint command, until its doorbell rings again.
    stopped: bool,
}

impl Endpoint {
    fn new(ring_pointer: u64) -> Endpoint {
        Endpoint {
            ring: Ring { dequeue: ring_pointer & !0xf, cycle: ring_pointer & 1 != 0 },
            enabled: true,
            halted: false,
            stopped: false,
        }
    }

    fn active(&self) -> bool {
        self.enabled && !self.halted && !self.stopped
    }
}

struct Slot {
    port: usize,
    /// Its device context, in guest memory.
    context: u64,
    /// By device context index (1 is endpoint 0; 2n and 2n+1 are endpoint n OUT and IN).
    endpoints: [Endpoint; 32],
    /// A control transfer in progress on endpoint 0.
    setup: Option<Setup>,
    /// Its IN data, or the OUT data gathered so far.
    control_data: Vec<u8>,
    control_stalled: bool,
}

struct Port {
    device: Option<Box<dyn UsbDevice>>,
    portsc: u32,
}

/// The controller.
pub struct Xhci {
    mem: Arc<GuestMemory>,
    irq: Option<IrqLine>,
    ports: Vec<Port>,
    slots: Vec<Option<Slot>>,
    usbcmd: u32,
    usbsts: u32,
    dnctrl: u32,
    config: u32,
    dcbaap: u64,
    command_ring: Ring,
    crcr_running: bool,
    // Interrupter 0.
    iman: u32,
    imod: u32,
    erstsz: u32,
    erstba: u64,
    erdp: u64,
    /// Where the next event goes: segment, index within it, and the producer cycle.
    event_segment: u32,
    event_index: u32,
    event_cycle: bool,
}

mod usbcmd {
    pub const RUN: u32 = 1 << 0;
    pub const RESET: u32 = 1 << 1;
    pub const INTE: u32 = 1 << 2;
}

mod usbsts {
    pub const HALTED: u32 = 1 << 0;
    pub const EINT: u32 = 1 << 3;
    pub const PCD: u32 = 1 << 4;
}

impl Xhci {
    /// A controller with `devices` plugged into its first ports, doing DMA to `mem`.
    pub fn new(devices: Vec<Box<dyn UsbDevice>>, mem: Arc<GuestMemory>) -> Xhci {
        assert!(devices.len() <= PORTS, "more USB devices than ports");
        let mut devices = devices.into_iter();
        let ports = (0..PORTS).map(|_| Port { device: devices.next(), portsc: portsc::PP }).collect();
        let mut x = Xhci {
            mem,
            irq: None,
            ports,
            slots: (0..SLOTS).map(|_| None).collect(),
            usbcmd: 0,
            usbsts: usbsts::HALTED,
            dnctrl: 0,
            config: 0,
            dcbaap: 0,
            command_ring: Ring::default(),
            crcr_running: false,
            iman: 0,
            imod: 0,
            erstsz: 0,
            erstba: 0,
            erdp: 0,
            event_segment: 0,
            event_index: 0,
            event_cycle: true,
        };
        x.connect_ports();
        x
    }

    /// Show the plugged-in devices as connected (with a connect change to report).
    fn connect_ports(&mut self) {
        for p in &mut self.ports {
            p.portsc = portsc::PP;
            if let Some(dev) = &p.device {
                p.portsc |= portsc::CCS | portsc::CSC | (dev.speed() as u32) << 10;
            }
        }
    }

    fn reset(&mut self) {
        self.usbcmd = 0;
        self.usbsts = usbsts::HALTED;
        self.dnctrl = 0;
        self.config = 0;
        self.dcbaap = 0;
        self.command_ring = Ring::default();
        self.crcr_running = false;
        self.iman = 0;
        self.imod = 0;
        self.erstsz = 0;
        self.erstba = 0;
        self.erdp = 0;
        self.event_segment = 0;
        self.event_index = 0;
        self.event_cycle = true;
        self.slots.iter_mut().for_each(|s| *s = None);
        for p in &mut self.ports {
            if let Some(dev) = &mut p.device {
                dev.reset();
            }
        }
        self.connect_ports();
        self.update_irq();
    }

    fn save(&self, w: &mut StateWriter) {
        for v in [self.usbcmd, self.usbsts, self.dnctrl, self.config, self.iman, self.imod, self.erstsz] {
            w.u32(v);
        }
        for v in [self.dcbaap, self.erstba, self.erdp] {
            w.u64(v);
        }
        save_ring(w, &self.command_ring);
        w.bool(self.crcr_running);
        w.u32(self.event_segment);
        w.u32(self.event_index);
        w.bool(self.event_cycle);
        w.u64(self.ports.len() as u64);
        for p in &self.ports {
            w.u32(p.portsc);
            let mut d = StateWriter::new();
            if let Some(dev) = &p.device {
                dev.save(&mut d);
            }
            w.bytes(&d.into_bytes());
        }
        w.u64(self.slots.len() as u64);
        for slot in &self.slots {
            w.bool(slot.is_some());
            let Some(s) = slot else { continue };
            w.u64(s.port as u64);
            w.u64(s.context);
            for ep in &s.endpoints {
                save_ring(w, &ep.ring);
                for b in [ep.enabled, ep.halted, ep.stopped] {
                    w.bool(b);
                }
            }
            w.bool(s.setup.is_some());
            let setup = s.setup.unwrap_or_default();
            w.u8(setup.request_type);
            w.u8(setup.request);
            w.u16(setup.value);
            w.u16(setup.index);
            w.u16(setup.length);
            w.bytes(&s.control_data);
            w.bool(s.control_stalled);
        }
    }

    fn restore(&mut self, r: &mut StateReader) -> crate::Result<()> {
        let mut regs = [0u32; 7];
        for v in &mut regs {
            *v = r.u32()?;
        }
        [self.usbcmd, self.usbsts, self.dnctrl, self.config, self.iman, self.imod, self.erstsz] = regs;
        (self.dcbaap, self.erstba, self.erdp) = (r.u64()?, r.u64()?, r.u64()?);
        self.command_ring = restore_ring(r)?;
        self.crcr_running = r.bool()?;
        (self.event_segment, self.event_index, self.event_cycle) = (r.u32()?, r.u32()?, r.bool()?);
        if r.u64()? as usize != self.ports.len() {
            return Err(snapshot::bad("the saved USB controller has a different number of ports"));
        }
        for p in &mut self.ports {
            p.portsc = r.u32()?;
            let mut d = StateReader::new(r.bytes()?);
            if let Some(dev) = &mut p.device {
                dev.restore(&mut d)?;
            }
            d.finish("USB device")?;
        }
        if r.u64()? as usize != self.slots.len() {
            return Err(snapshot::bad("the saved USB controller has a different number of slots"));
        }
        for slot in &mut self.slots {
            *slot = None;
            if !r.bool()? {
                continue;
            }
            let port = r.u64()? as usize;
            if port >= self.ports.len() {
                return Err(snapshot::bad("a saved USB slot is on a port that doesn't exist"));
            }
            let context = r.u64()?;
            let mut endpoints = [Endpoint::default(); 32];
            for ep in &mut endpoints {
                ep.ring = restore_ring(r)?;
                (ep.enabled, ep.halted, ep.stopped) = (r.bool()?, r.bool()?, r.bool()?);
            }
            let has_setup = r.bool()?;
            let setup =
                Setup { request_type: r.u8()?, request: r.u8()?, value: r.u16()?, index: r.u16()?, length: r.u16()? };
            let control_data = r.bytes()?.to_vec();
            let control_stalled = r.bool()?;
            *slot = Some(Slot {
                port,
                context,
                endpoints,
                setup: has_setup.then_some(setup),
                control_data,
                control_stalled,
            });
        }
        self.update_irq();
        Ok(())
    }

    fn update_irq(&self) {
        let pending = self.iman & 0b11 == 0b11 && self.usbcmd & usbcmd::INTE != 0;
        if let Some(irq) = &self.irq {
            irq.set(pending);
        }
    }

    /// Put an event on the event ring and interrupt.
    fn event(&mut self, param: u64, status: u32, control: u32) {
        if self.erstsz == 0 {
            return;
        }
        let mut seg = [0u8; 16];
        if self.mem.read(self.erstba + self.event_segment as u64 * 16, &mut seg).is_err() {
            return;
        }
        let base = u64::from_le_bytes(seg[0..8].try_into().unwrap()) & !0x3f;
        let size = u32::from_le_bytes(seg[8..12].try_into().unwrap()) & 0xffff;
        if size == 0 {
            return;
        }
        let addr = base + self.event_index as u64 * 16;
        let mut e = [0u8; 16];
        e[0..8].copy_from_slice(&param.to_le_bytes());
        e[8..12].copy_from_slice(&status.to_le_bytes());
        e[12..16].copy_from_slice(&(control | self.event_cycle as u32).to_le_bytes());
        // The cycle bit last, so the driver never sees half an event.
        let _ = self.mem.write(addr, &e[..12]);
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
        let _ = self.mem.write(addr + 12, &e[12..16]);
        self.event_index += 1;
        if self.event_index == size {
            self.event_index = 0;
            self.event_segment += 1;
            if self.event_segment == self.erstsz {
                self.event_segment = 0;
                self.event_cycle = !self.event_cycle;
            }
        }
        self.iman |= 1; // IP
        self.usbsts |= usbsts::EINT;
        self.update_irq();
    }

    fn command_completion(&mut self, trb: &Trb, code: u32, slot: u8) {
        self.event(trb.addr, code << 24, trb::COMMAND_COMPLETION << 10 | (slot as u32) << 24);
    }

    fn port_change(&mut self, port: usize) {
        self.usbsts |= usbsts::PCD;
        self.event(((port as u64) + 1) << 24, cc::SUCCESS << 24, trb::PORT_STATUS_CHANGE << 10);
    }

    fn start(&mut self) {
        self.usbsts &= !usbsts::HALTED;
        // Tell the driver about every port with a change pending.
        for p in 0..PORTS {
            if self.ports[p].portsc & portsc::CHANGES != 0 {
                self.port_change(p);
            }
        }
    }

    fn write_portsc(&mut self, port: usize, value: u32) {
        let p = &mut self.ports[port];
        // Change bits clear when written as one.
        p.portsc &= !(value & portsc::CHANGES);
        if value & portsc::PR != 0 && p.device.is_some() {
            // Port reset: done at once, and the port is enabled.
            if let Some(dev) = &mut p.device {
                dev.reset();
            }
            p.portsc |= portsc::PED | portsc::PRC;
            p.portsc &= !portsc::PR;
            self.port_change(port);
        }
        if value & portsc::PED != 0 && value & portsc::PR == 0 {
            // Writing PED disables the port.
            self.ports[port].portsc &= !portsc::PED;
        }
    }

    // --- commands ---------------------------------------------------------------------------

    fn run_commands(&mut self) {
        let mut ring = self.command_ring;
        while let Some(t) = ring.peek(&self.mem) {
            ring.advance();
            self.command_ring = ring;
            self.command(&t);
            ring = self.command_ring;
        }
        self.command_ring = ring;
    }

    /// The slot named in a command TRB, if it's enabled.
    fn slot_of(&self, t: &Trb) -> Option<u8> {
        let id = (t.control >> 24) as u8;
        (id >= 1 && (id as usize) <= SLOTS && self.slots[id as usize - 1].is_some()).then_some(id)
    }

    fn command(&mut self, t: &Trb) {
        log::trace!("xhci: command {} param {:#x} control {:#x}", t.kind(), t.param, t.control);
        match t.kind() {
            trb::ENABLE_SLOT => match self.slots.iter().position(Option::is_none) {
                Some(i) => {
                    self.slots[i] = Some(Slot {
                        port: 0,
                        context: 0,
                        endpoints: [Endpoint::default(); 32],
                        setup: None,
                        control_data: Vec::new(),
                        control_stalled: false,
                    });
                    self.command_completion(t, cc::SUCCESS, i as u8 + 1);
                }
                None => self.command_completion(t, cc::NO_SLOTS, 0),
            },
            trb::DISABLE_SLOT => match self.slot_of(t) {
                Some(id) => {
                    self.slots[id as usize - 1] = None;
                    self.command_completion(t, cc::SUCCESS, id);
                }
                None => self.command_completion(t, cc::SLOT_NOT_ENABLED, 0),
            },
            trb::ADDRESS_DEVICE => self.address_device(t),
            trb::CONFIGURE_ENDPOINT => self.configure_endpoint(t),
            trb::EVALUATE_CONTEXT => self.evaluate_context(t),
            trb::RESET_ENDPOINT | trb::STOP_ENDPOINT => match self.slot_of(t) {
                Some(id) => {
                    let dci = ((t.control >> 16) & 0x1f) as usize;
                    let stop = t.kind() == trb::STOP_ENDPOINT;
                    // Stopped (3), whether it was halted or running.
                    self.set_ep_state(id, dci, 3);
                    let mut dequeue = None;
                    if let Some(slot) = &mut self.slots[id as usize - 1]
                        && dci < 32
                    {
                        let ep = &mut slot.endpoints[dci];
                        if stop {
                            ep.stopped = true;
                            // Stopped where the next TRB to run is, which drivers read back
                            // to cancel transfers.
                            dequeue = Some(ep.ring.dequeue | ep.ring.cycle as u64);
                        } else {
                            ep.halted = false
                        }
                        if dci == 1 {
                            slot.setup = None;
                        }
                    }
                    if let Some(dequeue) = dequeue {
                        self.write_ep_dequeue(id, dci, dequeue);
                    }
                    self.command_completion(t, cc::SUCCESS, id);
                }
                None => self.command_completion(t, cc::SLOT_NOT_ENABLED, 0),
            },
            trb::SET_TR_DEQUEUE => match self.slot_of(t) {
                Some(id) => {
                    let dci = ((t.control >> 16) & 0x1f) as usize;
                    if let Some(slot) = &mut self.slots[id as usize - 1] {
                        slot.endpoints[dci].ring = Ring { dequeue: t.param & !0xf, cycle: t.param & 1 != 0 };
                        if dci == 1 {
                            slot.setup = None;
                        }
                    }
                    self.write_ep_dequeue(id, dci, t.param);
                    self.command_completion(t, cc::SUCCESS, id);
                }
                None => self.command_completion(t, cc::SLOT_NOT_ENABLED, 0),
            },
            trb::RESET_DEVICE => match self.slot_of(t) {
                Some(id) => {
                    if let Some(slot) = &mut self.slots[id as usize - 1] {
                        for ep in &mut slot.endpoints[2..] {
                            *ep = Endpoint::default();
                        }
                        let port = slot.port;
                        if let Some(dev) = &mut self.ports[port].device {
                            dev.reset();
                        }
                    }
                    self.set_slot_state(id, 1, 0); // default
                    self.command_completion(t, cc::SUCCESS, id);
                }
                None => self.command_completion(t, cc::SLOT_NOT_ENABLED, 0),
            },
            trb::NOOP_COMMAND => self.command_completion(t, cc::SUCCESS, 0),
            other => {
                log::debug!("xhci: unsupported command {other}");
                self.command_completion(t, cc::TRB_ERROR, 0);
            }
        }
    }

    fn read_u32(&self, addr: u64) -> u32 {
        let mut b = [0u8; 4];
        let _ = self.mem.read(addr, &mut b);
        u32::from_le_bytes(b)
    }

    fn write_u32(&self, addr: u64, v: u32) {
        let _ = self.mem.write(addr, &v.to_le_bytes());
    }

    /// The device context of slot `id`, from the DCBAA.
    fn device_context(&self, id: u8) -> u64 {
        let mut b = [0u8; 8];
        let _ = self.mem.read(self.dcbaap + id as u64 * 8, &mut b);
        u64::from_le_bytes(b) & !0x3f
    }

    /// Set the slot state (and USB address) in slot `id`'s output context.
    fn set_slot_state(&self, id: u8, state: u32, address: u32) {
        let Some(slot) = &self.slots[id as usize - 1] else { return };
        let dw3 = slot.context + 12;
        self.write_u32(dw3, state << 27 | (address & 0xff));
    }

    /// Set endpoint `dci`'s state in slot `id`'s output context.
    fn set_ep_state(&self, id: u8, dci: usize, state: u32) {
        let Some(slot) = &self.slots[id as usize - 1] else { return };
        let ctx = slot.context + dci as u64 * 32;
        let dw0 = self.read_u32(ctx);
        self.write_u32(ctx, (dw0 & !7) | state);
    }

    fn write_ep_dequeue(&self, id: u8, dci: usize, dequeue: u64) {
        let Some(slot) = &self.slots[id as usize - 1] else { return };
        let ctx = slot.context + dci as u64 * 32;
        let _ = self.mem.write(ctx + 8, &dequeue.to_le_bytes());
    }

    fn address_device(&mut self, t: &Trb) {
        let Some(id) = self.slot_of(t) else { return self.command_completion(t, cc::SLOT_NOT_ENABLED, 0) };
        let input = t.param & !0xf;
        let output = self.device_context(id);
        // Input context: the control context, then the slot context, then endpoint 0's.
        let mut slot_ctx = [0u8; 32];
        let mut ep0 = [0u8; 32];
        let _ = self.mem.read(input + 32, &mut slot_ctx);
        let _ = self.mem.read(input + 64, &mut ep0);
        let port = (slot_ctx[6] as usize).saturating_sub(1); // root hub port number, dw1 bits 16-23
        if port >= PORTS || self.ports[port].device.is_none() {
            return self.command_completion(t, cc::CONTEXT_STATE, id);
        }
        let _ = self.mem.write(output, &slot_ctx);
        let _ = self.mem.write(output + 32, &ep0);
        let dequeue = u64::from_le_bytes(ep0[8..16].try_into().unwrap());
        if let Some(slot) = &mut self.slots[id as usize - 1] {
            slot.port = port;
            slot.context = output;
            slot.endpoints[1] = Endpoint::new(dequeue);
            slot.setup = None;
        }
        let bsr = t.control & (1 << 9) != 0;
        self.set_slot_state(id, if bsr { 1 } else { 2 }, if bsr { 0 } else { id as u32 });
        self.set_ep_state(id, 1, 1); // running
        self.command_completion(t, cc::SUCCESS, id);
    }

    fn configure_endpoint(&mut self, t: &Trb) {
        let Some(id) = self.slot_of(t) else { return self.command_completion(t, cc::SLOT_NOT_ENABLED, 0) };
        let output = self.slots[id as usize - 1].as_ref().map_or(0, |s| s.context);
        if t.control & (1 << 9) != 0 {
            // Deconfigure: every endpoint but 0 off.
            if let Some(slot) = &mut self.slots[id as usize - 1] {
                for ep in &mut slot.endpoints[2..] {
                    *ep = Endpoint::default();
                }
            }
            for dci in 2..32 {
                self.set_ep_state(id, dci, 0);
            }
            self.set_slot_state(id, 2, id as u32);
            return self.command_completion(t, cc::SUCCESS, id);
        }
        let input = t.param & !0xf;
        let drop = self.read_u32(input);
        let add = self.read_u32(input + 4);
        for dci in 2..32usize {
            if drop & (1 << dci) != 0 {
                if let Some(slot) = &mut self.slots[id as usize - 1] {
                    slot.endpoints[dci] = Endpoint::default();
                }
                self.set_ep_state(id, dci, 0);
            }
            if add & (1 << dci) != 0 {
                let mut ep = [0u8; 32];
                let _ = self.mem.read(input + 32 + dci as u64 * 32, &mut ep);
                let _ = self.mem.write(output + dci as u64 * 32, &ep);
                let dequeue = u64::from_le_bytes(ep[8..16].try_into().unwrap());
                if let Some(slot) = &mut self.slots[id as usize - 1] {
                    slot.endpoints[dci] = Endpoint::new(dequeue);
                }
                self.set_ep_state(id, dci, 1);
            }
        }
        // The slot context's context entries field, from the input.
        if add & 1 != 0 {
            let mut slot_ctx = [0u8; 16];
            let _ = self.mem.read(input + 32, &mut slot_ctx);
            let _ = self.mem.write(output, &slot_ctx[..4]);
        }
        self.set_slot_state(id, 3, id as u32); // configured
        self.command_completion(t, cc::SUCCESS, id);
    }

    fn evaluate_context(&mut self, t: &Trb) {
        let Some(id) = self.slot_of(t) else { return self.command_completion(t, cc::SLOT_NOT_ENABLED, 0) };
        let output = self.slots[id as usize - 1].as_ref().map_or(0, |s| s.context);
        let input = t.param & !0xf;
        let add = self.read_u32(input + 4);
        if add & 2 != 0 {
            // Endpoint 0's maximum packet size (dw1 bits 16-31).
            let mps = self.read_u32(input + 64 + 4) & 0xffff_0000;
            let dw1 = self.read_u32(output + 32 + 4);
            self.write_u32(output + 32 + 4, (dw1 & 0xffff) | mps);
        }
        self.command_completion(t, cc::SUCCESS, id);
    }

    // --- transfers --------------------------------------------------------------------------

    fn transfer_event(&mut self, trb_addr: u64, code: u32, residual: u32, id: u8, dci: usize) {
        self.event(
            trb_addr,
            code << 24 | (residual & 0xff_ffff),
            trb::TRANSFER_EVENT << 10 | (dci as u32) << 16 | (id as u32) << 24,
        );
    }

    /// Run what's on endpoint `dci` of slot `id`.
    fn run_endpoint(&mut self, id: u8, dci: usize) {
        if dci == 1 {
            self.run_control(id);
        } else if (2..32).contains(&dci) {
            self.run_transfers(id, dci);
        }
    }

    fn run_control(&mut self, id: u8) {
        log::trace!("xhci: endpoint 0 of slot {id}");
        loop {
            let Some(slot) = self.slots[id as usize - 1].as_mut() else { return };
            if !slot.endpoints[1].active() {
                log::trace!("xhci: endpoint 0 of slot {id} isn't running: {:?}", slot.endpoints[1]);
                return;
            }
            let mut ring = slot.endpoints[1].ring;
            let Some(t) = ring.peek(&self.mem) else {
                log::trace!("xhci: endpoint 0 of slot {id}: nothing at {:#x} (cycle {})", ring.dequeue, ring.cycle);
                slot.endpoints[1].ring = ring;
                return;
            };
            log::trace!("xhci: endpoint 0 of slot {id}: TRB {} at {:#x}", t.kind(), t.addr);
            ring.advance();
            slot.endpoints[1].ring = ring;
            let port = slot.port;
            match t.kind() {
                trb::SETUP => {
                    let setup = Setup::parse(t.param);
                    slot.setup = Some(setup);
                    slot.control_data.clear();
                    slot.control_stalled = false;
                    if setup.is_in() || setup.length == 0 {
                        let result = match &mut self.ports[port].device {
                            Some(dev) => dev.control(&setup, &[]),
                            None => Transfer::Stall,
                        };
                        log::trace!("xhci: slot {id} request {setup:x?}: {result:x?}");
                        let slot = self.slots[id as usize - 1].as_mut().expect("slot checked");
                        match result {
                            Transfer::Data(d) => slot.control_data = d,
                            _ => slot.control_stalled = true,
                        }
                    }
                    if t.control & trb::IOC != 0 {
                        self.transfer_event(t.addr, cc::SUCCESS, 0, id, 1);
                    }
                }
                trb::DATA | trb::NORMAL => {
                    let len = (t.status & 0x1_ffff) as usize;
                    let (stalled, setup) = (slot.control_stalled, slot.setup.unwrap_or_default());
                    if stalled {
                        self.stall(id, 1, &t);
                        return;
                    }
                    let residual = if setup.is_in() {
                        let slot = self.slots[id as usize - 1].as_mut().expect("slot checked");
                        let n = len.min(slot.control_data.len());
                        let chunk: Vec<u8> = slot.control_data.drain(..n).collect();
                        let _ = self.mem.write(t.param, &chunk);
                        len - n
                    } else {
                        let mut buf = vec![0u8; len];
                        let _ = self.mem.read(t.param, &mut buf);
                        let slot = self.slots[id as usize - 1].as_mut().expect("slot checked");
                        slot.control_data.extend(buf);
                        0
                    };
                    let short = residual > 0;
                    if t.control & trb::IOC != 0 || (short && t.control & trb::ISP != 0) {
                        let code = if short { cc::SHORT_PACKET } else { cc::SUCCESS };
                        self.transfer_event(t.addr, code, residual as u32, id, 1);
                    }
                }
                trb::STATUS => {
                    let slot = self.slots[id as usize - 1].as_mut().expect("slot checked");
                    let setup = slot.setup.take().unwrap_or_default();
                    if !setup.is_in() && setup.length > 0 && !slot.control_stalled {
                        let data = std::mem::take(&mut slot.control_data);
                        let result = match &mut self.ports[port].device {
                            Some(dev) => dev.control(&setup, &data),
                            None => Transfer::Stall,
                        };
                        if !matches!(result, Transfer::Data(_)) {
                            self.slots[id as usize - 1].as_mut().expect("slot checked").control_stalled = true;
                        }
                    }
                    if self.slots[id as usize - 1].as_ref().is_some_and(|s| s.control_stalled) {
                        self.stall(id, 1, &t);
                        return;
                    }
                    if t.control & trb::IOC != 0 {
                        self.transfer_event(t.addr, cc::SUCCESS, 0, id, 1);
                    }
                }
                trb::EVENT_DATA => {
                    if t.control & trb::IOC != 0 {
                        self.event(
                            t.param,
                            cc::SUCCESS << 24,
                            trb::TRANSFER_EVENT << 10 | 1 << 16 | (id as u32) << 24 | 1 << 2,
                        );
                    }
                }
                trb::NOOP => {
                    if t.control & trb::IOC != 0 {
                        self.transfer_event(t.addr, cc::SUCCESS, 0, id, 1);
                    }
                }
                other => log::debug!("xhci: unexpected TRB {other} on endpoint 0"),
            }
        }
    }

    /// Halt an endpoint after a stall at TRB `t`, and say so. The endpoint context's dequeue
    /// pointer is left at that TRB, with its cycle bit, as the specification says: drivers
    /// (Linux) work out where to restart from it.
    fn stall(&mut self, id: u8, dci: usize, t: &Trb) {
        if let Some(slot) = &mut self.slots[id as usize - 1] {
            slot.endpoints[dci].halted = true;
            slot.setup = None;
        }
        self.set_ep_state(id, dci, 2); // halted
        self.write_ep_dequeue(id, dci, t.addr | (t.control & trb::CYCLE) as u64);
        self.transfer_event(t.addr, cc::STALL, 0, id, dci);
    }

    /// Run transfer descriptors on a bulk or interrupt endpoint, until one has to wait.
    fn run_transfers(&mut self, id: u8, dci: usize) {
        loop {
            let Some(slot) = self.slots[id as usize - 1].as_ref() else { return };
            if !slot.endpoints[dci].active() {
                return;
            }
            let port = slot.port;
            // Gather one transfer descriptor: TRBs up to one without the chain bit.
            let mut ring = slot.endpoints[dci].ring;
            let mut trbs = Vec::new();
            loop {
                let Some(t) = ring.peek(&self.mem) else { return }; // not all there yet
                ring.advance();
                let chained = t.control & trb::CHAIN != 0;
                trbs.push(t);
                if !chained {
                    break;
                }
            }
            let data_trbs: Vec<&Trb> = trbs.iter().filter(|t| t.kind() == trb::NORMAL).collect();
            let total: usize = data_trbs.iter().map(|t| (t.status & 0x1_ffff) as usize).sum();
            let ep = (dci / 2) as u8;
            let is_in = dci % 2 == 1;
            let result = match &mut self.ports[port].device {
                Some(dev) if is_in => dev.transfer_in(ep, total),
                Some(dev) => {
                    let mut data = Vec::with_capacity(total);
                    for t in &data_trbs {
                        let len = (t.status & 0x1_ffff) as usize;
                        if t.control & trb::IDT != 0 {
                            data.extend(&t.param.to_le_bytes()[..len.min(8)]);
                        } else {
                            let mut buf = vec![0u8; len];
                            let _ = self.mem.read(t.param, &mut buf);
                            data.extend(buf);
                        }
                    }
                    dev.transfer_out(ep, &data)
                }
                None => Transfer::Stall,
            };
            match result {
                Transfer::Nak => return, // leave it queued until the device has data
                Transfer::Stall => {
                    if let Some(slot) = &mut self.slots[id as usize - 1] {
                        slot.endpoints[dci].ring = ring;
                    }
                    self.stall(id, dci, &trbs[0]);
                    return;
                }
                Transfer::Data(data) => {
                    log::trace!("xhci: slot {id} endpoint {dci}: {} bytes", data.len());
                    if let Some(slot) = &mut self.slots[id as usize - 1] {
                        slot.endpoints[dci].ring = ring;
                    }
                    self.complete_td(id, dci, &trbs, if is_in { Some(&data) } else { None });
                }
            }
        }
    }

    /// Scatter an IN transfer's `data` over the TD's buffers (or account for an OUT one),
    /// and post its events.
    fn complete_td(&mut self, id: u8, dci: usize, trbs: &[Trb], data: Option<&[u8]>) {
        let mut at = 0usize;
        let mut short = false;
        for t in trbs {
            match t.kind() {
                trb::NORMAL => {
                    let len = (t.status & 0x1_ffff) as usize;
                    let n = match data {
                        Some(d) => {
                            let n = len.min(d.len().saturating_sub(at));
                            let _ = self.mem.write(t.param, &d[at..at + n]);
                            n
                        }
                        None => len,
                    };
                    at += n;
                    let residual = len - n;
                    if residual > 0 && !short {
                        short = true;
                        if t.control & (trb::ISP | trb::IOC) != 0 {
                            self.transfer_event(t.addr, cc::SHORT_PACKET, residual as u32, id, dci);
                            continue;
                        }
                    }
                    if t.control & trb::IOC != 0 {
                        let code = if short { cc::SHORT_PACKET } else { cc::SUCCESS };
                        self.transfer_event(t.addr, code, residual as u32, id, dci);
                    }
                }
                trb::EVENT_DATA if t.control & trb::IOC != 0 => {
                    let code = if short { cc::SHORT_PACKET } else { cc::SUCCESS };
                    self.event(
                        t.param,
                        code << 24 | at as u32,
                        trb::TRANSFER_EVENT << 10 | (dci as u32) << 16 | (id as u32) << 24 | 1 << 2,
                    );
                }
                _ => {}
            }
        }
    }

    /// Retry every endpoint with work waiting: devices with new data call this.
    pub fn poll(&mut self) {
        if self.usbsts & usbsts::HALTED != 0 {
            return;
        }
        for id in 1..=SLOTS as u8 {
            for dci in 2..32 {
                if self.slots[id as usize - 1].as_ref().is_some_and(|s| s.endpoints[dci].active()) {
                    self.run_transfers(id, dci);
                }
            }
        }
    }

    // --- registers --------------------------------------------------------------------------

    fn capability(&self, offset: u64) -> u32 {
        match offset {
            0x00 => (CAP_LENGTH as u32) | 0x0100 << 16, // CAPLENGTH, HCIVERSION 1.0
            0x04 => SLOTS as u32 | 1 << 8 | (PORTS as u32) << 24, // HCSPARAMS1: slots, 1 interrupter, ports
            0x08 => 0xf << 4,                           // HCSPARAMS2: up to 2^15 event ring segments
            0x0c => 0,
            0x10 => 1 | ((EXT_CAPS / 4) as u32) << 16, // HCCPARAMS1: 64-bit, 32-byte contexts, xECP
            0x14 => DOORBELLS as u32,
            0x18 => RUNTIME as u32,
            _ => 0,
        }
    }

    fn ext_capability(&self, offset: u64) -> u32 {
        // One Supported Protocol capability: USB 2.0, on every port.
        match offset {
            0x0 => 0x02 | 0x0200 << 16, // capability ID 2, no next, revision 2.0
            0x4 => u32::from_le_bytes(*b"USB "),
            0x8 => 1 | (PORTS as u32) << 8, // first port 1, PORTS of them
            0xc => 0,
            _ => 0,
        }
    }
}

fn save_ring(w: &mut StateWriter, ring: &Ring) {
    w.u64(ring.dequeue);
    w.bool(ring.cycle);
}

fn restore_ring(r: &mut StateReader) -> crate::Result<Ring> {
    Ok(Ring { dequeue: r.u64()?, cycle: r.bool()? })
}

impl PciFunction for SharedXhci {
    fn save(&self, w: &mut StateWriter) {
        self.0.lock().expect("xhci lock poisoned").save(w);
    }

    fn restore(&mut self, r: &mut StateReader) -> crate::Result<()> {
        self.0.lock().expect("xhci lock poisoned").restore(r)
    }

    fn ids(&self) -> (u16, u16) {
        // QEMU's qemu-xhci IDs; drivers bind to the class.
        (0x1b36, 0x000d)
    }

    fn class(&self) -> u32 {
        0x0c_03_30 // serial bus, USB, XHCI
    }

    fn bars(&self) -> Vec<(usize, BarSpec)> {
        vec![(0, BarSpec { size: BAR_SIZE, wide: true })]
    }

    fn bar_read(&mut self, _bar: usize, offset: u64, data: &mut [u8]) {
        let x = self.0.lock().expect("xhci lock poisoned");
        let word = |o: u64| -> u64 {
            match o {
                o if o < CAP_LENGTH => x.capability(o) as u64,
                o if (EXT_CAPS..EXT_CAPS + 16).contains(&o) => x.ext_capability(o - EXT_CAPS) as u64,
                o if o == OP => x.usbcmd as u64,
                o if o == OP + 0x04 => x.usbsts as u64,
                o if o == OP + 0x08 => 1, // PAGESIZE: 4 KiB
                o if o == OP + 0x14 => x.dnctrl as u64,
                o if o == OP + 0x18 => (x.crcr_running as u64) << 3,
                o if o == OP + 0x1c => 0,
                o if o == OP + 0x30 => x.dcbaap & 0xffff_ffff,
                o if o == OP + 0x34 => x.dcbaap >> 32,
                o if o == OP + 0x38 => x.config as u64,
                o if (OP + 0x400..OP + 0x400 + 0x10 * PORTS as u64).contains(&o) => {
                    let port = ((o - OP - 0x400) / 0x10) as usize;
                    if (o - OP - 0x400).is_multiple_of(0x10) { x.ports[port].portsc as u64 } else { 0 }
                }
                o if o == RUNTIME => 0, // MFINDEX
                o if o == RUNTIME + 0x20 => x.iman as u64,
                o if o == RUNTIME + 0x24 => x.imod as u64,
                o if o == RUNTIME + 0x28 => x.erstsz as u64,
                o if o == RUNTIME + 0x30 => x.erstba & 0xffff_ffff,
                o if o == RUNTIME + 0x34 => x.erstba >> 32,
                o if o == RUNTIME + 0x38 => x.erdp & 0xffff_ffff,
                o if o == RUNTIME + 0x3c => x.erdp >> 32,
                _ => 0,
            }
        };
        let value = if data.len() == 8 {
            word(offset) | word(offset + 4) << 32
        } else {
            word(offset & !3) >> ((offset & 3) * 8)
        };
        write_le(data, value);
    }

    fn bar_write(&mut self, _bar: usize, offset: u64, data: &[u8]) {
        let mut x = self.0.lock().expect("xhci lock poisoned");
        let value = read_le(data);
        let mut words = vec![(offset, value as u32)];
        if data.len() == 8 {
            words.push((offset + 4, (value >> 32) as u32));
        }
        for (o, v) in words {
            x.write_word(o, v);
        }
    }

    fn attach_irq(&mut self, irq: IrqLine) {
        self.0.lock().expect("xhci lock poisoned").irq = Some(irq);
    }
}

impl Xhci {
    fn write_word(&mut self, o: u64, v: u32) {
        log::trace!("xhci: write {v:#x} at {o:#x}");
        let set_low = |r: &mut u64, v: u32| *r = (*r & !0xffff_ffff) | v as u64;
        let set_high = |r: &mut u64, v: u32| *r = (*r & 0xffff_ffff) | (v as u64) << 32;
        match o {
            o if o == OP => {
                if v & usbcmd::RESET != 0 {
                    self.reset();
                    return;
                }
                let was_running = self.usbcmd & usbcmd::RUN != 0;
                self.usbcmd = v;
                match (was_running, v & usbcmd::RUN != 0) {
                    (false, true) => self.start(),
                    (true, false) => self.usbsts |= usbsts::HALTED,
                    _ => {}
                }
                self.update_irq();
            }
            o if o == OP + 0x04 => {
                // Write one to clear EINT, PCD and friends.
                self.usbsts &= !(v & (usbsts::EINT | usbsts::PCD | 1 << 2 | 1 << 10));
            }
            o if o == OP + 0x14 => self.dnctrl = v,
            o if o == OP + 0x18 => {
                // CRCR low: the command ring's start and cycle (only while it's stopped).
                if !self.crcr_running {
                    self.command_ring.dequeue = (self.command_ring.dequeue & !0xffff_ffff) | (v & !0x3f) as u64;
                    self.command_ring.cycle = v & 1 != 0;
                }
            }
            o if o == OP + 0x1c => {
                if !self.crcr_running {
                    self.command_ring.dequeue = (self.command_ring.dequeue & 0xffff_ffff) | (v as u64) << 32;
                }
            }
            o if o == OP + 0x30 => set_low(&mut self.dcbaap, v),
            o if o == OP + 0x34 => set_high(&mut self.dcbaap, v),
            o if o == OP + 0x38 => self.config = v,
            o if (OP + 0x400..OP + 0x400 + 0x10 * PORTS as u64).contains(&o) => {
                if (o - OP - 0x400).is_multiple_of(0x10) {
                    self.write_portsc(((o - OP - 0x400) / 0x10) as usize, v);
                }
            }
            o if o == RUNTIME + 0x20 => {
                // IMAN: IP clears when written as one; IE is plain.
                let ip = self.iman & 1 & !(v & 1);
                self.iman = ip | (v & 2);
                self.update_irq();
            }
            o if o == RUNTIME + 0x24 => self.imod = v,
            o if o == RUNTIME + 0x28 => self.erstsz = v & 0xffff,
            o if o == RUNTIME + 0x30 => {
                set_low(&mut self.erstba, v & !0x3f);
                self.event_segment = 0;
                self.event_index = 0;
                self.event_cycle = true;
            }
            o if o == RUNTIME + 0x34 => set_high(&mut self.erstba, v),
            o if o == RUNTIME + 0x38 => {
                // ERDP low; bit 3 (event handler busy) clears when written as one.
                set_low(&mut self.erdp, v & !0b1000);
            }
            o if o == RUNTIME + 0x3c => set_high(&mut self.erdp, v),
            o if o == DOORBELLS => {
                self.crcr_running = true;
                self.run_commands();
            }
            o if o > DOORBELLS && o < DOORBELLS + 4 * (SLOTS as u64 + 1) => {
                let id = ((o - DOORBELLS) / 4) as u8;
                let dci = (v & 0xff) as usize;
                if let Some(slot) = &mut self.slots[id as usize - 1]
                    && dci < 32
                {
                    // A doorbell restarts a stopped endpoint (not a halted one).
                    slot.endpoints[dci].stopped = false;
                    self.run_endpoint(id, dci);
                }
            }
            _ => {}
        }
    }
}

/// The controller as a PCI function, shared with whatever wakes it (the HID devices' host
/// side, when there's input).
pub struct SharedXhci(pub Arc<std::sync::Mutex<Xhci>>);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::irq::tests::line;
    use crate::devices::usb::{Hid, HidInput, HidKind};
    use crate::layout::RAM_BASE;

    const DCBAA: u64 = RAM_BASE + 0x1000;
    const CMD_RING: u64 = RAM_BASE + 0x2000;
    const ERST: u64 = RAM_BASE + 0x3000;
    const EVENTS: u64 = RAM_BASE + 0x4000;
    const OUT_CTX: u64 = RAM_BASE + 0x5000;
    const IN_CTX: u64 = RAM_BASE + 0x6000;
    const EP0_RING: u64 = RAM_BASE + 0x7000;
    const EP1_RING: u64 = RAM_BASE + 0x8000;
    const BUF: u64 = RAM_BASE + 0x10000;

    struct Driver {
        x: SharedXhci,
        mem: Arc<GuestMemory>,
        cmd_at: u64,
        event_at: u64,
        ep0_at: u64,
        ep1_at: u64,
    }

    impl Driver {
        fn w32(&mut self, o: u64, v: u32) {
            self.x.bar_write(0, o, &v.to_le_bytes());
        }
        fn w64(&mut self, o: u64, v: u64) {
            self.x.bar_write(0, o, &v.to_le_bytes());
        }
        fn r32(&mut self, o: u64) -> u32 {
            let mut b = [0; 4];
            self.x.bar_read(0, o, &mut b);
            u32::from_le_bytes(b)
        }
        fn put_trb(&self, at: u64, param: u64, status: u32, control: u32) {
            let mut b = param.to_le_bytes().to_vec();
            b.extend(status.to_le_bytes());
            b.extend((control | 1).to_le_bytes());
            self.mem.write(at, &b).unwrap();
        }
        /// The next event: (param, status, control), or None.
        fn next_event(&mut self) -> Option<(u64, u32, u32)> {
            let mut b = [0u8; 16];
            self.mem.read(self.event_at, &mut b).unwrap();
            let control = u32::from_le_bytes(b[12..16].try_into().unwrap());
            if control & 1 == 0 {
                return None;
            }
            self.event_at += 16;
            Some((
                u64::from_le_bytes(b[0..8].try_into().unwrap()),
                u32::from_le_bytes(b[8..12].try_into().unwrap()),
                control,
            ))
        }
        fn command(&mut self, param: u64, control: u32) -> (u32, u8) {
            self.put_trb(self.cmd_at, param, 0, control);
            self.cmd_at += 16;
            self.w32(DOORBELLS, 0);
            let (_, status, control) = self.next_event().expect("a completion");
            assert_eq!((control >> 10) & 0x3f, trb::COMMAND_COMPLETION);
            (status >> 24, (control >> 24) as u8)
        }
        fn control_in(&mut self, slot: u8, setup: [u8; 8], len: u32) -> Vec<u8> {
            self.put_trb(self.ep0_at, u64::from_le_bytes(setup), 8, trb::SETUP << 10 | trb::IDT | 3 << 16);
            self.put_trb(self.ep0_at + 16, BUF, len, trb::DATA << 10 | 1 << 16 | trb::ISP);
            self.put_trb(self.ep0_at + 32, 0, 0, trb::STATUS << 10 | trb::IOC);
            self.ep0_at += 48;
            self.w32(DOORBELLS + 4 * slot as u64, 1);
            let mut residual = 0;
            while let Some((_, status, _)) = self.next_event() {
                if status >> 24 == cc::SHORT_PACKET {
                    residual = status & 0xff_ffff;
                }
            }
            let mut out = vec![0u8; len as usize];
            self.mem.read(BUF, &mut out).unwrap();
            out.truncate((len - residual) as usize);
            out
        }
    }

    #[test]
    fn enumerates_a_keyboard_and_delivers_keys() {
        let mem = Arc::new(GuestMemory::new(RAM_BASE, 1 << 20).unwrap());
        let input = HidInput::default();
        let xhci = Xhci::new(vec![Box::new(Hid::new(HidKind::Keyboard, input.clone()))], mem.clone());
        let shared = Arc::new(std::sync::Mutex::new(xhci));
        let mut d = Driver {
            x: SharedXhci(shared.clone()),
            mem: mem.clone(),
            cmd_at: CMD_RING,
            event_at: EVENTS,
            ep0_at: EP0_RING,
            ep1_at: EP1_RING,
        };
        let (irq, sink) = line(36);
        d.x.attach_irq(irq);

        assert_eq!(d.r32(0) & 0xff, CAP_LENGTH as u32);
        assert_eq!(d.r32(EXT_CAPS + 4), u32::from_le_bytes(*b"USB "));
        // Set up the rings and run.
        d.mem.write(ERST, &EVENTS.to_le_bytes()).unwrap();
        d.mem.write(ERST + 8, &64u32.to_le_bytes()).unwrap();
        d.w32(RUNTIME + 0x28, 1);
        d.w64(RUNTIME + 0x30, ERST);
        d.w64(RUNTIME + 0x38, EVENTS);
        d.w64(OP + 0x18, CMD_RING | 1);
        d.w64(OP + 0x30, DCBAA);
        d.w32(RUNTIME + 0x20, 2); // IE
        d.w32(OP, usbcmd::RUN | usbcmd::INTE);
        let (param, _, control) = d.next_event().expect("port change");
        assert_eq!(((control >> 10) & 0x3f, param >> 24), (trb::PORT_STATUS_CHANGE, 1));
        assert!(sink.level(36), "interrupt pending");
        d.w32(RUNTIME + 0x20, 3); // acknowledge
        assert!(!sink.level(36));
        assert_eq!(d.r32(OP + 0x400) & (portsc::CCS | 0xf << 10), portsc::CCS | 1 << 10, "full speed device");
        d.w32(OP + 0x400, portsc::PR);
        assert!(d.r32(OP + 0x400) & portsc::PED != 0);
        assert!(d.next_event().is_some(), "reset change");

        let (code, slot) = d.command(0, trb::ENABLE_SLOT << 10);
        assert_eq!((code, slot), (cc::SUCCESS, 1));
        d.mem.write(DCBAA + 8, &OUT_CTX.to_le_bytes()).unwrap();
        // Input context: add slot and EP0; slot on port 1; EP0 control, ring at EP0_RING.
        d.mem.write(IN_CTX + 4, &3u32.to_le_bytes()).unwrap();
        d.mem.write(IN_CTX + 32 + 4, &(1u32 << 16).to_le_bytes()).unwrap();
        d.mem.write(IN_CTX + 64 + 4, &(4u32 << 3 | 8 << 16).to_le_bytes()).unwrap();
        d.mem.write(IN_CTX + 64 + 8, &(EP0_RING | 1).to_le_bytes()).unwrap();
        assert_eq!(d.command(IN_CTX, trb::ADDRESS_DEVICE << 10 | 1 << 24).0, cc::SUCCESS);
        let mut dw3 = [0u8; 4];
        d.mem.read(OUT_CTX + 12, &mut dw3).unwrap();
        assert_eq!(u32::from_le_bytes(dw3) >> 27, 2, "addressed");

        let desc = d.control_in(1, [0x80, 6, 0, 1, 0, 0, 18, 0], 18);
        assert_eq!((desc.len(), desc[0], desc[1]), (18, 18, 1), "device descriptor");
        let cfg = d.control_in(1, [0x80, 6, 0, 2, 0, 0, 0xff, 0], 255);
        assert_eq!(cfg.len(), 34, "a short packet: all of the configuration");

        // A request the device doesn't support (the device qualifier) stalls. The endpoint
        // context then points at the TRB that stalled: Linux works out from it where to
        // carry on, and hung the device when it was left stale.
        let setup_at = d.ep0_at;
        d.put_trb(setup_at, u64::from_le_bytes([0x80, 6, 0, 6, 0, 0, 10, 0]), 8, trb::SETUP << 10 | trb::IDT | 3 << 16);
        d.put_trb(setup_at + 16, BUF, 10, trb::DATA << 10 | 1 << 16);
        d.put_trb(setup_at + 32, 0, 0, trb::STATUS << 10 | trb::IOC);
        d.ep0_at += 48;
        d.w32(DOORBELLS + 4, 1);
        let (param, status, _) = d.next_event().expect("the stall");
        assert_eq!((param, status >> 24), (setup_at + 16, cc::STALL));
        let mut deq = [0u8; 8];
        d.mem.read(OUT_CTX + 32 + 8, &mut deq).unwrap();
        assert_eq!(u64::from_le_bytes(deq), (setup_at + 16) | 1, "dequeue at the stalled TRB, cycle 1");
        // The driver resets the endpoint and moves its dequeue pointer past the transfer.
        assert_eq!(d.command(0, trb::RESET_ENDPOINT << 10 | 1 << 16 | 1 << 24).0, cc::SUCCESS);
        assert_eq!(d.command(d.ep0_at | 1, trb::SET_TR_DEQUEUE << 10 | 1 << 16 | 1 << 24).0, cc::SUCCESS);
        let desc = d.control_in(1, [0x80, 6, 0, 1, 0, 0, 18, 0], 18);
        assert_eq!(desc.len(), 18, "control transfers work again");
        // Stopping leaves the dequeue pointer at the next TRB to run.
        assert_eq!(d.command(0, trb::STOP_ENDPOINT << 10 | 1 << 16 | 1 << 24).0, cc::SUCCESS);
        d.mem.read(OUT_CTX + 32 + 8, &mut deq).unwrap();
        assert_eq!(u64::from_le_bytes(deq), d.ep0_at | 1);

        // Configure EP1 IN (DCI 3), interrupt.
        d.mem.write(IN_CTX + 4, &(1u32 << 3 | 1).to_le_bytes()).unwrap();
        d.mem.write(IN_CTX + 32 + 3 * 32 + 4, &(7u32 << 3 | 8 << 16).to_le_bytes()).unwrap();
        d.mem.write(IN_CTX + 32 + 3 * 32 + 8, &(EP1_RING | 1).to_le_bytes()).unwrap();
        assert_eq!(d.command(IN_CTX, trb::CONFIGURE_ENDPOINT << 10 | 1 << 24).0, cc::SUCCESS);

        // An interrupt transfer waits for a key.
        d.put_trb(d.ep1_at, BUF + 0x100, 8, trb::NORMAL << 10 | trb::IOC | trb::ISP);
        d.ep1_at += 16;
        d.w32(DOORBELLS + 4, 3);
        assert!(d.next_event().is_none(), "no key yet");
        input.key(0x04, true);
        shared.lock().unwrap().poll();
        let (param, status, control) = d.next_event().expect("the report");
        assert_eq!((param, status >> 24, (control >> 16) & 0x1f), (EP1_RING, cc::SUCCESS, 3));
        let mut report = [0u8; 8];
        d.mem.read(BUF + 0x100, &mut report).unwrap();
        assert_eq!(report, [0, 0, 0x04, 0, 0, 0, 0, 0]);

        // Suspend and resume: a new controller given the saved state carries on with the
        // guest's rings, slots and endpoints as they were.
        let mut w = StateWriter::new();
        d.x.save(&mut w);
        let input = HidInput::default();
        let back = Arc::new(std::sync::Mutex::new(Xhci::new(
            vec![Box::new(Hid::new(HidKind::Keyboard, input.clone()))],
            mem.clone(),
        )));
        let mut restored = SharedXhci(back.clone());
        restored.restore(&mut StateReader::new(&w.into_bytes())).unwrap();
        d.x = restored;
        assert!(d.r32(OP + 0x400) & portsc::PED != 0, "the port is still enabled");
        d.put_trb(d.ep1_at, BUF + 0x200, 8, trb::NORMAL << 10 | trb::IOC | trb::ISP);
        d.ep1_at += 16;
        d.w32(DOORBELLS + 4, 3);
        input.key(0x05, true);
        back.lock().unwrap().poll();
        let (param, status, _) = d.next_event().expect("a report after resuming");
        assert_eq!((param, status >> 24), (EP1_RING + 16, cc::SUCCESS));
        d.mem.read(BUF + 0x200, &mut report).unwrap();
        assert_eq!(report, [0, 0, 0x05, 0, 0, 0, 0, 0]);
    }
}
