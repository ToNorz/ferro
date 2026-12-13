//! [`VmSpec`]: what VM to build.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use crate::audio::SoundSpec;
use crate::clipboard::Clipboard;
use crate::devices::virtio::balloon::BalloonControl;
use crate::display::Screen;
use crate::fs::{FsSpec, MAX_TAG_LEN};
use crate::layout::{MAX_VCPUS, RAM_BASE, VIRTIO_MMIO_SLOTS};
use crate::net::NetSpec;
use crate::{Error, Result};

/// The smallest amount of RAM a VM can have.
pub const MIN_MEMORY_MIB: u64 = 64;
/// The most RAM a VM can have: guest physical addresses must fit in the 36 bits every
/// Apple Silicon Mac supports, and RAM starts at 1 GiB.
pub const MAX_MEMORY_MIB: u64 = ((1 << 36) - RAM_BASE) >> 20;

/// Everything needed to build a VM.
pub struct VmSpec {
    /// Number of vCPUs.
    pub cpus: usize,
    /// RAM in MiB.
    pub memory_mib: u64,
    /// What to boot: a Linux kernel, or firmware.
    pub boot: Boot,
    /// Disks, in the order the guest sees them: the first is `/dev/vda`.
    pub disks: Vec<DiskSpec>,
    /// NVMe disks, each its own controller on PCIe (what Windows drives without extra
    /// drivers).
    pub nvme: Vec<DiskSpec>,
    /// Where the serial console's output goes.
    pub console: ConsoleSpec,
    /// Whether to give the guest a virtio entropy source.
    pub entropy: bool,
    /// The guest's network card, if it has one.
    pub net: Option<NetSpec>,
    /// The guest's screen. With one, the guest gets a virtio GPU drawing on it and a virtio
    /// keyboard and tablet, fed through [`crate::VmHandle`].
    pub display: Option<Screen>,
    /// Shared folders: filesystems the guest mounts with `mount -t virtiofs <tag> <dir>`.
    pub filesystems: Vec<FsSpec>,
    /// With a display: give the guest its keyboard and tablet as USB devices on an XHCI
    /// controller (which firmware and Windows drive) rather than virtio-input.
    pub usb_input: bool,
    /// ISO images, each a read-only USB DVD drive on the XHCI controller (what Windows
    /// installs from, having no virtio drivers).
    pub usb_storage: Vec<PathBuf>,
    /// The guest's sound card (virtio-snd), if it has one.
    pub sound: Option<SoundSpec>,
    /// A clipboard shared with the guest's SPICE agent (`spice-vdagent`), over a
    /// virtio-console port.
    pub clipboard: Option<Arc<Clipboard>>,
    /// A memory balloon, through which the host can take memory back from the guest and the
    /// guest gives back memory it frees.
    pub balloon: Option<Arc<BalloonControl>>,
    /// Which GIC the guest gets.
    pub gic: GicKind,
    /// Give the vCPUs EL2, so the guest can run VMs of its own. The hypervisor must have
    /// been created with EL2 (`Hvf::with_el2`), and the VM gets the hypervisor's GIC
    /// whatever [`VmSpec::gic`] says.
    pub nested: bool,
}

/// The interrupt controller a VM gets. Both are a GICv3 at the same addresses, so the guest
/// can't tell them apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GicKind {
    /// The VMM's own (`devices::gic`), which works on every macOS Ferro supports.
    #[default]
    Emulated,
    /// The hypervisor's (Hypervisor.framework's, from macOS 15): its registers and the
    /// guest's waits for interrupts never leave the kernel. Nested virtualization needs it.
    Hypervisor,
}

/// A disk backed by a raw image file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskSpec {
    /// The image file. Its size, rounded down to 512-byte sectors, is the disk's size.
    pub path: PathBuf,
    /// Whether the guest is refused writes.
    pub read_only: bool,
}

/// What a VM boots.
pub enum Boot {
    /// A Linux kernel, booted directly with a device tree.
    Kernel(KernelSpec),
    /// UEFI firmware run from flash, which boots whatever the disks hold.
    Firmware(FirmwareSpec),
}

/// UEFI firmware: EDK2's `ArmVirtQemu` build, for QEMU's `virt` board, whose layout this
/// machine shares. It's run from the first flash bank and keeps its variables (boot
/// entries and settings) in the second.
pub struct FirmwareSpec {
    /// The firmware image, such as QEMU's `edk2-aarch64-code.fd`. At most 64 MiB.
    pub code: Vec<u8>,
    /// The file holding the firmware's variables. It's created if missing, and grown to
    /// 64 MiB of erased flash; start it from QEMU's `edk2-arm-vars.fd` or let it be blank.
    pub vars: PathBuf,
    /// The disks to boot from, in order: an installer ISO first, say, then the system disk.
    /// The firmware tries these before its other boot options, which it keeps.
    pub boot_order: Vec<BootDevice>,
    /// Describe the machine to the firmware and the OS with ACPI tables rather than a
    /// device tree. Windows needs them; Linux uses them if given.
    pub acpi: bool,
}

/// A disk to boot from, for [`FirmwareSpec::boot_order`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootDevice {
    /// A virtio disk, by index into [`VmSpec::disks`].
    Virtio(usize),
    /// An NVMe disk, by index into [`VmSpec::nvme`].
    Nvme(usize),
    /// A USB DVD drive, by index into [`VmSpec::usb_storage`].
    UsbDvd(usize),
}

