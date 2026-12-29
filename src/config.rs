//! Persistent per-VM configuration, stored as `config.json` inside the VM bundle.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const CONFIG_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum GuestOs {
    Linux,
    Macos,
    Windows,
}

impl std::fmt::Display for GuestOs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GuestOs::Linux => "Linux",
            GuestOs::Macos => "macOS",
            GuestOs::Windows => "Windows",
        })
    }
}

/// The guest's CPU architecture.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Arch {
    /// Same as the Mac: runs at native speed.
    #[default]
    Arm64,
    /// Intel/AMD PCs: always emulated, so much slower than ARM64.
    X86_64,
}

impl std::fmt::Display for Arch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Arch::Arm64 => "ARM64",
            Arch::X86_64 => "x86_64",
        })
    }
}

/// What runs the VM.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    /// Apple's Virtualization.framework, in Ferro's own process and window.
    #[default]
    Apple,
    /// QEMU, driven by Ferro: Hypervisor.framework acceleration for ARM64 guests, and
    /// emulation for x86_64 guests, which Apple's frameworks can't run at all.
    Qemu,
    /// Ferro's own VMM (`crates/vmm`) on Hypervisor.framework. ARM64 Linux guests, booted
    /// through UEFI or from a kernel; see [`VmConfig::ferro_vmm_ready`].
    Ferro,
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Engine::Apple => "Apple Virtualization",
            Engine::Qemu => "QEMU",
            Engine::Ferro => "Ferro VMM",
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    /// The engine’s built-in NAT.
    Nat,
    /// A private vmnet network shared by guests on this Mac.
    Shared,
    /// A vmnet connection to the LAN via the selected host interface.
    Bridged,
    /// No network device.
    None,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Display {
    pub width: u32,
    pub height: u32,
    /// Only used by macOS guests (Retina = 220 or so, standard = 110).
    pub ppi: u32,
}

