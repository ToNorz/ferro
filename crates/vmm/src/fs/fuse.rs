//! The FUSE wire protocol (`linux/fuse.h`), as far as the server uses it: opcodes, flags,
//! and the layouts of the structs it reads and writes. Everything is little-endian.

/// Opcodes.
pub mod op {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const ACCESS: u32 = 34;
    pub const CREATE: u32 = 35;
    pub const INTERRUPT: u32 = 36;
    pub const DESTROY: u32 = 38;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const RENAME2: u32 = 45;
    pub const LSEEK: u32 = 46;
    pub const SYNCFS: u32 = 50;
}

/// The protocol version the server speaks: 7.31, which has everything it uses.
pub const KERNEL_VERSION: u32 = 7;
pub const KERNEL_MINOR_VERSION: u32 = 31;

/// The node ID of the filesystem's root.
pub const ROOT_ID: u64 = 1;

/// `fuse_init_out.flags`.
pub mod init {
    pub const ASYNC_READ: u32 = 1 << 0;
    pub const ATOMIC_O_TRUNC: u32 = 1 << 3;
    pub const PARALLEL_DIROPS: u32 = 1 << 18;
    pub const MAX_PAGES: u32 = 1 << 22;
}

/// `fuse_setattr_in.valid`.
pub mod fattr {
    pub const MODE: u32 = 1 << 0;
    pub const UID: u32 = 1 << 1;
    pub const GID: u32 = 1 << 2;
    pub const SIZE: u32 = 1 << 3;
    pub const ATIME: u32 = 1 << 4;
    pub const MTIME: u32 = 1 << 5;
    pub const FH: u32 = 1 << 6;
    pub const ATIME_NOW: u32 = 1 << 7;
    pub const MTIME_NOW: u32 = 1 << 8;
}

/// `fuse_rename2_in.flags`.
pub mod rename {
    pub const NOREPLACE: u32 = 1 << 0;
    pub const EXCHANGE: u32 = 1 << 1;
}

/// Sizes of the fixed structs.
pub const IN_HEADER_LEN: usize = 40;
pub const OUT_HEADER_LEN: usize = 16;
pub const ATTR_LEN: usize = 88;
pub const ENTRY_OUT_LEN: usize = 40 + ATTR_LEN;
pub const OPEN_OUT_LEN: usize = 16;

/// The largest read or write the server allows: 256 pages.
pub const MAX_PAGES: u16 = 256;
pub const MAX_IO: u32 = MAX_PAGES as u32 * 4096;

/// `fuse_in_header`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InHeader {
    pub len: u32,
    pub opcode: u32,
    pub unique: u64,
    pub nodeid: u64,
    pub uid: u32,
    pub gid: u32,
    pub pid: u32,
}

impl InHeader {
    pub fn parse(b: &[u8]) -> Option<InHeader> {
        (b.len() >= IN_HEADER_LEN).then(|| InHeader {
            len: u32_at(b, 0),
            opcode: u32_at(b, 4),
            unique: u64_at(b, 8),
            nodeid: u64_at(b, 16),
            uid: u32_at(b, 24),
            gid: u32_at(b, 28),
            pid: u32_at(b, 32),
        })
    }

    #[cfg(test)]
    pub fn encode(&self, body_len: usize) -> Vec<u8> {
        let mut b = Vec::with_capacity(IN_HEADER_LEN + body_len);
        put_u32(&mut b, (IN_HEADER_LEN + body_len) as u32);
        put_u32(&mut b, self.opcode);
        put_u64(&mut b, self.unique);
        put_u64(&mut b, self.nodeid);
        put_u32(&mut b, self.uid);
        put_u32(&mut b, self.gid);
        put_u32(&mut b, self.pid);
        put_u32(&mut b, 0); // total_extlen, padding
        b
    }
}

/// File attributes, as `struct fuse_attr` carries them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: (u64, u32),
    pub mtime: (u64, u32),
    pub ctime: (u64, u32),
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
}

