//! Translates a [`VmConfig`] into a Virtualization.framework machine configuration.

use std::fs;
use std::os::fd::{IntoRawFd, RawFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSData, NSDictionary, NSFileHandle, NSString};
use objc2_virtualization::*;

use crate::bundle::Bundle;
use crate::config::{GuestOs, NetworkMode, VmConfig};
use crate::network::{AppleRelay, Endpoint};
use crate::util::{file_url, ns_error, ns_str};

/// virtiofs tag Linux guests mount shared folders from: `mount -t virtiofs ferro /mnt/ferro`.
pub const LINUX_SHARE_TAG: &str = "ferro";
/// virtiofs tag for Rosetta: `mount -t virtiofs rosetta /mnt/rosetta`.
pub const ROSETTA_TAG: &str = "rosetta";

pub enum Console {
    /// Write the guest's serial console to `console.log` in the bundle.
    LogFile,
    /// Read guest input from `read_fd` and write guest output to our stdout.
    Stdio { read_fd: RawFd },
}

pub struct BuildOptions {
    pub console: Console,
    /// Overrides the ISO stored in the config for this boot only.
    pub iso: Option<PathBuf>,
}

pub fn host_cpu_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

pub fn host_memory_bytes() -> u64 {
    let mut mem: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let name = c"hw.memsize";
    unsafe { libc::sysctlbyname(name.as_ptr(), (&raw mut mem).cast(), &mut len, std::ptr::null_mut(), 0) };
    mem
}

pub struct Machine {
    pub config: Retained<VZVirtualMachineConfiguration>,
    _relay: Option<AppleRelay>,
}

