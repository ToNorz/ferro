//! The flattened device tree (FDT) that tells the guest what hardware it has.
//!
//! ARM64 Linux discovers devices from the device tree rather than probing for them, so this
//! must describe exactly the machine in `layout.rs`: RAM, vCPUs, the GIC, the timer, PSCI,
//! and each device's registers and interrupt. The `/chosen` node carries the kernel command
//! line, the initrd's location and a random seed.

use vm_fdt::FdtWriter;

use super::sysreg::mpidr_affinity;
use super::timer;
use crate::Result;
use crate::layout::{self, spi};

/// Phandles: how nodes refer to each other.
mod phandle {
    pub const GIC: u32 = 1;
    pub const CLOCK: u32 = 2;
}

/// Device tree interrupt specifier flags (`#interrupt-cells = 3`: type, number, flags).
mod irq {
    pub const TYPE_SPI: u32 = 0;
    pub const TYPE_PPI: u32 = 1;
    pub const LEVEL_HIGH: u32 = 4;
}

/// The PrimeCell peripherals' bus clock, which their drivers insist on.
const APB_CLOCK_HZ: u32 = 24_000_000;

/// What the device tree describes.
#[derive(Clone, Debug)]
pub struct MachineDescription<'a> {
    /// Number of vCPUs.
    pub cpus: usize,
    /// Guest RAM: base and size.
    pub memory: (u64, u64),
    /// The kernel command line.
    pub cmdline: &'a str,
    /// The initrd's guest address range.
    pub initrd: Option<(u64, u64)>,
    /// Random bytes for the kernel's entropy pool and address space randomization.
    pub rng_seed: [u8; 32],
}

/// Build the device tree blob.
pub fn build(m: &MachineDescription) -> Result<Vec<u8>> {
    let mut fdt = FdtWriter::new()?;
    let root = fdt.begin_node("")?;
    fdt.property_string("compatible", "linux,dummy-virt")?;
    fdt.property_string("model", "Ferro VMM")?;
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("interrupt-parent", phandle::GIC)?;

    chosen(&mut fdt, m)?;
    memory(&mut fdt, m.memory)?;
    cpus(&mut fdt, m.cpus)?;
    psci(&mut fdt)?;
    gic(&mut fdt, m.cpus)?;
    timer(&mut fdt)?;
    clock(&mut fdt)?;
    primecell(&mut fdt, "pl011", layout::UART_BASE, spi::UART, &["uartclk", "apb_pclk"])?;
    primecell(&mut fdt, "pl031", layout::RTC_BASE, spi::RTC, &["apb_pclk"])?;

    fdt.end_node(root)?;
    let blob = fdt.finish()?;
    if blob.len() as u64 > super::linux::DTB_MAX_SIZE {
        return Err(crate::Error::DeviceTree(format!("{} bytes is too large", blob.len())));
    }
    Ok(blob)
}

/// The node name of the serial port, for `/chosen/stdout-path`.
fn uart_path() -> String {
    format!("/pl011@{:x}", layout::UART_BASE)
}

fn chosen(fdt: &mut FdtWriter, m: &MachineDescription) -> Result<()> {
    let node = fdt.begin_node("chosen")?;
    fdt.property_string("bootargs", m.cmdline)?;
    fdt.property_string("stdout-path", &uart_path())?;
    if let Some((start, end)) = m.initrd {
        fdt.property_u64("linux,initrd-start", start)?;
        fdt.property_u64("linux,initrd-end", end)?;
    }
    fdt.property("rng-seed", &m.rng_seed)?;
    fdt.property_u64("kaslr-seed", u64::from_le_bytes(m.rng_seed[..8].try_into().expect("8 bytes")))?;
    Ok(fdt.end_node(node)?)
}

fn memory(fdt: &mut FdtWriter, (base, size): (u64, u64)) -> Result<()> {
    let node = fdt.begin_node(&format!("memory@{base:x}"))?;
    fdt.property_string("device_type", "memory")?;
    fdt.property_array_u64("reg", &[base, size])?;
    Ok(fdt.end_node(node)?)
}

