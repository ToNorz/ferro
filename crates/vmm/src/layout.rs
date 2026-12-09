//! The guest physical memory map.
//!
//! Laid out like QEMU's `virt` board, so guest kernels need nothing special. The device tree
//! (`arch::aarch64::fdt`) describes exactly these addresses and interrupts to the guest.

/// Flash: two banks, firmware code then firmware variables, as on QEMU's virt board.
pub const FLASH_BASE: u64 = 0;
/// Size of each flash bank.
pub const FLASH_BANK_SIZE: u64 = 64 << 20;

/// GICv3 distributor.
pub const GIC_DIST_BASE: u64 = 0x0800_0000;
/// Size of the distributor's register frame.
pub const GIC_DIST_SIZE: u64 = 0x1_0000;
/// The first GICv3 redistributor. Each vCPU has one, [`GIC_REDIST_SIZE`] bytes apart.
pub const GIC_REDIST_BASE: u64 = 0x080A_0000;
/// One redistributor: an RD frame and an SGI frame of 64 KiB each.
pub const GIC_REDIST_SIZE: u64 = 0x2_0000;

/// PL011 serial port.
pub const UART_BASE: u64 = 0x0900_0000;
/// PL031 real-time clock.
pub const RTC_BASE: u64 = 0x0901_0000;
/// QEMU's firmware configuration interface, for firmware boot.
pub const FW_CFG_BASE: u64 = 0x0902_0000;
/// PL061 GPIO controller.
pub const GPIO_BASE: u64 = 0x0903_0000;
/// Size of each of the PrimeCell peripherals above.
pub const PRIMECELL_SIZE: u64 = 0x1000;

/// The first virtio-mmio slot.
pub const VIRTIO_MMIO_BASE: u64 = 0x0A00_0000;
/// Size of one virtio-mmio slot.
pub const VIRTIO_MMIO_SIZE: u64 = 0x200;
/// How many virtio-mmio slots there are.
pub const VIRTIO_MMIO_SLOTS: usize = 32;

/// PCIe: the 32-bit memory window for device BARs, the I/O port window, and ECAM
/// configuration space for buses 0 to 15. QEMU's virt board's low PCIe regions.
pub const PCIE_MMIO_BASE: u64 = 0x1000_0000;
/// Size of the PCIe memory window.
pub const PCIE_MMIO_SIZE: u64 = 0x2eff_0000;
/// The PCIe I/O port window.
pub const PCIE_PIO_BASE: u64 = 0x3eff_0000;
/// Size of the I/O port window.
pub const PCIE_PIO_SIZE: u64 = 0x1_0000;
/// ECAM configuration space.
pub const PCIE_ECAM_BASE: u64 = 0x3f00_0000;
/// Size of ECAM: 1 MiB per bus.
pub const PCIE_ECAM_SIZE: u64 = 0x100_0000;
/// The buses ECAM covers.
pub const PCIE_BUSES: u32 = (PCIE_ECAM_SIZE >> 20) as u32;

/// Guest RAM starts here.
pub const RAM_BASE: u64 = 0x4000_0000;

/// The most vCPUs a VM can have: enough redistributors fit below the PL011, and the
/// device tree's CPU numbering stays simple.
pub const MAX_VCPUS: usize = 64;

/// Shared peripheral interrupt numbers, counted from the first SPI (GIC interrupt ID 32),
/// as the device tree writes them.
pub mod spi {
    /// PL011 serial port.
    pub const UART: u32 = 1;
    /// PL031 real-time clock.
    pub const RTC: u32 = 2;
    /// PCI INTA to INTD.
    pub const PCI_INTX: u32 = 3;
    /// PL061 GPIO controller.
    pub const GPIO: u32 = 7;
    /// The first virtio-mmio slot; slot `n` uses `VIRTIO_MMIO_BASE + n`.
    pub const VIRTIO_MMIO_BASE: u32 = 16;
    /// How many SPIs the GIC implements.
    pub const COUNT: u32 = 64;
}

/// The GIC interrupt ID of a shared peripheral interrupt.
pub const fn spi_intid(spi: u32) -> u32 {
    32 + spi
}

/// Guest physical address of virtio-mmio slot `slot`.
pub const fn virtio_mmio_base(slot: usize) -> u64 {
    VIRTIO_MMIO_BASE + slot as u64 * VIRTIO_MMIO_SIZE
}

// The map is checked when the crate compiles: regions don't overlap and interrupts fit.
const _: () = {
    assert!(FLASH_BASE + 2 * FLASH_BANK_SIZE <= GIC_DIST_BASE);
    assert!(GIC_DIST_BASE + GIC_DIST_SIZE <= GIC_REDIST_BASE);
    assert!(GIC_REDIST_BASE + MAX_VCPUS as u64 * GIC_REDIST_SIZE <= UART_BASE);
    assert!(UART_BASE + PRIMECELL_SIZE <= RTC_BASE && RTC_BASE + PRIMECELL_SIZE <= FW_CFG_BASE);
    assert!(FW_CFG_BASE + 0x18 <= GPIO_BASE);
    assert!(GPIO_BASE + PRIMECELL_SIZE <= VIRTIO_MMIO_BASE);
    assert!(VIRTIO_MMIO_BASE + VIRTIO_MMIO_SLOTS as u64 * VIRTIO_MMIO_SIZE <= PCIE_MMIO_BASE);
    assert!(PCIE_MMIO_BASE + PCIE_MMIO_SIZE <= PCIE_PIO_BASE && PCIE_PIO_BASE + PCIE_PIO_SIZE <= PCIE_ECAM_BASE);
    assert!(PCIE_ECAM_BASE + PCIE_ECAM_SIZE <= RAM_BASE);
    assert!(spi::UART < spi::RTC && spi::RTC < spi::PCI_INTX && spi::PCI_INTX + 4 <= spi::GPIO);
    assert!(spi::GPIO < spi::VIRTIO_MMIO_BASE);
    assert!(spi::VIRTIO_MMIO_BASE + VIRTIO_MMIO_SLOTS as u32 <= spi::COUNT);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_interrupt_ids() {
        assert_eq!(virtio_mmio_base(1), VIRTIO_MMIO_BASE + 0x200);
        assert_eq!(spi_intid(spi::UART), 33);
    }
}