pub fn build(bundle: &Bundle, opts: &BuildOptions) -> Result<Machine> {
    let cfg = &bundle.config;
    check_resources(cfg)?;

    unsafe {
        let vm = VZVirtualMachineConfiguration::new();
        vm.setCPUCount(cfg.cpus);
        vm.setMemorySize(cfg.memory_mib * 1024 * 1024);

        match cfg.os {
            GuestOs::Linux | GuestOs::Windows => configure_generic(&vm, bundle, opts)?,
            GuestOs::Macos => configure_macos(&vm, bundle)?,
        }

        // Storage: the main disk, plus an optional installer ISO as a USB stick.
        let mut storage: Vec<Retained<VZStorageDeviceConfiguration>> = Vec::new();
        let disk = bundle.disk_path();
        if !disk.exists() {
            bail!("disk image {} is missing", disk.display());
        }
        let attachment =
            VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_cachingMode_synchronizationMode_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &file_url(&disk),
                false,
                // Cached mode avoids filesystem corruption seen with Linux guests in Automatic mode.
                VZDiskImageCachingMode::Cached,
                VZDiskImageSynchronizationMode::Full,
            )
            .map_err(|e| ns_error(&e).context(format!("attaching {}", disk.display())))?;
        if cfg.os == GuestOs::Windows {
            // Windows has no virtio-blk driver until virtio-win is installed, but it has
            // a built-in NVMe driver, so setup can see the disk without extra drivers.
            let nvme = VZNVMExpressControllerDeviceConfiguration::initWithAttachment(
                VZNVMExpressControllerDeviceConfiguration::alloc(),
                &attachment,
            );
            storage.push(Retained::into_super(nvme));
        } else {
            let block = VZVirtioBlockDeviceConfiguration::initWithAttachment(
                VZVirtioBlockDeviceConfiguration::alloc(),
                &attachment,
            );
            storage.push(Retained::into_super(block));
        }

        // Removable media, as USB drives: the installer, extra drivers and, for Windows
        // installs, the setup helper disk (see windows.rs).
        for (path, read_only) in bundle.removable_media(opts.iso.as_ref())? {
            let attachment = VZDiskImageStorageDeviceAttachment::initWithURL_readOnly_error(
                VZDiskImageStorageDeviceAttachment::alloc(),
                &file_url(&path),
                read_only,
            )
            .map_err(|e| ns_error(&e).context(format!("attaching {}", path.display())))?;
            let usb = VZUSBMassStorageDeviceConfiguration::initWithAttachment(
                VZUSBMassStorageDeviceConfiguration::alloc(),
                &attachment,
            );
            storage.push(Retained::into_super(usb));
        }
        vm.setStorageDevices(&NSArray::from_retained_slice(&storage));

        // Networking.
        let mut relay = None;
        if cfg.network != NetworkMode::None {
            let net = VZVirtioNetworkDeviceConfiguration::new();
            if cfg.network == NetworkMode::Nat {
                net.setAttachment(Some(&VZNATNetworkDeviceAttachment::new()));
            } else {
                let (guest, link) = AppleRelay::new(Endpoint::for_vm(cfg)?.connect()?)?;
                relay = Some(link);
                let handle = NSFileHandle::initWithFileDescriptor_closeOnDealloc(
                    NSFileHandle::alloc(),
                    guest.into_raw_fd(),
                    true,
                );
                let attachment = VZFileHandleNetworkDeviceAttachment::initWithFileHandle(
                    VZFileHandleNetworkDeviceAttachment::alloc(),
                    &handle,
                );
                net.setAttachment(Some(&attachment));
            }
            if let Some(mac) = &cfg.mac_address {
                let addr = VZMACAddress::initWithString(VZMACAddress::alloc(), &ns_str(mac))
                    .ok_or_else(|| anyhow!("invalid MAC address {mac:?} in config"))?;
                net.setMACAddress(&addr);
            }
            vm.setNetworkDevices(&NSArray::from_retained_slice(&[Retained::into_super(net)]));
        }

        // Serial console.
        let serial = VZVirtioConsoleDeviceSerialPortConfiguration::new();
        let serial_attachment: Retained<VZSerialPortAttachment> = match opts.console {
            Console::LogFile => {
                let a = VZFileSerialPortAttachment::initWithURL_append_error(
                    VZFileSerialPortAttachment::alloc(),
                    &file_url(&bundle.console_log_path()),
                    false,
                )
                .map_err(|e| ns_error(&e).context("opening console log"))?;
                Retained::into_super(a)
            }
            Console::Stdio { read_fd } => {
                let read = NSFileHandle::initWithFileDescriptor(NSFileHandle::alloc(), read_fd);
                let write = NSFileHandle::fileHandleWithStandardOutput();
                Retained::into_super(
                    VZFileHandleSerialPortAttachment::initWithFileHandleForReading_fileHandleForWriting(
                        VZFileHandleSerialPortAttachment::alloc(),
                        Some(&read),
                        Some(&write),
                    ),
                )
            }
        };
        serial.setAttachment(Some(&serial_attachment));
        vm.setSerialPorts(&NSArray::from_retained_slice(&[Retained::into_super(serial)]));

        // Shared folders (virtiofs) and Rosetta.
        let mut dir_devices: Vec<Retained<VZDirectorySharingDeviceConfiguration>> = Vec::new();
        if !cfg.shared_folders.is_empty() {
            let mut keys: Vec<Retained<NSString>> = Vec::new();
            let mut values: Vec<Retained<VZSharedDirectory>> = Vec::new();
            for share in &cfg.shared_folders {
                if !share.path.is_dir() {
                    eprintln!("warning: shared folder {} does not exist; skipping", share.path.display());
                    continue;
                }
                keys.push(ns_str(&share.name));
                values.push(VZSharedDirectory::initWithURL_readOnly(
                    VZSharedDirectory::alloc(),
                    &file_url(&share.path),
                    share.read_only,
                ));
            }
            if !keys.is_empty() {
                let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
                let dict = NSDictionary::from_retained_objects(&key_refs, &values);
                let share = VZMultipleDirectoryShare::initWithDirectories(VZMultipleDirectoryShare::alloc(), &dict);
                let tag = match cfg.os {
                    // macOS guests auto-mount this tag at /Volumes/My Shared Files.
                    GuestOs::Macos => VZVirtioFileSystemDeviceConfiguration::macOSGuestAutomountTag(),
                    // Windows guests read it through virtio-win's VirtIO-FS service.
                    GuestOs::Linux | GuestOs::Windows => ns_str(LINUX_SHARE_TAG),
                };
                let fs_dev = VZVirtioFileSystemDeviceConfiguration::initWithTag(
                    VZVirtioFileSystemDeviceConfiguration::alloc(),
                    &tag,
                );
                fs_dev.setShare(Some(&share));
                dir_devices.push(Retained::into_super(fs_dev));
            }
        }
        if cfg.rosetta && cfg.os == GuestOs::Linux {
            match VZLinuxRosettaDirectoryShare::availability() {
                VZLinuxRosettaAvailability::Installed => {}
                VZLinuxRosettaAvailability::NotInstalled => {
                    bail!("Rosetta isn't installed on this Mac yet; start the VM from Ferro, which installs it")
                }
                _ => bail!("Rosetta for Linux is not supported on this Mac"),
            }
            let share = VZLinuxRosettaDirectoryShare::initWithError(VZLinuxRosettaDirectoryShare::alloc())
                .map_err(|e| ns_error(&e).context("setting up Rosetta"))?;
            let fs_dev = VZVirtioFileSystemDeviceConfiguration::initWithTag(
                VZVirtioFileSystemDeviceConfiguration::alloc(),
                &ns_str(ROSETTA_TAG),
            );
            fs_dev.setShare(Some(&share));
            dir_devices.push(Retained::into_super(fs_dev));
        }
        vm.setDirectorySharingDevices(&NSArray::from_retained_slice(&dir_devices));

        // Clipboard sharing through the SPICE agent protocol.
        if cfg.clipboard && cfg.os == GuestOs::Linux {
            let console = VZVirtioConsoleDeviceConfiguration::new();
            let port = VZVirtioConsolePortConfiguration::new();
            port.setName(Some(&VZSpiceAgentPortAttachment::spiceAgentPortName()));
            let spice = VZSpiceAgentPortAttachment::new();
            spice.setSharesClipboard(true);
            port.setAttachment(Some(&spice));
            console.ports().setObject_atIndexedSubscript(Some(&port), 0);
            vm.setConsoleDevices(&NSArray::from_retained_slice(&[Retained::into_super(console)]));
        }

        // Audio.
        if cfg.audio {
            let sound = VZVirtioSoundDeviceConfiguration::new();
            let mut streams: Vec<Retained<VZVirtioSoundDeviceStreamConfiguration>> = Vec::new();
            let out = VZVirtioSoundDeviceOutputStreamConfiguration::new();
            out.setSink(Some(&VZHostAudioOutputStreamSink::new()));
            streams.push(Retained::into_super(out));
            if cfg.microphone {
                let input = VZVirtioSoundDeviceInputStreamConfiguration::new();
                input.setSource(Some(&VZHostAudioInputStreamSource::new()));
                streams.push(Retained::into_super(input));
            }
            sound.setStreams(&NSArray::from_retained_slice(&streams));
            vm.setAudioDevices(&NSArray::from_retained_slice(&[Retained::into_super(sound)]));
        }

        vm.setEntropyDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioEntropyDeviceConfiguration::new(),
        )]));
        vm.setMemoryBalloonDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioTraditionalMemoryBalloonDeviceConfiguration::new(),
        )]));
        vm.setSocketDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZVirtioSocketDeviceConfiguration::new(),
        )]));

        vm.validateWithError().map_err(|e| ns_error(&e).context("invalid VM configuration"))?;
        Ok(Machine { config: vm, _relay: relay })
    }
}

