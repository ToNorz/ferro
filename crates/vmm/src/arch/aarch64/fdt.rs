//! The flattened device tree (FDT) that tells the guest what hardware it has.
//!
//! ARM64 Linux discovers devices from the device tree rather than probing for them, so this
//! must describe exactly the machine in `layout.rs`: RAM, vCPUs, the GIC, the timer, PSCI,
//! and each device's registers and interrupt. The `/chosen` node carries the kernel command
//! line, the initrd's location and a random seed.

use vm_fdt::{FdtWriter, FdtWriterNode};

use super::sysreg::mpidr_affinity;
use super::timer;
use crate::Result;
use crate::layout::{self, spi};

/// Phandles: how nodes refer to each other.
mod phandle {
    pub const GIC: u32 = 1;
    pub const CLOCK: u32 = 2;
    pub const GPIO: u32 = 3;
}

/// Device tree interrupt specifier flags (`#interrupt-cells = 3`: type, number, flags).
mod irq {
    pub const TYPE_SPI: u32 = 0;
    pub const TYPE_PPI: u32 = 1;
    pub const LEVEL_HIGH: u32 = 4;
}

/// The Linux input event code of the power button (`KEY_POWER`).
const KEY_POWER: u32 = 116;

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
    /// How many virtio-mmio slots are in use, from slot 0 up.
    pub virtio_slots: usize,
    /// Whether the machine has flash (for firmware boot).
    pub flash: bool,
    /// Whether the serial port is the default console (`/chosen/stdout-path`). Leave it out
    /// for VMs with a screen: Linux then makes the screen its console, which a desktop
    /// distribution's boot splash (Plymouth) needs, rather than showing boot messages.
    pub serial_console: bool,
    /// Whether the vCPUs have EL2 (nested virtualization): PSCI is then called with SMC
    /// (a guest at EL2 can't make an HVC to the VMM: it would go to its own vectors), and
    /// the GIC lists its maintenance interrupt.
    pub nested: bool,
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
    if m.flash {
        flash(&mut fdt)?;
        fw_cfg(&mut fdt)?;
    }
    cpus(&mut fdt, m.cpus)?;
    psci(&mut fdt, m.nested)?;
    gic(&mut fdt, m.cpus, m.nested)?;
    timer(&mut fdt)?;
    clock(&mut fdt)?;
    primecell(&mut fdt, "pl011", layout::UART_BASE, spi::UART, &["uartclk", "apb_pclk"])?;
    primecell(&mut fdt, "pl031", layout::RTC_BASE, spi::RTC, &["apb_pclk"])?;
    gpio(&mut fdt)?;
    power_button(&mut fdt)?;
    pcie(&mut fdt)?;
    for slot in 0..m.virtio_slots {
        virtio_mmio(&mut fdt, slot)?;
    }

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
    if !m.cmdline.is_empty() {
        fdt.property_string("bootargs", m.cmdline)?;
    }
    if m.serial_console {
        fdt.property_string("stdout-path", &uart_path())?;
    }
    if let Some((start, end)) = m.initrd {
        fdt.property_u64("linux,initrd-start", start)?;
        fdt.property_u64("linux,initrd-end", end)?;
    }
    fdt.property("rng-seed", &m.rng_seed)?;
    fdt.property_u64("kaslr-seed", u64::from_le_bytes(m.rng_seed[..8].try_into().expect("8 bytes")))?;
    Ok(fdt.end_node(node)?)
}

/// Both flash banks as one CFI flash device, as QEMU describes them.
fn flash(fdt: &mut FdtWriter) -> Result<()> {
    let base = layout::FLASH_BASE;
    let node = fdt.begin_node(&format!("flash@{base:x}"))?;
    fdt.property_string("compatible", "cfi-flash")?;
    let size = layout::FLASH_BANK_SIZE;
    fdt.property_array_u64("reg", &[base, size, base + size, size])?;
    fdt.property_u32("bank-width", 4)?;
    Ok(fdt.end_node(node)?)
}

/// QEMU's firmware configuration interface.
fn fw_cfg(fdt: &mut FdtWriter) -> Result<()> {
    let base = layout::FW_CFG_BASE;
    let node = fdt.begin_node(&format!("fw-cfg@{base:x}"))?;
    fdt.property_string("compatible", "qemu,fw-cfg-mmio")?;
    fdt.property_array_u64("reg", &[base, crate::devices::fw_cfg::SIZE])?;
    fdt.property_null("dma-coherent")?;
    Ok(fdt.end_node(node)?)
}

