//! Translating between the guest's Linux and the host's OS: error numbers, open flags,
//! device numbers and `stat`. On a Linux host these are mostly identities; on macOS many
//! error numbers and flag bits differ.

use super::fuse::Attr;

/// Linux error numbers the server returns directly.
pub mod linux {
    pub const EPERM: i32 = 1;
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EBADF: i32 = 9;
    pub const EXDEV: i32 = 18;
    pub const ENOTDIR: i32 = 20;
    pub const EISDIR: i32 = 21;
    pub const EINVAL: i32 = 22;
    pub const EROFS: i32 = 30;
    pub const ENAMETOOLONG: i32 = 36;
    pub const ENOSYS: i32 = 38;
    pub const ESTALE: i32 = 116;
    pub const EOPNOTSUPP: i32 = 95;
}

/// The Linux error number for host error `e`.
pub fn linux_errno(e: i32) -> i32 {
    // 1 to 34 (EPERM to ERANGE) are the same everywhere.
    if (1..=34).contains(&e) {
        return e;
    }
    match e {
        x if x == libc::EAGAIN => 11,
        x if x == libc::ENAMETOOLONG => 36,
        x if x == libc::ENOLCK => 37,
        x if x == libc::ENOSYS => 38,
        x if x == libc::ENOTEMPTY => 39,
        x if x == libc::ELOOP => 40,
        x if x == libc::ENOMSG => 42,
        x if x == libc::EIDRM => 43,
        x if x == libc::ENODATA => 61,
        x if x == libc::ETIME => 62,
        x if x == libc::EBADMSG => 74,
        x if x == libc::EOVERFLOW => 75,
        x if x == libc::EILSEQ => 84,
        x if x == libc::ENOTSOCK => 88,
        x if x == libc::EDESTADDRREQ => 89,
        x if x == libc::EMSGSIZE => 90,
        x if x == libc::EPROTOTYPE => 91,
        x if x == libc::ENOPROTOOPT => 92,
        x if x == libc::EPROTONOSUPPORT => 93,
        x if x == libc::ENOTSUP || x == libc::EOPNOTSUPP => 95,
        x if x == libc::EAFNOSUPPORT => 97,
        x if x == libc::EADDRINUSE => 98,
        x if x == libc::EADDRNOTAVAIL => 99,
        x if x == libc::ENETDOWN => 100,
        x if x == libc::ENETUNREACH => 101,
        x if x == libc::ECONNABORTED => 103,
        x if x == libc::ECONNRESET => 104,
        x if x == libc::ENOBUFS => 105,
        x if x == libc::EISCONN => 106,
        x if x == libc::ENOTCONN => 107,
        x if x == libc::ETIMEDOUT => 110,
        x if x == libc::ECONNREFUSED => 111,
        x if x == libc::EHOSTUNREACH => 113,
        x if x == libc::EALREADY => 114,
        x if x == libc::EINPROGRESS => 115,
        x if x == libc::ESTALE => 116,
        x if x == libc::EDQUOT => 122,
        x if x == libc::ECANCELED => 125,
        x if x == libc::EOWNERDEAD => 130,
        x if x == libc::ENOTRECOVERABLE => 131,
        #[cfg(target_vendor = "apple")]
        x if x == libc::ENOATTR => 61,
        _ => linux::EIO,
    }
}

/// The calling thread's last OS error, as a Linux error number.
pub fn last_errno() -> i32 {
    linux_errno(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO))
}

/// Linux `open` flags (arm64 values).
pub mod open_flag {
    pub const ACCMODE: u32 = 0o3;
    pub const CREAT: u32 = 0o100;
    pub const EXCL: u32 = 0o200;
    pub const TRUNC: u32 = 0o1000;
    pub const APPEND: u32 = 0o2000;
    pub const DSYNC: u32 = 0o10000;
    pub const SYNC: u32 = 0o4010000;
}