fn check_resources(cfg: &VmConfig) -> Result<()> {
    let (min_cpu, max_cpu, min_mem, max_mem) = unsafe {
        (
            VZVirtualMachineConfiguration::minimumAllowedCPUCount(),
            VZVirtualMachineConfiguration::maximumAllowedCPUCount(),
            VZVirtualMachineConfiguration::minimumAllowedMemorySize(),
            VZVirtualMachineConfiguration::maximumAllowedMemorySize(),
        )
    };
    if cfg.cpus < min_cpu || cfg.cpus > max_cpu {
        bail!("CPU count {} is outside the allowed range {min_cpu}..={max_cpu}", cfg.cpus);
    }
    let mem = cfg.memory_mib * 1024 * 1024;
    if mem < min_mem || mem > max_mem {
        bail!("memory {} MiB is outside the allowed range {}..={} MiB", cfg.memory_mib, min_mem >> 20, max_mem >> 20);
    }
    Ok(())
}

/// Linux and Windows: a generic ARM64 machine with UEFI firmware.
unsafe fn configure_generic(vm: &VZVirtualMachineConfiguration, bundle: &Bundle, _opts: &BuildOptions) -> Result<()> {
    let cfg = &bundle.config;
    unsafe {
        let platform = VZGenericPlatformConfiguration::new();
        let id = load_or_create_generic_id(&bundle.machine_id_path())?;
        platform.setMachineIdentifier(&id);
        if cfg.nested_virtualization {
            if !VZGenericPlatformConfiguration::isNestedVirtualizationSupported() {
                bail!("nested virtualization needs an M3 or newer Mac");
            }
            platform.setNestedVirtualizationEnabled(true);
        }
        vm.setPlatform(&platform);

        if let Some(kb) = cfg.kernel_boot.as_ref().filter(|_| cfg.os == GuestOs::Linux) {
            let kernel = crate::kernel::prepare(&kb.kernel, &bundle.path.join("kernel.unpacked"))?;
            let loader = VZLinuxBootLoader::initWithKernelURL(VZLinuxBootLoader::alloc(), &file_url(&kernel));
            if let Some(initrd) = &kb.initrd {
                loader.setInitialRamdiskURL(Some(&file_url(initrd)));
            }
            loader.setCommandLine(&ns_str(&kb.cmdline));
            vm.setBootLoader(Some(&loader));
        } else {
            let loader = VZEFIBootLoader::new();
            let vars_path = bundle.efi_vars_path();
            let store = if vars_path.exists() {
                VZEFIVariableStore::initWithURL(VZEFIVariableStore::alloc(), &file_url(&vars_path))
            } else {
                VZEFIVariableStore::initCreatingVariableStoreAtURL_options_error(
                    VZEFIVariableStore::alloc(),
                    &file_url(&vars_path),
                    VZEFIVariableStoreInitializationOptions::empty(),
                )
                .map_err(|e| ns_error(&e).context("creating EFI variable store"))?
            };
            loader.setVariableStore(Some(&store));
            vm.setBootLoader(Some(&loader));
        }

        let gpu = VZVirtioGraphicsDeviceConfiguration::new();
        let scanout = VZVirtioGraphicsScanoutConfiguration::initWithWidthInPixels_heightInPixels(
            VZVirtioGraphicsScanoutConfiguration::alloc(),
            cfg.display.width as isize,
            cfg.display.height as isize,
        );
        gpu.setScanouts(&NSArray::from_retained_slice(&[scanout]));
        vm.setGraphicsDevices(&NSArray::from_retained_slice(&[Retained::into_super(gpu)]));

        vm.setKeyboards(&NSArray::from_retained_slice(&[Retained::into_super(VZUSBKeyboardConfiguration::new())]));
        vm.setPointingDevices(&NSArray::from_retained_slice(&[Retained::into_super(
            VZUSBScreenCoordinatePointingDeviceConfiguration::new(),
        )]));
    }
    Ok(())
}