fn cpus(fdt: &mut FdtWriter, count: usize) -> Result<()> {
    let node = fdt.begin_node("cpus")?;
    fdt.property_u32("#address-cells", 1)?;
    fdt.property_u32("#size-cells", 0)?;
    for i in 0..count {
        let affinity = mpidr_affinity(i) as u32;
        let cpu = fdt.begin_node(&format!("cpu@{affinity:x}"))?;
        fdt.property_string("device_type", "cpu")?;
        fdt.property_string("compatible", "arm,arm-v8")?;
        fdt.property_u32("reg", affinity)?;
        fdt.property_string("enable-method", "psci")?;
        fdt.end_node(cpu)?;
    }
    Ok(fdt.end_node(node)?)
}

fn psci(fdt: &mut FdtWriter) -> Result<()> {
    let node = fdt.begin_node("psci")?;
    fdt.property_string_list("compatible", vec!["arm,psci-1.0".into(), "arm,psci-0.2".into()])?;
    fdt.property_string("method", "hvc")?;
    Ok(fdt.end_node(node)?)
}

fn gic(fdt: &mut FdtWriter, cpus: usize) -> Result<()> {
    let node = fdt.begin_node(&format!("intc@{:x}", layout::GIC_DIST_BASE))?;
    fdt.property_string("compatible", "arm,gic-v3")?;
    fdt.property_null("interrupt-controller")?;
    fdt.property_u32("#interrupt-cells", 3)?;
    let redist_size = cpus as u64 * layout::GIC_REDIST_SIZE;
    fdt.property_array_u64(
        "reg",
        &[layout::GIC_DIST_BASE, layout::GIC_DIST_SIZE, layout::GIC_REDIST_BASE, redist_size],
    )?;
    fdt.property_phandle(phandle::GIC)?;
    Ok(fdt.end_node(node)?)
}

fn timer(fdt: &mut FdtWriter) -> Result<()> {
    let node = fdt.begin_node("timer")?;
    fdt.property_string("compatible", "arm,armv8-timer")?;
    fdt.property_null("always-on")?;
    let mut cells = Vec::new();
    for ppi in [timer::SECURE_PHYS_PPI, timer::PHYS_PPI, timer::VTIMER_PPI, timer::HYP_PPI] {
        cells.extend([irq::TYPE_PPI, ppi, irq::LEVEL_HIGH]);
    }
    fdt.property_array_u32("interrupts", &cells)?;
    Ok(fdt.end_node(node)?)
}

fn clock(fdt: &mut FdtWriter) -> Result<()> {
    let node = fdt.begin_node("apb-pclk")?;
    fdt.property_string("compatible", "fixed-clock")?;
    fdt.property_u32("#clock-cells", 0)?;
    fdt.property_u32("clock-frequency", APB_CLOCK_HZ)?;
    fdt.property_string("clock-output-names", "clk24mhz")?;
    fdt.property_phandle(phandle::CLOCK)?;
    Ok(fdt.end_node(node)?)
}

