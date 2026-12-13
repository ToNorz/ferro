//! ACPI tables describing the machine, for guests that want ACPI rather than a device tree
//! (Windows, and Linux when told to).
//!
//! They're handed to the firmware the way QEMU does it: as `fw_cfg` files, `etc/acpi/tables`
//! (every table) and `etc/acpi/rsdp`, with `etc/table-loader`, a script of commands telling
//! EDK2 to place the files in memory, patch the pointers between tables with where they
//! ended up, and fix the checksums. EDK2 then installs the tables and gives them to the OS.
//!
//! Tables: FADT (hardware-reduced, PSCI over HVC), DSDT, MADT (GICv3), GTDT (generic
//! timer), SPCR (the PL011 console), MCFG (PCIe ECAM), and the XSDT listing them.

use super::aml;
use super::sysreg::mpidr_affinity;
use super::timer;
use crate::layout::{self, spi, spi_intid};

/// OEM ID and table ID in every header.
const OEM_ID: &[u8; 6] = b"FERRO ";
const OEM_TABLE_ID: &[u8; 8] = b"FERROVMM";
/// The `fw_cfg` file holding every table.
pub const TABLES_FILE: &str = "etc/acpi/tables";
/// The `fw_cfg` file holding the RSDP.
pub const RSDP_FILE: &str = "etc/acpi/rsdp";
/// The `fw_cfg` file holding the loader script.
pub const LOADER_FILE: &str = "etc/table-loader";

/// What the tables describe.
pub struct Machine {
    /// Number of vCPUs.
    pub cpus: usize,
    /// How many virtio-mmio slots are in use, from slot 0 up.
    pub virtio_slots: usize,
    /// Whether the vCPUs have EL2 (nested virtualization): PSCI is then called with SMC,
    /// and each GICC entry names the GIC's maintenance interrupt.
    pub nested: bool,
    /// Whether to describe the serial port as the console (SPCR), which Linux then uses by
    /// default. Left out for VMs with a screen, which is their console instead.
    pub serial_console: bool,
}

/// The three `fw_cfg` files: tables, RSDP, and the loader script.
pub struct Files {
    /// Every table, one after another.
    pub tables: Vec<u8>,
    /// The RSDP, pointing at the XSDT.
    pub rsdp: Vec<u8>,
    /// The loader commands.
    pub loader: Vec<u8>,
}

/// A 36-byte table header; length and checksum are filled in by [`finish`].
fn header(sig: &[u8; 4], revision: u8) -> Vec<u8> {
    let mut h = Vec::with_capacity(36);
    h.extend(sig);
    h.extend(0u32.to_le_bytes()); // length
    h.push(revision);
    h.push(0); // checksum
    h.extend(OEM_ID);
    h.extend(OEM_TABLE_ID);
    h.extend(1u32.to_le_bytes()); // OEM revision
    h.extend(b"FRRO");
    h.extend(1u32.to_le_bytes()); // creator revision
    h
}

/// Fill in the table's length. The checksum is the loader's job, after pointers are patched.
fn finish(mut t: Vec<u8>) -> Vec<u8> {
    let len = t.len() as u32;
    t[4..8].copy_from_slice(&len.to_le_bytes());
    t
}

fn u16le(t: &mut Vec<u8>, v: u16) {
    t.extend(v.to_le_bytes());
}
fn u32le(t: &mut Vec<u8>, v: u32) {
    t.extend(v.to_le_bytes());
}
fn u64le(t: &mut Vec<u8>, v: u64) {
    t.extend(v.to_le_bytes());
}

/// A Generic Address Structure for a memory-mapped register.
fn gas(t: &mut Vec<u8>, bit_width: u8, access_size: u8, address: u64) {
    t.extend([0, bit_width, 0, access_size]);
    u64le(t, address);
}