/// A Linux kernel to boot directly.
pub struct KernelSpec {
    /// A raw ARM64 `Image` (not gzip-compressed, not an EFI zboot image).
    pub image: Vec<u8>,
    /// An initial ramdisk, if any.
    pub initrd: Option<Vec<u8>>,
    /// The kernel command line, such as `console=ttyAMA0 root=/dev/vda rw`.
    pub cmdline: String,
}

/// The serial console's output.
pub struct ConsoleSpec {
    pub(crate) output: Box<dyn Write + Send>,
}

impl ConsoleSpec {
    /// Send the console to `output`, such as a log file or standard output.
    pub fn new(output: impl Write + Send + 'static) -> ConsoleSpec {
        ConsoleSpec { output: Box::new(output) }
    }

    /// Throw the console's output away.
    pub fn discard() -> ConsoleSpec {
        ConsoleSpec::new(std::io::sink())
    }
}

impl std::fmt::Debug for ConsoleSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ConsoleSpec")
    }
}

impl VmSpec {
    /// The GIC the VM actually gets.
    pub(crate) fn gic_kind(&self) -> GicKind {
        if self.nested { GicKind::Hypervisor } else { self.gic }
    }

    /// How many USB HID devices come before the DVD drives on the XHCI controller's ports.
    pub(crate) fn usb_hid_count(&self) -> usize {
        if self.display.is_some() && self.usb_input { 2 } else { 0 }
    }

    /// Whether the machine has an XHCI controller.
    pub(crate) fn has_xhci(&self) -> bool {
        self.usb_hid_count() > 0 || !self.usb_storage.is_empty()
    }

    /// How many virtio-mmio slots the machine uses.
    pub(crate) fn virtio_count(&self) -> usize {
        self.disks.len()
            + self.entropy as usize
            + self.net.is_some() as usize
            + self.filesystems.len()
            + self.display.as_ref().map_or(0, |_| if self.usb_input { 1 } else { 3 })
            + self.sound.is_some() as usize
            + self.clipboard.is_some() as usize
            + self.balloon.is_some() as usize
    }

    /// Check the spec against the hypervisor's limits before building anything.
    pub(crate) fn validate(&self, max_vcpus: usize) -> Result<()> {
        let max_vcpus = max_vcpus.min(MAX_VCPUS);
        if self.cpus == 0 || self.cpus > max_vcpus {
            return Err(Error::Config(format!("{} vCPUs requested; this Mac allows 1 to {max_vcpus}", self.cpus)));
        }
        if !(MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&self.memory_mib) {
            return Err(Error::Config(format!(
                "{} MiB of memory requested; it must be {MIN_MEMORY_MIB} to {MAX_MEMORY_MIB} MiB",
                self.memory_mib
            )));
        }
        let devices = self.virtio_count();
        if devices > VIRTIO_MMIO_SLOTS {
            return Err(Error::Config(format!("{devices} virtio devices requested; at most {VIRTIO_MMIO_SLOTS} fit")));
        }
        if let Boot::Firmware(fw) = &self.boot
            && let Some(bad) = fw.boot_order.iter().find(|d| match d {
                BootDevice::Virtio(i) => *i >= self.disks.len(),
                BootDevice::Nvme(i) => *i >= self.nvme.len(),
                BootDevice::UsbDvd(i) => *i >= self.usb_storage.len(),
            })
        {
            return Err(Error::Config(format!("the boot order names {bad:?}, which the VM doesn't have")));
        }
        for fs in &self.filesystems {
            if fs.tag.is_empty() || fs.tag.len() > MAX_TAG_LEN {
                return Err(Error::Config(format!("virtio-fs tag {:?} must be 1 to {MAX_TAG_LEN} bytes", fs.tag)));
            }
        }
        if let Boot::Kernel(kernel) = &self.boot
            && kernel.cmdline.len() >= 4096
        {
            return Err(Error::Config("the kernel command line is longer than 4095 bytes".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::arch::aarch64::linux::tests::fake_image;

    pub(crate) fn spec(cpus: usize) -> VmSpec {
        VmSpec {
            cpus,
            memory_mib: 128,
            boot: Boot::Kernel(KernelSpec {
                image: fake_image(0, 1 << 20, 4096),
                initrd: None,
                cmdline: "console=ttyAMA0".into(),
            }),
            disks: Vec::new(),
            nvme: Vec::new(),
            console: ConsoleSpec::discard(),
            entropy: false,
            net: None,
            display: None,
            filesystems: Vec::new(),
            usb_input: false,
            usb_storage: Vec::new(),
            sound: None,
            clipboard: None,
            balloon: None,
            gic: GicKind::Emulated,
            nested: false,
        }
    }

    #[test]
    fn validates_limits() {
        assert!(spec(1).validate(8).is_ok());
        assert!(spec(0).validate(8).is_err());
        assert!(spec(9).validate(8).is_err());
        let mut s = spec(1);
        s.memory_mib = 16;
        assert!(s.validate(8).is_err());
        s.memory_mib = MAX_MEMORY_MIB + 1;
        assert!(s.validate(8).is_err());
        s.memory_mib = 1024;
        if let Boot::Kernel(k) = &mut s.boot {
            k.cmdline = "x".repeat(5000);
        }
        assert!(s.validate(8).is_err());
        let mut s = spec(1);
        s.disks = vec![DiskSpec { path: "disk.img".into(), read_only: false }; 32];
        assert!(s.validate(8).is_ok());
        s.entropy = true;
        assert!(s.validate(8).is_err(), "33 virtio devices");
        assert_eq!(MAX_MEMORY_MIB, 64 * 1024 - 1024);
    }
}