impl Attr {
    pub fn encode(&self, b: &mut Vec<u8>) {
        put_u64(b, self.ino);
        put_u64(b, self.size);
        put_u64(b, self.blocks);
        put_u64(b, self.atime.0);
        put_u64(b, self.mtime.0);
        put_u64(b, self.ctime.0);
        put_u32(b, self.atime.1);
        put_u32(b, self.mtime.1);
        put_u32(b, self.ctime.1);
        put_u32(b, self.mode);
        put_u32(b, self.nlink);
        put_u32(b, self.uid);
        put_u32(b, self.gid);
        put_u32(b, self.rdev);
        put_u32(b, self.blksize);
        put_u32(b, 0); // flags
    }

    #[cfg(test)]
    pub fn parse(b: &[u8]) -> Attr {
        Attr {
            ino: u64_at(b, 0),
            size: u64_at(b, 8),
            blocks: u64_at(b, 16),
            atime: (u64_at(b, 24), u32_at(b, 48)),
            mtime: (u64_at(b, 32), u32_at(b, 52)),
            ctime: (u64_at(b, 40), u32_at(b, 56)),
            mode: u32_at(b, 60),
            nlink: u32_at(b, 64),
            uid: u32_at(b, 68),
            gid: u32_at(b, 72),
            rdev: u32_at(b, 76),
            blksize: u32_at(b, 80),
        }
    }
}

/// `fuse_entry_out`: a node and its attributes, valid for `timeout` seconds.
pub fn entry_out(nodeid: u64, attr: &Attr, timeout: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(ENTRY_OUT_LEN);
    put_u64(&mut b, nodeid);
    put_u64(&mut b, 0); // generation
    put_u64(&mut b, timeout); // entry_valid
    put_u64(&mut b, timeout); // attr_valid
    put_u32(&mut b, 0);
    put_u32(&mut b, 0);
    attr.encode(&mut b);
    b
}

/// `fuse_attr_out`.
pub fn attr_out(attr: &Attr, timeout: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(16 + ATTR_LEN);
    put_u64(&mut b, timeout);
    put_u32(&mut b, 0);
    put_u32(&mut b, 0);
    attr.encode(&mut b);
    b
}

/// `fuse_open_out`.
pub fn open_out(fh: u64) -> Vec<u8> {
    let mut b = Vec::with_capacity(OPEN_OUT_LEN);
    put_u64(&mut b, fh);
    put_u32(&mut b, 0); // open_flags
    put_u32(&mut b, 0);
    b
}

/// Append one `fuse_dirent` (padded to 8 bytes) if it fits in `max` bytes total.
pub fn push_dirent(b: &mut Vec<u8>, max: usize, ino: u64, off: u64, kind: u32, name: &[u8]) -> bool {
    let len = (24 + name.len()).next_multiple_of(8);
    if b.len() + len > max {
        return false;
    }
    put_u64(b, ino);
    put_u64(b, off);
    put_u32(b, name.len() as u32);
    put_u32(b, kind);
    b.extend_from_slice(name);
    b.resize(b.len() + (len - 24 - name.len()), 0);
    true
}

pub fn u32_at(b: &[u8], offset: usize) -> u32 {
    b.get(offset..offset + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()))
}

pub fn u64_at(b: &[u8], offset: usize) -> u64 {
    b.get(offset..offset + 8).map_or(0, |s| u64::from_le_bytes(s.try_into().unwrap()))
}

pub fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}

pub fn put_u64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

/// Split `b` at its first NUL: the string before it and the rest after it.
pub fn take_cstr(b: &[u8]) -> Option<(&[u8], &[u8])> {
    let nul = b.iter().position(|&c| c == 0)?;
    Some((&b[..nul], &b[nul + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        let mut b = Vec::new();
        Attr::default().encode(&mut b);
        assert_eq!(b.len(), ATTR_LEN);
        assert_eq!(entry_out(1, &Attr::default(), 1).len(), ENTRY_OUT_LEN);
        assert_eq!(attr_out(&Attr::default(), 1).len(), 104);
        let h = InHeader { opcode: 3, unique: 9, nodeid: 1, ..Default::default() };
        assert_eq!(InHeader::parse(&h.encode(0)), Some(InHeader { len: 40, ..h }));
        let mut d = Vec::new();
        assert!(push_dirent(&mut d, 64, 5, 1, 8, b"hello"));
        assert_eq!(d.len(), 32);
        assert!(!push_dirent(&mut d, 40, 5, 2, 8, b"x"), "doesn't fit");
        assert_eq!(take_cstr(b"ab\0cd\0"), Some((&b"ab"[..], &b"cd\0"[..])));
    }
}