impl Default for Display {
    fn default() -> Self {
        Display { width: 1920, height: 1200, ppi: 144 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SharedFolder {
    /// Name of the subdirectory the share appears as inside the guest.
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

/// Direct kernel boot (skips EFI), like `vfkit`/`lima` do for Linux guests.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LinuxKernelBoot {
    pub kernel: PathBuf,
    #[serde(default)]
    pub initrd: Option<PathBuf>,
    #[serde(default)]
    pub cmdline: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct VmConfig {
    pub version: u32,
    pub name: String,
    pub os: GuestOs,
    pub arch: Arch,
    /// The engine asked for. See [`VmConfig::engine`] for the one that actually runs it.
    #[serde(rename = "engine")]
    pub engine_choice: Engine,
    pub cpus: usize,
    pub memory_mib: u64,
    /// Keep the balloon at the configured memory size even under host pressure.
    pub fixed_memory: bool,
    pub display: Display,
    /// Apple engine Linux window preferences. These do not change the virtual hardware.
    pub linux_retina: bool,
    pub trackpad_scroll: bool,
    pub capture_full_screen: bool,
    pub network: NetworkMode,
    /// BSD name (e.g. en0). Remember it when switching away from bridged mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_interface: Option<String>,
    /// Stable MAC address so the guest keeps its DHCP lease across boots.
    pub mac_address: Option<String>,
    pub shared_folders: Vec<SharedFolder>,
    /// Installer / live ISO, attached as a read-only USB drive (Linux and Windows).
    pub iso: Option<PathBuf>,
    /// A second read-only ISO, such as the virtio-win drivers for Windows guests.
    pub driver_iso: Option<PathBuf>,
    pub kernel_boot: Option<LinuxKernelBoot>,
    pub audio: bool,
    pub microphone: bool,
    /// Host <-> guest clipboard via the SPICE agent (Linux guests need spice-vdagent).
    pub clipboard: bool,
    /// Expose Rosetta to Linux guests so they can run x86_64 binaries.
    pub rosetta: bool,
    pub nested_virtualization: bool,
    pub created_at: u64,
}

impl Default for VmConfig {
    fn default() -> Self {
        VmConfig {
            version: CONFIG_VERSION,
            name: String::new(),
            os: GuestOs::Linux,
            arch: Arch::Arm64,
            engine_choice: Engine::Apple,
            cpus: 2,
            memory_mib: 4096,
            fixed_memory: false,
            display: Display::default(),
            linux_retina: false,
            trackpad_scroll: false,
            capture_full_screen: false,
            network: NetworkMode::Nat,
            bridge_interface: None,
            mac_address: None,
            shared_folders: Vec::new(),
            iso: None,
            driver_iso: None,
            kernel_boot: None,
            audio: true,
            microphone: false,
            clipboard: true,
            rosetta: false,
            nested_virtualization: false,
            created_at: 0,
        }
    }
}

impl VmConfig {
    /// The engine that runs this VM. Apple's frameworks only run ARM64 guests, so x86_64
    /// guests always use QEMU, and macOS guests always use Apple's. Ferro's own VMM runs
    /// only Linux so far; Windows VMs that ask for it get Apple's.
    pub fn engine(&self) -> Engine {
        match (self.os, self.arch, self.engine_choice) {
            (GuestOs::Macos, _, _) => Engine::Apple,
            (_, Arch::X86_64, _) => Engine::Qemu,
            (GuestOs::Windows, _, Engine::Ferro) => Engine::Apple,
            (_, _, choice) => choice,
        }
    }

    /// Whether Ferro's own VMM can start this VM, or why not. It boots ARM64 Linux, through
    /// UEFI firmware, or from a kernel chosen under Boot.
    pub fn ferro_vmm_ready(&self) -> Result<(), &'static str> {
        match (self.os, self.arch) {
            (GuestOs::Linux, Arch::Arm64) => Ok(()),
            _ => Err("it runs ARM64 Linux guests only"),
        }
    }

    /// Whether the guest's CPU instructions are translated in software (slow) rather than
    /// run directly by the Mac's CPU.
    pub fn is_emulated(&self) -> bool {
        self.arch != Arch::Arm64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_configs_default_to_native_arm64() {
        let cfg: VmConfig = serde_json::from_str(r#"{"name":"old","os":"linux"}"#).unwrap();
        assert_eq!(cfg.arch, Arch::Arm64);
        assert_eq!(cfg.network, NetworkMode::Nat);
        assert!(cfg.bridge_interface.is_none());
        assert_eq!(cfg.engine(), Engine::Apple);
        assert!(cfg.driver_iso.is_none());
        assert!(!cfg.fixed_memory && !cfg.linux_retina && !cfg.trackpad_scroll && !cfg.capture_full_screen);
    }

    #[test]
    fn network_settings_round_trip() {
        for (key, mode) in [
            ("none", NetworkMode::None),
            ("nat", NetworkMode::Nat),
            ("shared", NetworkMode::Shared),
            ("bridged", NetworkMode::Bridged),
        ] {
            let cfg = VmConfig { network: mode, bridge_interface: Some("en2".into()), ..Default::default() };
            let json = serde_json::to_value(cfg).unwrap();
            assert_eq!(json["network"], key);
            let read: VmConfig = serde_json::from_value(json).unwrap();
            assert_eq!(read.network, mode);
            assert_eq!(read.bridge_interface.as_deref(), Some("en2"));
        }
    }

    #[test]
    fn desktop_preferences_survive_restart() {
        let cfg = VmConfig {
            fixed_memory: true,
            linux_retina: true,
            trackpad_scroll: true,
            capture_full_screen: true,
            ..Default::default()
        };
        let saved = serde_json::to_string(&cfg).unwrap();
        let read: VmConfig = serde_json::from_str(&saved).unwrap();
        assert!(read.fixed_memory && read.linux_retina && read.trackpad_scroll && read.capture_full_screen);
    }

    #[test]
    fn engine_follows_architecture() {
        let mut cfg = VmConfig { os: GuestOs::Windows, ..Default::default() };
        assert_eq!(cfg.engine(), Engine::Apple);
        cfg.arch = Arch::X86_64;
        assert_eq!(cfg.engine(), Engine::Qemu);
        assert!(cfg.is_emulated());
        let mac = VmConfig { os: GuestOs::Macos, engine_choice: Engine::Qemu, ..Default::default() };
        assert_eq!(mac.engine(), Engine::Apple);
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains(r#""arch":"x86_64""#) && json.contains(r#""engine":"apple""#));
    }

    #[test]
    fn ferro_vmm_runs_arm64_linux() {
        let mut cfg = VmConfig { engine_choice: Engine::Ferro, ..Default::default() };
        assert_eq!(cfg.engine(), Engine::Ferro);
        assert!(cfg.ferro_vmm_ready().is_ok(), "through UEFI");
        cfg.kernel_boot = Some(LinuxKernelBoot { kernel: "/k/Image".into(), initrd: None, cmdline: String::new() });
        assert!(cfg.ferro_vmm_ready().is_ok());
        assert!(serde_json::to_string(&cfg).unwrap().contains(r#""engine":"ferro""#));

        let windows = VmConfig { os: GuestOs::Windows, engine_choice: Engine::Ferro, ..Default::default() };
        assert_eq!(windows.engine(), Engine::Apple);
        let x86 = VmConfig { arch: Arch::X86_64, ..cfg.clone() };
        assert_eq!(x86.engine(), Engine::Qemu);
        assert!(x86.ferro_vmm_ready().is_err());
    }
}