fn dsdt(m: &Machine) -> Vec<u8> {
    let mut sb = Vec::new();
    for cpu in 0..m.cpus {
        sb.extend(aml::device(
            &format!("C{cpu:03X}"),
            [aml::name_def("_HID", aml::string("ACPI0007")), aml::name_def("_UID", aml::int(cpu as u64))].concat(),
        ));
    }
    sb.extend(aml::device(
        "COM0",
        [
            aml::name_def("_HID", aml::string("ARMH0011")),
            aml::name_def("_UID", aml::int(0)),
            aml::name_def(
                "_CRS",
                aml::resources(vec![
                    aml::memory32_fixed(layout::UART_BASE as u32, layout::PRIMECELL_SIZE as u32),
                    aml::interrupt(spi_intid(spi::UART)),
                ]),
            ),
        ]
        .concat(),
    ));
    for slot in 0..m.virtio_slots {
        sb.extend(aml::device(
            &format!("VR{slot:02X}"),
            [
                aml::name_def("_HID", aml::string("LNRO0005")),
                aml::name_def("_UID", aml::int(slot as u64)),
                aml::name_def("_CCA", aml::int(1)),
                aml::name_def(
                    "_CRS",
                    aml::resources(vec![
                        aml::memory32_fixed(layout::virtio_mmio_base(slot) as u32, layout::VIRTIO_MMIO_SIZE as u32),
                        aml::interrupt(spi_intid(spi::VIRTIO_MMIO_BASE + slot as u32)),
                    ]),
                ),
            ]
            .concat(),
        ));
    }
    // PCI INTx routing: four slots' four pins swizzled onto four SPIs, as in the device tree.
    let mut prt = Vec::new();
    for slot in 0..32u64 {
        for pin in 0..4u64 {
            let gsiv = spi_intid(spi::PCI_INTX + ((slot + pin) % 4) as u32);
            prt.push(aml::pkg(vec![
                aml::int((slot << 16) | 0xffff),
                aml::int(pin),
                aml::int(0),
                aml::int(gsiv as u64),
            ]));
        }
    }
    sb.extend(aml::device(
        "PCI0",
        [
            aml::name_def("_HID", aml::eisa_id("PNP0A08")),
            aml::name_def("_CID", aml::eisa_id("PNP0A03")),
            aml::name_def("_SEG", aml::int(0)),
            aml::name_def("_BBN", aml::int(0)),
            aml::name_def("_UID", aml::int(0)),
            aml::name_def("_CCA", aml::int(1)),
            aml::name_def("_PRT", aml::pkg(prt)),
            aml::name_def(
                "_CRS",
                aml::resources(vec![
                    aml::word_bus_number(0, (layout::PCIE_BUSES - 1) as u16),
                    aml::qword_memory(layout::PCIE_MMIO_BASE, layout::PCIE_MMIO_SIZE),
                    aml::qword_io_translated(layout::PCIE_PIO_SIZE, layout::PCIE_PIO_BASE),
                ]),
            ),
            // Grant the OS every PCIe feature it asks to control.
            aml::method("_OSC", 4, aml::return_arg(3)),
        ]
        .concat(),
    ));
    let mut t = header(b"DSDT", 2);
    t.extend(aml::scope("\\_SB", sb));
    finish(t)
}

fn fadt(dsdt_offset: u64, nested: bool) -> Vec<u8> {
    let mut t = header(b"FACP", 6);
    t.resize(276, 0);
    // Flags: HW_REDUCED_ACPI.
    t[112..116].copy_from_slice(&(1u32 << 20).to_le_bytes());
    // ARM boot architecture: PSCI compliant, with calls by HVC (by SMC for a guest at EL2).
    let boot_flags: u16 = if nested { 0b01 } else { 0b11 };
    t[129..131].copy_from_slice(&boot_flags.to_le_bytes());
    // FADT minor version: ACPI 6.3.
    t[131] = 3;
    // X_DSDT: patched by the loader to the DSDT's address.
    t[140..148].copy_from_slice(&dsdt_offset.to_le_bytes());
    t[268..276].copy_from_slice(b"FERROVMM");
    finish(t)
}

