//! Persistent per-VM configuration, stored as `config.json` inside the VM bundle.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const CONFIG_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum GuestOs {
    Linux,
    Macos,
}

impl std::fmt::Display for GuestOs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            GuestOs::Linux => "Linux",
            GuestOs::Macos => "macOS",
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    /// Shared NAT networking (guest can reach the internet and the host).
    Nat,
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

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct VmConfig {
    pub version: u32,
    pub name: String,
    pub os: GuestOs,
    pub cpus: usize,
    pub memory_mib: u64,
    pub display: Display,
    pub network: NetworkMode,
    /// Stable MAC address so the guest keeps its DHCP lease across boots.
    pub mac_address: Option<String>,
    pub shared_folders: Vec<SharedFolder>,
    /// Installer / live ISO, attached as a read-only USB drive (Linux only).
    pub iso: Option<PathBuf>,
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
            cpus: 2,
            memory_mib: 4096,
            display: Display::default(),
            network: NetworkMode::Nat,
            mac_address: None,
            shared_folders: Vec::new(),
            iso: None,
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