unsafe fn configure_macos(vm: &VZVirtualMachineConfiguration, bundle: &Bundle) -> Result<()> {
    let cfg = &bundle.config;
    unsafe {
        let platform = VZMacPlatformConfiguration::new();
        let hw_data = fs::read(bundle.hardware_model_path())
            .context("reading hardware model (was the macOS install completed?)")?;
        let hw =
            VZMacHardwareModel::initWithDataRepresentation(VZMacHardwareModel::alloc(), &NSData::with_bytes(&hw_data))
                .ok_or_else(|| anyhow!("corrupt hardware-model.bin"))?;
        if !hw.isSupported() {
            bail!("this Mac can't run the macOS version installed in {:?}", cfg.name);
        }
        platform.setHardwareModel(&hw);

        let id_data = fs::read(bundle.machine_id_path()).context("reading machine identifier")?;
        let id = VZMacMachineIdentifier::initWithDataRepresentation(
            VZMacMachineIdentifier::alloc(),
            &NSData::with_bytes(&id_data),
        )
        .ok_or_else(|| anyhow!("corrupt machine-id.bin"))?;
        platform.setMachineIdentifier(&id);

        let aux =
            VZMacAuxiliaryStorage::initWithURL(VZMacAuxiliaryStorage::alloc(), &file_url(&bundle.aux_storage_path()));
        platform.setAuxiliaryStorage(Some(&aux));
        vm.setPlatform(&platform);
        vm.setBootLoader(Some(&VZMacOSBootLoader::new()));

        let gpu = VZMacGraphicsDeviceConfiguration::new();
        let display = VZMacGraphicsDisplayConfiguration::initWithWidthInPixels_heightInPixels_pixelsPerInch(
            VZMacGraphicsDisplayConfiguration::alloc(),
            cfg.display.width as isize,
            cfg.display.height as isize,
            cfg.display.ppi as isize,
        );
        gpu.setDisplays(&NSArray::from_retained_slice(&[display]));
        vm.setGraphicsDevices(&NSArray::from_retained_slice(&[Retained::into_super(gpu)]));

        vm.setKeyboards(&NSArray::from_retained_slice(&[Retained::into_super(VZMacKeyboardConfiguration::new())]));
        vm.setPointingDevices(&NSArray::from_retained_slice(&[
            Retained::into_super(VZMacTrackpadConfiguration::new()),
            Retained::into_super(VZUSBScreenCoordinatePointingDeviceConfiguration::new()),
        ]));
    }
    Ok(())
}