fn madt(m: &Machine) -> Vec<u8> {
    let mut t = header(b"APIC", 4);
    u32le(&mut t, 0); // local interrupt controller address: unused on ARM
    u32le(&mut t, 0); // flags
    for cpu in 0..m.cpus {
        // GICC, 80 bytes.
        t.extend([0x0b, 80]);
        u16le(&mut t, 0);
        u32le(&mut t, cpu as u32); // CPU interface number
        u32le(&mut t, cpu as u32); // ACPI processor UID, matching the CPU's _UID
        u32le(&mut t, 1); // enabled
        u32le(&mut t, 0); // parking protocol version
        u32le(&mut t, 0); // performance interrupt
        u64le(&mut t, 0); // parked address
        u64le(&mut t, 0); // GIC CPU interface: system registers, no memory frame
        u64le(&mut t, 0); // GICV
        u64le(&mut t, 0); // GICH
        // VGIC maintenance interrupt, for a guest hypervisor.
        u32le(&mut t, if m.nested { timer::GIC_MAINTENANCE_PPI + 16 } else { 0 });
        u64le(&mut t, 0); // GICR: given by the GICR structure below
        u64le(&mut t, mpidr_affinity(cpu));
        t.extend([0, 0, 0, 0]); // efficiency class, reserved, SPE interrupt
    }
    // GICD, 24 bytes.
    t.extend([0x0c, 24]);
    u16le(&mut t, 0);
    u32le(&mut t, 0); // GIC ID
    u64le(&mut t, layout::GIC_DIST_BASE);
    u32le(&mut t, 0); // system vector base
    t.extend([3, 0, 0, 0]); // GICv3
    // GICR, 16 bytes: every vCPU's redistributor, one after another.
    t.extend([0x0e, 16]);
    u16le(&mut t, 0);
    u64le(&mut t, layout::GIC_REDIST_BASE);
    u32le(&mut t, (m.cpus as u64 * layout::GIC_REDIST_SIZE) as u32);
    finish(t)
}

fn gtdt() -> Vec<u8> {
    let mut t = header(b"GTDT", 2);
    u64le(&mut t, u64::MAX); // CntControlBase: none
    u32le(&mut t, 0);
    // Level-triggered, active high, always on.
    const FLAGS: u32 = 0b100;
    for ppi in [timer::SECURE_PHYS_PPI, timer::PHYS_PPI, timer::VTIMER_PPI, timer::HYP_PPI] {
        u32le(&mut t, ppi + 16);
        u32le(&mut t, FLAGS);
    }
    u64le(&mut t, u64::MAX); // CntReadBase: none
    u32le(&mut t, 0); // platform timers
    u32le(&mut t, 0);
    finish(t)
}

fn spcr() -> Vec<u8> {
    let mut t = header(b"SPCR", 2);
    t.push(3); // ARM PL011
    t.extend([0, 0, 0]);
    gas(&mut t, 32, 3, layout::UART_BASE);
    t.push(0b1000); // interrupt: GIC
    t.push(0); // IRQ
    u32le(&mut t, spi_intid(spi::UART));
    t.extend([7, 0, 1, 0, 0, 0]); // 115200 baud, no parity, 1 stop bit, no flow control, VT100
    u16le(&mut t, 0xffff); // PCI device ID: not PCI
    u16le(&mut t, 0xffff);
    t.extend([0, 0, 0]);
    u32le(&mut t, 0);
    t.push(0);
    u32le(&mut t, 0);
    finish(t)
}

fn mcfg() -> Vec<u8> {
    let mut t = header(b"MCFG", 1);
    u64le(&mut t, 0);
    u64le(&mut t, layout::PCIE_ECAM_BASE);
    u16le(&mut t, 0);
    t.push(0);
    t.push((layout::PCIE_BUSES - 1) as u8);
    u32le(&mut t, 0);
    finish(t)
}