/// The PCIe host bridge, as QEMU's virt board describes its low regions.
fn pcie(fdt: &mut FdtWriter) -> Result<()> {
    let node = fdt.begin_node(&format!("pcie@{:x}", layout::PCIE_MMIO_BASE))?;
    fdt.property_string("compatible", "pci-host-ecam-generic")?;
    fdt.property_string("device_type", "pci")?;
    fdt.property_array_u64("reg", &[layout::PCIE_ECAM_BASE, layout::PCIE_ECAM_SIZE])?;
    fdt.property_array_u32("bus-range", &[0, layout::PCIE_BUSES - 1])?;
    fdt.property_u32("#address-cells", 3)?;
    fdt.property_u32("#size-cells", 2)?;
    fdt.property_u32("linux,pci-domain", 0)?;
    fdt.property_null("dma-coherent")?;
    // (PCI address: space, high, low) (CPU address: high, low) (size: high, low)
    let (io, mem32) = (0x0100_0000u32, 0x0200_0000u32);
    let hi = |v: u64| (v >> 32) as u32;
    let lo = |v: u64| v as u32;
    let (pio, pio_size) = (layout::PCIE_PIO_BASE, layout::PCIE_PIO_SIZE);
    let (mmio, mmio_size) = (layout::PCIE_MMIO_BASE, layout::PCIE_MMIO_SIZE);
    fdt.property_array_u32(
        "ranges",
        &[
            io,
            0,
            0,
            hi(pio),
            lo(pio),
            hi(pio_size),
            lo(pio_size),
            mem32,
            hi(mmio),
            lo(mmio),
            hi(mmio),
            lo(mmio),
            hi(mmio_size),
            lo(mmio_size),
        ],
    )?;
    // INTx: four slots' four pins, swizzled onto four SPIs.
    fdt.property_u32("#interrupt-cells", 1)?;
    fdt.property_array_u32("interrupt-map-mask", &[0x1800, 0, 0, 7])?;
    let mut map = Vec::new();
    for slot in 0..4u32 {
        for pin in 1..=4u32 {
            let spi = spi::PCI_INTX + (slot + pin - 1) % 4;
            // Child address and pin; the GIC (two address cells) and its SPI.
            map.extend_from_slice(&[slot << 11, 0, 0, pin, phandle::GIC, 0, 0, irq::TYPE_SPI, spi, irq::LEVEL_HIGH]);
        }
    }
    fdt.property_array_u32("interrupt-map", &map)?;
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

fn psci(fdt: &mut FdtWriter, nested: bool) -> Result<()> {
    let node = fdt.begin_node("psci")?;
    fdt.property_string_list("compatible", vec!["arm,psci-1.0".into(), "arm,psci-0.2".into()])?;
    fdt.property_string("method", if nested { "smc" } else { "hvc" })?;
    Ok(fdt.end_node(node)?)
}

fn gic(fdt: &mut FdtWriter, cpus: usize, nested: bool) -> Result<()> {
    let node = fdt.begin_node(&format!("intc@{:x}", layout::GIC_DIST_BASE))?;
    fdt.property_string("compatible", "arm,gic-v3")?;
    fdt.property_null("interrupt-controller")?;
    fdt.property_u32("#interrupt-cells", 3)?;
    // Address cells for interrupt-map entries that point here (PCI's).
    fdt.property_u32("#address-cells", 2)?;
    fdt.property_u32("#size-cells", 2)?;
    let redist_size = cpus as u64 * layout::GIC_REDIST_SIZE;
    fdt.property_array_u64(
        "reg",
        &[layout::GIC_DIST_BASE, layout::GIC_DIST_SIZE, layout::GIC_REDIST_BASE, redist_size],
    )?;
    if nested {
        fdt.property_array_u32("interrupts", &[irq::TYPE_PPI, timer::GIC_MAINTENANCE_PPI, irq::LEVEL_HIGH])?;
    }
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
    let node = begin_primecell(fdt, name, base, spi, clocks)?;
    Ok(fdt.end_node(node)?)
}

/// A PrimeCell's node, left open for more properties.
fn begin_primecell(fdt: &mut FdtWriter, name: &str, base: u64, spi: u32, clocks: &[&str]) -> Result<FdtWriterNode> {
    let node = fdt.begin_node(&format!("{name}@{base:x}"))?;
    fdt.property_string_list("compatible", vec![format!("arm,{name}"), "arm,primecell".into()])?;
    fdt.property_array_u64("reg", &[base, layout::PRIMECELL_SIZE])?;
    fdt.property_array_u32("interrupts", &[irq::TYPE_SPI, spi, irq::LEVEL_HIGH])?;
    fdt.property_array_u32("clocks", &vec![phandle::CLOCK; clocks.len()])?;
    fdt.property_string_list("clock-names", clocks.iter().map(|c| c.to_string()).collect())?;
    Ok(node)
}

/// The PL061 GPIO controller.
fn gpio(fdt: &mut FdtWriter) -> Result<()> {
    let node = begin_primecell(fdt, "pl061", layout::GPIO_BASE, spi::GPIO, &["apb_pclk"])?;
    fdt.property_null("gpio-controller")?;
    fdt.property_u32("#gpio-cells", 2)?;
    fdt.property_phandle(phandle::GPIO)?;
    Ok(fdt.end_node(node)?)
}

/// A power button on the PL061, which Linux's `gpio-keys` driver turns into `KEY_POWER`.
fn power_button(fdt: &mut FdtWriter) -> Result<()> {
    let keys = fdt.begin_node("gpio-keys")?;
    fdt.property_string("compatible", "gpio-keys")?;
    let key = fdt.begin_node("poweroff")?;
    fdt.property_string("label", "GPIO Key Poweroff")?;
    fdt.property_u32("linux,code", KEY_POWER)?;
    // Active high: pressed while the pin is high.
    fdt.property_array_u32("gpios", &[phandle::GPIO, crate::devices::pl061::POWER_BUTTON_PIN as u32, 0])?;
    fdt.end_node(key)?;
    Ok(fdt.end_node(keys)?)
}

/// A virtio-mmio transport.
fn virtio_mmio(fdt: &mut FdtWriter, slot: usize) -> Result<()> {
    let base = layout::virtio_mmio_base(slot);
    let node = fdt.begin_node(&format!("virtio_mmio@{base:x}"))?;
    fdt.property_string("compatible", "virtio,mmio")?;
    fdt.property_array_u64("reg", &[base, layout::VIRTIO_MMIO_SIZE])?;
    let spi = spi::VIRTIO_MMIO_BASE + slot as u32;
    fdt.property_array_u32("interrupts", &[irq::TYPE_SPI, spi, irq::LEVEL_HIGH])?;
    fdt.property_null("dma-coherent")?;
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
            virtio_slots: 2,
            flash: false,
            serial_console: true,
            nested: false,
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

        let gpio = &tree["/pl061@9030000"];
        assert_eq!(cells(&gpio["interrupts"]), [0, spi::GPIO, 4]);
        assert!(gpio.contains_key("gpio-controller"));
        let key = &tree["/gpio-keys/poweroff"];
        assert_eq!(cells(&key["gpios"]), [phandle::GPIO, 3, 0]);
        assert_eq!(cells(&key["linux,code"]), [116]);

        let virtio: Vec<&String> = tree.keys().filter(|k| k.starts_with("/virtio_mmio@")).collect();
        assert_eq!(virtio, ["/virtio_mmio@a000000", "/virtio_mmio@a000200"]);
        assert_eq!(cells(&tree["/virtio_mmio@a000200"]["interrupts"]), [0, spi::VIRTIO_MMIO_BASE + 1, 4]);
    }

    #[test]
    fn without_initrd() {
        let m = MachineDescription { initrd: None, cpus: 1, ..sample() };
        let tree = parse(&build(&m).unwrap());
        assert!(!tree["/chosen"].contains_key("linux,initrd-start"));
        assert_eq!(cells(&tree["/intc@8000000"]["reg"])[7], 0x2_0000);
    }

    #[test]
    fn nested_machines_call_psci_with_smc_and_list_the_maintenance_interrupt() {
        let tree = parse(&build(&sample()).unwrap());
        assert!(!tree["/intc@8000000"].contains_key("interrupts"));
        let mut m = sample();
        m.nested = true;
        let tree = parse(&build(&m).unwrap());
        assert_eq!(tree["/psci"]["method"], b"smc\0");
        assert_eq!(cells(&tree["/intc@8000000"]["interrupts"]), [1, 9, 4], "PPI 9 (ID 25), level high");
    }

    #[test]
    fn screens_are_the_console_when_the_vm_has_one() {
        let mut m = sample();
        m.serial_console = false;
        let tree = parse(&build(&m).unwrap());
        assert!(!tree["/chosen"].contains_key("stdout-path"));
    }
}