/// Host `open` flags for the guest's Linux `flags`. Only access mode, create, exclusive,
/// truncate, append and sync are carried over; the server adds what it always wants.
pub fn host_open_flags(flags: u32) -> i32 {
    use open_flag::*;
    let mut f = match flags & ACCMODE {
        1 => libc::O_WRONLY,
        2 => libc::O_RDWR,
        _ => libc::O_RDONLY,
    };
    for (linux, host) in
        [(CREAT, libc::O_CREAT), (EXCL, libc::O_EXCL), (TRUNC, libc::O_TRUNC), (APPEND, libc::O_APPEND)]
    {
        if flags & linux != 0 {
            f |= host;
        }
    }
    if flags & SYNC == SYNC {
        f |= libc::O_SYNC;
    } else if flags & DSYNC != 0 {
        f |= libc::O_DSYNC;
    }
    f
}

/// Whether Linux open `flags` can change the file: write access, or truncation.
pub fn writes(flags: u32) -> bool {
    flags & open_flag::ACCMODE != 0 || flags & open_flag::TRUNC != 0
}

/// A host device number in Linux's encoding (`new_encode_dev`).
fn linux_dev(rdev: u64) -> u32 {
    #[cfg(target_vendor = "apple")]
    let (major, minor) = ((rdev >> 24) & 0xff, rdev & 0xff_ffff);
    #[cfg(not(target_vendor = "apple"))]
    let (major, minor) = (((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff), (rdev & 0xff) | ((rdev >> 12) & !0xff));
    ((minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)) as u32
}

/// FUSE attributes for a host `stat`.
// `stat`'s field types differ between macOS and Linux, so some casts are no-ops on one.
#[allow(clippy::unnecessary_cast)]
pub fn attr(st: &libc::stat) -> Attr {
    let atime = (st.st_atime as u64, st.st_atime_nsec as u32);
    let mtime = (st.st_mtime as u64, st.st_mtime_nsec as u32);
    let ctime = (st.st_ctime as u64, st.st_ctime_nsec as u32);
    Attr {
        ino: st.st_ino,
        size: st.st_size as u64,
        blocks: st.st_blocks as u64,
        atime,
        mtime,
        ctime,
        mode: st.st_mode as u32,
        nlink: st.st_nlink as u32,
        uid: st.st_uid,
        gid: st.st_gid,
        rdev: linux_dev(st.st_rdev as u64),
        blksize: st.st_blksize as u32,
    }
}

/// Linux's `S_IFMT` bits (the same on every Unix the server runs on).
pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;

/// Linux `d_type` for a mode: the file type bits shifted down, as on every Unix.
pub fn dirent_type(mode: u32) -> u32 {
    (mode & S_IFMT) >> 12
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_errors_and_flags() {
        assert_eq!(linux_errno(libc::ENOENT), 2);
        assert_eq!(linux_errno(libc::ENOTEMPTY), 39);
        assert_eq!(linux_errno(libc::ENAMETOOLONG), 36);
        assert_eq!(linux_errno(libc::ELOOP), 40);
        assert_eq!(linux_errno(libc::EAGAIN), 11);
        assert_eq!(linux_errno(9999), linux::EIO);
        let f = host_open_flags(open_flag::CREAT | open_flag::EXCL | 2 | open_flag::APPEND);
        assert_eq!(f, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_APPEND);
        assert_eq!(host_open_flags(0), libc::O_RDONLY);
        assert!(writes(1) && writes(open_flag::TRUNC) && !writes(0));
        assert_eq!(dirent_type(S_IFDIR | 0o755), 4);
        assert_eq!(dirent_type(S_IFREG | 0o644), 8);
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn device_numbers_use_linux_encoding() {
        // macOS: major 3, minor 2 is (3 << 24) | 2. Linux: (3 << 8) | 2.
        assert_eq!(linux_dev((3 << 24) | 2), (3 << 8) | 2);
    }
}