/// QEMU's linker/loader commands, 128 bytes each.
mod cmd {
    pub const ALLOCATE: u32 = 1;
    pub const ADD_POINTER: u32 = 2;
    pub const ADD_CHECKSUM: u32 = 3;
    /// Allocate anywhere (rather than in the legacy BIOS area).
    pub const ZONE_HIGH: u8 = 1;
}

fn file_field(name: &str) -> [u8; 56] {
    let mut f = [0u8; 56];
    f[..name.len()].copy_from_slice(name.as_bytes());
    f
}

struct Loader(Vec<u8>);

impl Loader {
    fn command(&mut self, kind: u32, body: &[u8]) {
        let mut c = kind.to_le_bytes().to_vec();
        c.extend(body);
        c.resize(128, 0);
        self.0.extend(c);
    }

    fn allocate(&mut self, file: &str, align: u32) {
        let mut b = file_field(file).to_vec();
        b.extend(align.to_le_bytes());
        b.push(cmd::ZONE_HIGH);
        self.command(cmd::ALLOCATE, &b);
    }

    /// Add `src`'s address to the `size`-byte value at `offset` in `dest`.
    fn add_pointer(&mut self, dest: &str, src: &str, offset: u32, size: u8) {
        let mut b = file_field(dest).to_vec();
        b.extend(file_field(src));
        b.extend(offset.to_le_bytes());
        b.push(size);
        self.command(cmd::ADD_POINTER, &b);
    }

    /// Make the byte at `offset` the checksum of `file[start..start + length]`.
    fn add_checksum(&mut self, file: &str, offset: u32, start: u32, length: u32) {
        let mut b = file_field(file).to_vec();
        for v in [offset, start, length] {
            b.extend(v.to_le_bytes());
        }
        self.command(cmd::ADD_CHECKSUM, &b);
    }
}