/// An Arm PrimeCell peripheral: the PL011, PL031 and PL061 all look alike to the tree.
fn primecell(fdt: &mut FdtWriter, name: &str, base: u64, spi: u32, clocks: &[&str]) -> Result<()> {
    let node = fdt.begin_node(&format!("{name}@{base:x}"))?;
    fdt.property_string_list("compatible", vec![format!("arm,{name}"), "arm,primecell".into()])?;
    fdt.property_array_u64("reg", &[base, layout::PRIMECELL_SIZE])?;
    fdt.property_array_u32("interrupts", &[irq::TYPE_SPI, spi, irq::LEVEL_HIGH])?;
    fdt.property_array_u32("clocks", &vec![phandle::CLOCK; clocks.len()])?;
    fdt.property_string_list("clock-names", clocks.iter().map(|c| c.to_string()).collect())?;
    Ok(fdt.end_node(node)?)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// A device tree parsed back into `node path → property name → value`.
    pub(crate) type Tree = BTreeMap<String, BTreeMap<String, Vec<u8>>>;

    /// Parse a device tree blob: just enough of the format to check what was written.
    pub(crate) fn parse(blob: &[u8]) -> Tree {
        let be32 = |o: usize| u32::from_be_bytes(blob[o..o + 4].try_into().unwrap()) as usize;
        assert_eq!(be32(0), 0xd00d_feed, "magic");
        assert_eq!(be32(4), blob.len(), "totalsize");
        let (structs, strings) = (be32(8), be32(12));
        let cstr = |o: usize| {
            let end = o + blob[o..].iter().position(|&b| b == 0).unwrap();
            String::from_utf8(blob[o..end].to_vec()).unwrap()
        };
        let mut tree = Tree::new();
        let mut path: Vec<String> = Vec::new();
        let mut off = structs;
        loop {
            let token = be32(off);
            off += 4;
            match token {
                1 => {
                    let name = cstr(off);
                    off += (name.len() + 4) & !3;
                    path.push(name);
                    tree.entry(path.join("/")).or_default();
                }
                2 => {
                    path.pop();
                }
                3 => {
                    let (len, name) = (be32(off), cstr(strings + be32(off + 4)));
                    off += 8;
                    tree.get_mut(&path.join("/")).unwrap().insert(name, blob[off..off + len].to_vec());
                    off += (len + 3) & !3;
                }
                4 => {}
                9 => break,
                t => panic!("bad token {t}"),
            }
        }
        // The root node's name is empty, so paths come out as "", "/chosen", "/cpus/cpu@0"…
        tree
    }

    pub(crate) fn cells(value: &[u8]) -> Vec<u32> {
        value.chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect()
    }

    pub(crate) fn sample() -> MachineDescription<'static> {
        MachineDescription {
            cpus: 18,
            memory: (layout::RAM_BASE, 1 << 30),
            cmdline: "console=ttyAMA0",
            initrd: Some((0x4800_0000, 0x4810_0000)),
            rng_seed: [7; 32],
        }
    }

    #[test]
    fn describes_the_machine() {
        let tree = parse(&build(&sample()).unwrap());
        let chosen = &tree["/chosen"];
        assert_eq!(chosen["bootargs"], b"console=ttyAMA0\0");
        assert_eq!(chosen["stdout-path"], b"/pl011@9000000\0");
        assert_eq!(cells(&chosen["linux,initrd-start"]), [0, 0x4800_0000]);
        assert_eq!(chosen["rng-seed"], [7; 32]);

        assert_eq!(cells(&tree["/memory@40000000"]["reg"]), [0, 0x4000_0000, 0, 0x4000_0000]);

        let cpus: Vec<&String> = tree.keys().filter(|k| k.starts_with("/cpus/cpu@")).collect();
        assert_eq!(cpus.len(), 18);
        assert_eq!(cells(&tree["/cpus/cpu@101"]["reg"]), [0x101], "vCPU 17 is cluster 1, core 1");
        assert_eq!(tree["/psci"]["method"], b"hvc\0");

        let gic = &tree["/intc@8000000"];
        assert_eq!(cells(&gic["reg"]), [0, 0x0800_0000, 0, 0x1_0000, 0, 0x080A_0000, 0, 18 * 0x2_0000]);
        assert_eq!(cells(&gic["phandle"]), [phandle::GIC]);

        let timer = cells(&tree["/timer"]["interrupts"]);
        assert_eq!(timer[6..9], [1, 11, 4], "virtual timer on PPI 11, level high");

        let uart = &tree["/pl011@9000000"];
        assert_eq!(cells(&uart["interrupts"]), [0, spi::UART, 4]);
        assert_eq!(uart["clock-names"], b"uartclk\0apb_pclk\0");
        assert!(tree.contains_key("/pl031@9010000"));
    }

    #[test]
    fn without_initrd() {
        let m = MachineDescription { initrd: None, cpus: 1, ..sample() };
        let tree = parse(&build(&m).unwrap());
        assert!(!tree["/chosen"].contains_key("linux,initrd-start"));
        assert_eq!(cells(&tree["/intc@8000000"]["reg"])[7], 0x2_0000);
    }
}