fn load_or_create_generic_id(path: &Path) -> Result<Retained<VZGenericMachineIdentifier>> {
    unsafe {
        if let Ok(data) = fs::read(path) {
            if let Some(id) = VZGenericMachineIdentifier::initWithDataRepresentation(
                VZGenericMachineIdentifier::alloc(),
                &NSData::with_bytes(&data),
            ) {
                return Ok(id);
            }
            eprintln!("warning: {} is corrupt; generating a new machine identifier", path.display());
        }
        let id = VZGenericMachineIdentifier::new();
        fs::write(path, id.dataRepresentation().to_vec())?;
        Ok(id)
    }
}

/// A fresh locally-administered MAC address, e.g. for new or cloned VMs.
pub fn random_mac() -> String {
    unsafe { VZMACAddress::randomLocallyAdministeredAddress().string().to_string() }
}

/// Write a brand-new machine identifier, used when cloning so clones don't collide.
pub fn regenerate_machine_id(bundle: &Bundle) -> Result<()> {
    let data = unsafe {
        match bundle.config.os {
            GuestOs::Linux | GuestOs::Windows => VZGenericMachineIdentifier::new().dataRepresentation(),
            GuestOs::Macos => VZMacMachineIdentifier::new().dataRepresentation(),
        }
    };
    fs::write(bundle.machine_id_path(), data.to_vec())?;
    Ok(())
}

pub fn rosetta_availability() -> &'static str {
    match unsafe { VZLinuxRosettaDirectoryShare::availability() } {
        VZLinuxRosettaAvailability::Installed => "installed",
        VZLinuxRosettaAvailability::NotInstalled => "not installed",
        _ => "not supported",
    }
}