/// Build the tables and the script that installs them.
pub fn build(m: &Machine) -> Files {
    let mut tables = Vec::new();
    let mut loader = Loader(Vec::new());
    loader.allocate(TABLES_FILE, 64);
    loader.allocate(RSDP_FILE, 16);

    let place = |tables: &mut Vec<u8>, t: Vec<u8>| -> u32 {
        while !tables.len().is_multiple_of(8) {
            tables.push(0);
        }
        let at = tables.len() as u32;
        tables.extend(t);
        at
    };
    let dsdt_at = place(&mut tables, dsdt(m));
    let fadt_at = place(&mut tables, fadt(dsdt_at as u64, m.nested));
    loader.add_pointer(TABLES_FILE, TABLES_FILE, fadt_at + 140, 8);
    let mut others = vec![madt(m), gtdt(), mcfg()];
    if m.serial_console {
        others.push(spcr());
    }
    let mut entries = vec![fadt_at];
    for t in others {
        entries.push(place(&mut tables, t));
    }
    let mut xsdt = header(b"XSDT", 1);
    for &e in &entries {
        xsdt.extend((e as u64).to_le_bytes());
    }
    let xsdt = finish(xsdt);
    let xsdt_at = place(&mut tables, xsdt);
    for i in 0..entries.len() as u32 {
        loader.add_pointer(TABLES_FILE, TABLES_FILE, xsdt_at + 36 + 8 * i, 8);
    }
    // Checksums last, once every pointer is in place.
    let mut at = 0usize;
    while at + 8 <= tables.len() {
        let len = u32::from_le_bytes(tables[at + 4..at + 8].try_into().unwrap()) as usize;
        if len >= 36 {
            loader.add_checksum(TABLES_FILE, at as u32 + 9, at as u32, len as u32);
            at = (at + len).next_multiple_of(8);
        } else {
            at += 8;
        }
    }

    let mut rsdp = b"RSD PTR ".to_vec();
    rsdp.push(0); // checksum of the first 20 bytes
    rsdp.extend(OEM_ID);
    rsdp.push(2); // revision: ACPI 2.0+
    rsdp.extend(0u32.to_le_bytes()); // RSDT: none
    rsdp.extend(36u32.to_le_bytes());
    rsdp.extend((xsdt_at as u64).to_le_bytes());
    rsdp.extend([0, 0, 0, 0]); // extended checksum, reserved
    loader.add_pointer(RSDP_FILE, TABLES_FILE, 24, 8);
    loader.add_checksum(RSDP_FILE, 8, 0, 20);
    loader.add_checksum(RSDP_FILE, 32, 0, 36);

    Files { tables, rsdp, loader: loader.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Find a table by signature; its offset and bytes.
    fn table<'a>(tables: &'a [u8], sig: &[u8; 4]) -> (usize, &'a [u8]) {
        let mut at = 0;
        while at + 8 <= tables.len() {
            let len = u32::from_le_bytes(tables[at + 4..at + 8].try_into().unwrap()) as usize;
            if &tables[at..at + 4] == sig {
                return (at, &tables[at..at + len]);
            }
            at = if len >= 36 { (at + len).next_multiple_of(8) } else { at + 8 };
        }
        panic!("no {sig:?} table");
    }

    #[test]
    fn builds_linked_tables() {
        let f = build(&Machine { cpus: 4, virtio_slots: 3, nested: false, serial_console: true });
        let (dsdt_at, dsdt) = table(&f.tables, b"DSDT");
        let (_, fadt) = table(&f.tables, b"FACP");
        assert_eq!(fadt.len(), 276);
        assert_eq!(u64::from_le_bytes(fadt[140..148].try_into().unwrap()), dsdt_at as u64, "X_DSDT, before patching");
        let (_, madt) = table(&f.tables, b"APIC");
        assert_eq!(madt.len(), 44 + 4 * 80 + 24 + 16);
        let (xsdt_at, xsdt) = table(&f.tables, b"XSDT");
        assert_eq!(xsdt.len(), 36 + 5 * 8, "FADT, MADT, GTDT, SPCR, MCFG");
        assert_eq!(u64::from_le_bytes(f.rsdp[24..32].try_into().unwrap()), xsdt_at as u64);
        assert_eq!(table(&f.tables, b"GTDT").1.len(), 96);
        assert_eq!(table(&f.tables, b"SPCR").1.len(), 80);
        assert_eq!(table(&f.tables, b"MCFG").1.len(), 60);
        // The DSDT holds the devices.
        for needle in [&b"ARMH0011"[..], b"LNRO0005", b"PCI0", b"_OSC", b"ACPI0007"] {
            assert!(dsdt.windows(needle.len()).any(|w| w == needle), "{needle:?}");
        }
        assert_eq!(f.loader.len() % 128, 0);
        assert_eq!(&f.loader[4..19], b"etc/acpi/tables");
    }

    #[test]
    fn nested_machines_call_psci_with_smc_and_name_the_maintenance_interrupt() {
        let plain = build(&Machine { cpus: 2, virtio_slots: 0, nested: false, serial_console: true });
        let nested = build(&Machine { cpus: 2, virtio_slots: 0, nested: true, serial_console: true });
        let screen = build(&Machine { cpus: 2, virtio_slots: 0, nested: false, serial_console: false });
        assert!(screen.tables.windows(4).all(|w| w != b"SPCR"), "no serial console with a screen");
        let flags = |f: &Files| u16::from_le_bytes(table(&f.tables, b"FACP").1[129..131].try_into().unwrap());
        assert_eq!(flags(&plain), 0b11, "PSCI by HVC");
        assert_eq!(flags(&nested), 0b01, "PSCI by SMC");
        // The first GICC entry's VGIC maintenance interrupt.
        let maintenance =
            |f: &Files| u32::from_le_bytes(table(&f.tables, b"APIC").1[44 + 56..44 + 60].try_into().unwrap());
        assert_eq!(maintenance(&plain), 0);
        assert_eq!(maintenance(&nested), 25);
    }
}
