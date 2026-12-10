//! The crate's error type.

use std::io;
use std::path::PathBuf;

/// Shorthand for results whose error is [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong building or running a VM.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A hypervisor call failed. `detail` is the backend's own description.
    #[error("{call} failed: {detail}")]
    Hypervisor {
        /// The function that failed, such as `hv_vm_map`.
        call: &'static str,
        /// The backend's description of the error.
        detail: String,
    },

    /// No hypervisor backend is available on this platform.
    #[error("this platform has no supported hypervisor (ferro-vmm needs an Apple Silicon Mac)")]
    Unsupported,

    /// The VM specification can't be built, such as too many vCPUs.
    #[error("invalid VM configuration: {0}")]
    Config(String),

    /// The kernel image or initrd can't be loaded.
    #[error("can't load the kernel: {0}")]
    Kernel(String),

    /// A guest physical address range isn't backed by guest RAM.
    #[error("guest address range {addr:#x}+{len:#x} is outside guest RAM")]
    GuestMemory {
        /// The first guest physical address of the range.
        addr: u64,
        /// The length of the range in bytes.
        len: u64,
    },

    /// The guest did something the VMM can't handle, so the VM has to stop.
    #[error("guest error: {0}")]
    Guest(String),

    /// Building the device tree failed.
    #[error("building the device tree: {0}")]
    DeviceTree(String),

    /// A file couldn't be opened or used.
    #[error("{}: {source}", path.display())]
    File {
        /// The file.
        path: PathBuf,
        /// What went wrong.
        #[source]
        source: io::Error,
    },

    /// A saved state couldn't be written or read back: it's damaged, or it doesn't fit this
    /// machine.
    #[error("saved state: {0}")]
    State(String),

    /// The network backend couldn't be started.
    #[error("networking: {0}")]
    Network(String),

    /// The audio backend couldn't open or run a stream.
    #[error("audio: {0}")]
    Audio(String),

    /// An operating system call failed.
    #[error("{context}: {source}")]
    Os {
        /// What the VMM was doing.
        context: &'static str,
        /// What went wrong.
        #[source]
        source: io::Error,
    },
}

impl From<vm_fdt::Error> for Error {
    fn from(e: vm_fdt::Error) -> Error {
        Error::DeviceTree(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_say_what_and_where() {
        let e = Error::Hypervisor { call: "hv_vm_map", detail: "HV_BAD_ARGUMENT".into() };
        assert_eq!(e.to_string(), "hv_vm_map failed: HV_BAD_ARGUMENT");
        let e = Error::GuestMemory { addr: 0x4000_0000, len: 0x10 };
        assert_eq!(e.to_string(), "guest address range 0x40000000+0x10 is outside guest RAM");
        let e = Error::File { path: "/vm/disk.img".into(), source: io::Error::from(io::ErrorKind::NotFound) };
        assert!(e.to_string().starts_with("/vm/disk.img: "));
    }
}
