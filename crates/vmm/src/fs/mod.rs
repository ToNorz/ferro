//! Shared folders: host directories the guest mounts over virtio-fs.
//!
//! virtio-fs carries FUSE requests from the guest's kernel to a server in the VMM
//! (`server`), which answers them from host directories. A filesystem's root lists its
//! shared directories by name, so `mount -t virtiofs <tag> /mnt` in the guest shows each
//! one as a subdirectory of `/mnt`, the same layout as Apple's Virtualization.framework.

mod fuse;
mod host;
mod server;

pub use server::{Server, SharedDir};

/// A filesystem the guest can mount: a tag and the directories it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsSpec {
    /// What the guest mounts it by: `mount -t virtiofs <tag> <dir>`. Up to 36 bytes.
    pub tag: String,
    /// The shared directories, each a subdirectory of the filesystem's root.
    pub dirs: Vec<SharedDir>,
}

/// The longest tag virtio-fs allows.
pub const MAX_TAG_LEN: usize = 36;

/// The longest request the server needs to read: a maximum-size write and its headers.
pub(crate) const fn server_max_request() -> usize {
    fuse::IN_HEADER_LEN + 40 + fuse::MAX_IO as usize + 4096
}

/// A `fuse_in_header` for tests elsewhere in the crate.
#[cfg(test)]
pub(crate) fn test_header(opcode: u32, nodeid: u64, body_len: usize) -> Vec<u8> {
    fuse::InHeader { opcode, unique: 1, nodeid, ..Default::default() }.encode(body_len)
}
