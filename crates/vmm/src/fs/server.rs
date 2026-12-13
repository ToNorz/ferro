//! The FUSE server: answers the guest's filesystem requests from host directories.
//!
//! The filesystem's root is virtual and lists the shared directories by name, as Apple's
//! `VZMultipleDirectoryShare` does. Each node the guest has looked up is either a
//! directory, held open so it keeps working if renamed on the host, or another file, reached
//! through its parent directory and name.
//!
//! Confinement: every host call is relative to an open directory of the share, with a name
//! that can't contain `/` or be `..`, and never follows a symlink (`O_NOFOLLOW`,
//! `AT_SYMLINK_NOFOLLOW`). Symlinks are shown to the guest as symlinks and resolved by the
//! guest's kernel, in the guest. So nothing the guest does reaches outside the shares, even
//! with symlinks it created. Read-only shares refuse every change with `EROFS`.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;

use super::fuse::{self, Attr, InHeader, op, put_u32, put_u64, u32_at, u64_at};
use super::host::{self, last_errno, linux};
use crate::Result;
use crate::snapshot::{self, StateReader, StateWriter};

/// How long the guest may cache names and attributes, in seconds. Changes made on the host
/// show up in the guest within this long.
const TIMEOUT: u64 = 1;
/// The longest file name.
const NAME_MAX: usize = 255;

type Reply = Result<Vec<u8>, i32>;

/// One shared directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedDir {
    /// The name it has in the filesystem's root.
    pub name: String,
    /// The host directory.
    pub path: PathBuf,
    /// Whether the guest is refused changes.
    pub read_only: bool,
}

struct Share {
    name: Vec<u8>,
    /// The share's directory, or `None` if it couldn't be opened.
    fd: Option<OwnedFd>,
    read_only: bool,
}

enum Kind {
    /// The virtual root.
    Root,
    /// A directory, held open.
    Dir(OwnedFd),
    /// Anything else, reached through `parent` and `name`.
    Other,
}

struct Node {
    kind: Kind,
    parent: u64,
    name: Vec<u8>,
    /// Which share it's in (`None` for the root).
    share: Option<usize>,
    /// Lookups the guest hasn't forgotten yet.
    lookups: u64,
    /// Unlinked or replaced: its name no longer leads to it.
    detached: bool,
}

/// Where a node is on the host.
enum Loc<'a> {
    Root,
    Dir(RawFd),
    Entry(RawFd, &'a [u8]),
}

/// A directory listing, taken when the guest opens the directory.
struct DirEntry {
    name: Vec<u8>,
    ino: u64,
    kind: u32,
}

/// A file the guest has open: the host file, the node it was opened through, and the host
/// flags it was opened with (to open it again on restore).
struct OpenFile {
    fd: OwnedFd,
    node: u64,
    flags: i32,
}

/// Serves one virtio-fs filesystem.
pub struct Server {
    shares: Vec<Share>,
    nodes: HashMap<u64, Node>,
    by_name: HashMap<(u64, Vec<u8>), u64>,
    next_node: u64,
    files: HashMap<u64, OpenFile>,
    dirs: HashMap<u64, Vec<DirEntry>>,
    next_handle: u64,
}

fn cstr(b: &[u8]) -> Result<CString, i32> {
    CString::new(b).map_err(|_| linux::EINVAL)
}

/// Check a name the guest gave: one path component, not `.` or `..`.
fn check_name(name: &[u8]) -> Result<CString, i32> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(linux::EINVAL);
    }
    if name.len() > NAME_MAX {
        return Err(linux::ENAMETOOLONG);
    }
    cstr(name)
}

/// The result of a libc call that returns -1 on error.
fn cvt(ret: libc::c_int) -> Result<libc::c_int, i32> {
    if ret < 0 { Err(last_errno()) } else { Ok(ret) }
}

fn fstat(fd: RawFd) -> Result<libc::stat, i32> {
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    // SAFETY: `st` is a valid out-pointer.
    cvt(unsafe { libc::fstat(fd, &mut st) })?;
    Ok(st)
}

fn fstatat(dir: RawFd, name: &[u8]) -> Result<libc::stat, i32> {
    let c = cstr(name)?;
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    // SAFETY: valid C string and out-pointer.
    cvt(unsafe { libc::fstatat(dir, c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(st)
}

fn openat(dir: RawFd, name: &[u8], flags: i32, mode: u32) -> Result<OwnedFd, i32> {
    let c = cstr(name)?;
    // SAFETY: valid C string; the result is a new descriptor we own.
    let fd = cvt(unsafe { libc::openat(dir, c.as_ptr(), flags | libc::O_CLOEXEC, mode as libc::c_uint) })?;
    // SAFETY: just opened.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

// `st_mode` is a u16 on macOS and a u32 on Linux.
#[allow(clippy::unnecessary_cast)]
fn is_dir(st: &libc::stat) -> bool {
    st.st_mode as u32 & host::S_IFMT == host::S_IFDIR
}

// `st_mode` is a u16 on macOS and a u32 on Linux.
#[allow(clippy::unnecessary_cast)]
fn is_reg(st: &libc::stat) -> bool {
    st.st_mode as u32 & host::S_IFMT == host::S_IFREG
}

/// The `name\0` at the start of `b`.
fn name_arg(b: &[u8]) -> Result<&[u8], i32> {
    fuse::take_cstr(b).map(|(name, _)| name).ok_or(linux::EINVAL)
}

impl Server {
    /// A server for `dirs`. Directories that can't be opened are left out of the root (with
    /// a warning), so one missing share doesn't take the rest away.
    pub fn new(dirs: &[SharedDir]) -> Server {
        let shares = dirs
            .iter()
            .map(|d| {
                let fd = std::fs::File::open(&d.path)
                    .and_then(|f| {
                        if f.metadata()?.is_dir() {
                            Ok(OwnedFd::from(f))
                        } else {
                            Err(std::io::Error::other("not a directory"))
                        }
                    })
                    .map_err(|e| log::warn!("virtio-fs: can't share {}: {e}", d.path.display()))
                    .ok();
                Share { name: d.name.as_bytes().to_vec(), fd, read_only: d.read_only }
            })
            .collect();
        let mut server = Server {
            shares,
            nodes: HashMap::new(),
            by_name: HashMap::new(),
            next_node: fuse::ROOT_ID + 1,
            files: HashMap::new(),
            dirs: HashMap::new(),
            next_handle: 1,
        };
        server.reset();
        server
    }

    /// Forget every node and handle, as at mount time.
    fn reset(&mut self) {
        self.nodes.clear();
        self.by_name.clear();
        self.files.clear();
        self.dirs.clear();
        self.nodes.insert(
            fuse::ROOT_ID,
            Node {
                kind: Kind::Root,
                parent: fuse::ROOT_ID,
                name: Vec::new(),
                share: None,
                lookups: 1,
                detached: false,
            },
        );
    }

    /// Handle one request: `fuse_in_header` and its arguments. Returns the reply
    /// (`fuse_out_header` and its payload), or `None` for requests that get none.
    pub fn handle(&mut self, req: &[u8]) -> Option<Vec<u8>> {
        let Some(h) = InHeader::parse(req) else {
            log::debug!("virtio-fs: {}-byte request is shorter than its header", req.len());
            return None;
        };
        let body = &req[fuse::IN_HEADER_LEN..req.len().min(h.len.max(fuse::IN_HEADER_LEN as u32) as usize)];
        match h.opcode {
            op::FORGET => {
                self.forget(h.nodeid, u64_at(body, 0));
                return None;
            }
            op::BATCH_FORGET => {
                let count = u32_at(body, 0) as usize;
                for i in 0..count {
                    let e = 8 + 16 * i;
                    if body.len() < e + 16 {
                        break;
                    }
                    self.forget(u64_at(body, e), u64_at(body, e + 8));
                }
                return None;
            }
            op::INTERRUPT => return None,
            _ => {}
        }
        let result = self.dispatch(&h, body);
        let (error, payload) = match result {
            Ok(payload) => (0, payload),
            Err(errno) => (-errno, Vec::new()),
        };
        let mut reply = Vec::with_capacity(fuse::OUT_HEADER_LEN + payload.len());
        put_u32(&mut reply, (fuse::OUT_HEADER_LEN + payload.len()) as u32);
        reply.extend_from_slice(&error.to_le_bytes());
        put_u64(&mut reply, h.unique);
        reply.extend_from_slice(&payload);
        Some(reply)
    }

    fn dispatch(&mut self, h: &InHeader, body: &[u8]) -> Reply {
        let node = h.nodeid;
        match h.opcode {
            op::INIT => Ok(self.init(body)),
            op::DESTROY => {
                self.reset();
                Ok(Vec::new())
            }
            op::LOOKUP => {
                let (id, attr) = self.lookup(node, name_arg(body)?)?;
                Ok(fuse::entry_out(id, &attr, TIMEOUT))
            }
            op::GETATTR => {
                let fh = u64_at(body, 8);
                let attr = match self.files.get(&fh) {
                    Some(f) if u32_at(body, 0) & 1 != 0 => host::attr(&fstat(f.fd.as_raw_fd())?),
                    _ => self.stat(node)?,
                };
                Ok(fuse::attr_out(&attr, TIMEOUT))
            }
            op::SETATTR => self.setattr(node, body),
            op::READLINK => self.readlink(node),
            op::SYMLINK => {
                let (name, rest) = fuse::take_cstr(body).ok_or(linux::EINVAL)?;
                let target = name_arg(rest)?;
                self.create_entry(node, name, |dir, c| {
                    let t = cstr(target)?;
                    // SAFETY: valid C strings.
                    cvt(unsafe { libc::symlinkat(t.as_ptr(), dir, c.as_ptr()) }).map(drop)
                })
            }
            op::MKNOD => {
                let mode = u32_at(body, 0);
                let name = name_arg(body.get(16..).ok_or(linux::EINVAL)?)?;
                match mode & host::S_IFMT {
                    host::S_IFREG => self.create_entry(node, name, |dir, c| {
                        // SAFETY: valid C string; the descriptor is closed right away.
                        let fd = cvt(unsafe {
                            libc::openat(
                                dir,
                                c.as_ptr(),
                                libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_CLOEXEC,
                                (mode & 0o7777) as libc::c_uint,
                            )
                        })?;
                        unsafe { libc::close(fd) };
                        Ok(())
                    }),
                    _ => Err(linux::EPERM),
                }
            }
            op::MKDIR => {
                let mode = u32_at(body, 0);
                let name = name_arg(body.get(8..).ok_or(linux::EINVAL)?)?;
                self.create_entry(node, name, |dir, c| {
                    // SAFETY: valid C string.
                    cvt(unsafe { libc::mkdirat(dir, c.as_ptr(), (mode & 0o7777) as libc::mode_t) }).map(drop)
                })
            }
            op::UNLINK => self.remove(node, name_arg(body)?, 0),
            op::RMDIR => self.remove(node, name_arg(body)?, libc::AT_REMOVEDIR),
            op::RENAME => {
                let (old, rest) = fuse::take_cstr(body.get(8..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
                self.rename(node, old, u64_at(body, 0), name_arg(rest)?, 0)
            }
            op::RENAME2 => {
                let (old, rest) = fuse::take_cstr(body.get(16..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
                self.rename(node, old, u64_at(body, 0), name_arg(rest)?, u32_at(body, 8))
            }
            op::LINK => self.link(u64_at(body, 0), node, name_arg(body.get(8..).ok_or(linux::EINVAL)?)?),
            op::OPEN => self.open(node, u32_at(body, 0)),
            op::CREATE => {
                let (flags, mode) = (u32_at(body, 0), u32_at(body, 4));
                self.create(node, name_arg(body.get(16..).ok_or(linux::EINVAL)?)?, flags, mode)
            }
            op::READ => self.read(u64_at(body, 0), u64_at(body, 8), u32_at(body, 16)),
            op::WRITE => {
                let size = u32_at(body, 16) as usize;
                let data = body.get(40..40 + size).ok_or(linux::EINVAL)?;
                self.writable(node)?;
                self.write(u64_at(body, 0), u64_at(body, 8), data)
            }
            op::RELEASE => {
                self.files.remove(&u64_at(body, 0));
                Ok(Vec::new())
            }
            op::FLUSH | op::FSYNCDIR | op::SYNCFS => Ok(Vec::new()),
            op::FSYNC => {
                let fd = self.file(u64_at(body, 0))?;
                // SAFETY: an open descriptor.
                cvt(unsafe { libc::fsync(fd) })?;
                Ok(Vec::new())
            }
            op::STATFS => self.statfs(node),
            op::OPENDIR => self.opendir(node),
            op::READDIR => self.readdir(u64_at(body, 0), u64_at(body, 8), u32_at(body, 16)),
            op::RELEASEDIR => {
                self.dirs.remove(&u64_at(body, 0));
                Ok(Vec::new())
            }
            op::ACCESS => self.access(node, u32_at(body, 0)),
            op::FALLOCATE => {
                self.writable(node)?;
                self.fallocate(u64_at(body, 0), u64_at(body, 8), u64_at(body, 16), u32_at(body, 24))
            }
            op::LSEEK => {
                let fd = self.file(u64_at(body, 0))?;
                // SAFETY: an open descriptor.
                let off = unsafe { libc::lseek(fd, u64_at(body, 8) as libc::off_t, u32_at(body, 16) as libc::c_int) };
                if off < 0 {
                    return Err(last_errno());
                }
                Ok((off as u64).to_le_bytes().to_vec())
            }
            other => {
                log::debug!("virtio-fs: unsupported request {other}");
                Err(linux::ENOSYS)
            }
        }
    }

    fn init(&mut self, body: &[u8]) -> Vec<u8> {
        let (major, minor, readahead, flags) = (u32_at(body, 0), u32_at(body, 4), u32_at(body, 8), u32_at(body, 12));
        log::debug!("virtio-fs: guest speaks FUSE {major}.{minor}");
        self.reset();
        let wanted =
            fuse::init::ASYNC_READ | fuse::init::ATOMIC_O_TRUNC | fuse::init::PARALLEL_DIROPS | fuse::init::MAX_PAGES;
        let mut b = Vec::with_capacity(64);
        put_u32(&mut b, fuse::KERNEL_VERSION);
        put_u32(&mut b, fuse::KERNEL_MINOR_VERSION.min(minor));
        put_u32(&mut b, readahead);
        put_u32(&mut b, flags & wanted);
        b.extend_from_slice(&16u16.to_le_bytes()); // max_background
        b.extend_from_slice(&12u16.to_le_bytes()); // congestion_threshold
        put_u32(&mut b, fuse::MAX_IO); // max_write
        put_u32(&mut b, 1); // time_gran: nanoseconds
        b.extend_from_slice(&fuse::MAX_PAGES.to_le_bytes());
        b.resize(64, 0);
        b
    }

    // --- nodes -----------------------------------------------------------------------------

    fn node(&self, id: u64) -> Result<&Node, i32> {
        self.nodes.get(&id).ok_or(linux::ESTALE)
    }

    fn loc(&self, id: u64) -> Result<Loc<'_>, i32> {
        let node = self.node(id)?;
        match &node.kind {
            Kind::Root => Ok(Loc::Root),
            Kind::Dir(fd) => Ok(Loc::Dir(fd.as_raw_fd())),
            Kind::Other if node.detached => Err(linux::ESTALE),
            Kind::Other => Ok(Loc::Entry(self.dir_fd(node.parent)?, &node.name)),
        }
    }

    /// The open directory of node `id`, which must be a directory in a share.
    fn dir_fd(&self, id: u64) -> Result<RawFd, i32> {
        match &self.node(id)?.kind {
            Kind::Dir(fd) => Ok(fd.as_raw_fd()),
            Kind::Root => Err(linux::EROFS),
            Kind::Other => Err(linux::ENOTDIR),
        }
    }

    /// Refuse changes to node `id` if it's in a read-only share or is the root.
    fn writable(&self, id: u64) -> Result<(), i32> {
        match self.node(id)?.share {
            Some(s) if !self.shares[s].read_only => Ok(()),
            _ => Err(linux::EROFS),
        }
    }

    fn stat(&self, id: u64) -> Result<Attr, i32> {
        match self.loc(id)? {
            Loc::Root => Ok(self.root_attr()),
            Loc::Dir(fd) => Ok(host::attr(&fstat(fd)?)),
            Loc::Entry(dir, name) => Ok(host::attr(&fstatat(dir, name)?)),
        }
    }

    fn root_attr(&self) -> Attr {
        // SAFETY: plain getters.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Attr {
            ino: fuse::ROOT_ID,
            mode: host::S_IFDIR | 0o555,
            nlink: 2,
            uid,
            gid,
            blksize: 4096,
            ..Default::default()
        }
    }

    /// Look up `name` in directory `parent`, counting a lookup the guest will forget.
    fn lookup(&mut self, parent: u64, name: &[u8]) -> Result<(u64, Attr), i32> {
        let parent_node = self.node(parent)?;
        let share;
        let (kind, attr) = match &parent_node.kind {
            Kind::Root => {
                let s = self.shares.iter().position(|s| s.name == name).ok_or(linux::ENOENT)?;
                let fd = self.shares[s].fd.as_ref().ok_or(linux::ENOENT)?;
                share = s;
                let attr = host::attr(&fstat(fd.as_raw_fd())?);
                (Kind::Dir(fd.try_clone().map_err(|_| linux::EIO)?), attr)
            }
            Kind::Dir(fd) => {
                check_name(name)?;
                share = parent_node.share.ok_or(linux::EIO)?;
                let st = fstatat(fd.as_raw_fd(), name)?;
                let attr = host::attr(&st);
                if is_dir(&st) {
                    let dir = openat(fd.as_raw_fd(), name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, 0)?;
                    (Kind::Dir(dir), attr)
                } else {
                    (Kind::Other, attr)
                }
            }
            Kind::Other => return Err(linux::ENOTDIR),
        };
        let key = (parent, name.to_vec());
        if let Some(&id) = self.by_name.get(&key)
            && let Some(node) = self.nodes.get_mut(&id)
        {
            // The same name again: keep its node ID, with what's there now.
            node.kind = kind;
            node.lookups += 1;
            return Ok((id, attr));
        }
        let id = self.next_node;
        self.next_node += 1;
        self.nodes
            .insert(id, Node { kind, parent, name: name.to_vec(), share: Some(share), lookups: 1, detached: false });
        self.by_name.insert(key, id);
        Ok((id, attr))
    }

    fn forget(&mut self, id: u64, count: u64) {
        if id == fuse::ROOT_ID {
            return;
        }
        let Some(node) = self.nodes.get_mut(&id) else { return };
        node.lookups = node.lookups.saturating_sub(count);
        if node.lookups == 0 {
            let node = self.nodes.remove(&id).expect("just found");
            let key = (node.parent, node.name);
            if self.by_name.get(&key) == Some(&id) {
                self.by_name.remove(&key);
            }
        }
    }

    /// Make `(parent, name)` no longer lead to the node it named, if any.
    fn detach(&mut self, parent: u64, name: &[u8]) {
        if let Some(id) = self.by_name.remove(&(parent, name.to_vec()))
            && let Some(node) = self.nodes.get_mut(&id)
        {
            node.detached = true;
        }
    }

    // --- requests --------------------------------------------------------------------------

    /// Create something named `name` in `parent` with `make(dir_fd, name)`, then look it up.
    fn create_entry(
        &mut self,
        parent: u64,
        name: &[u8],
        make: impl FnOnce(RawFd, &CString) -> Result<(), i32>,
    ) -> Reply {
        self.writable(parent)?;
        let c = check_name(name)?;
        make(self.dir_fd(parent)?, &c)?;
        let (id, attr) = self.lookup(parent, name)?;
        Ok(fuse::entry_out(id, &attr, TIMEOUT))
    }

    fn remove(&mut self, parent: u64, name: &[u8], flags: i32) -> Reply {
        self.writable(parent)?;
        let c = check_name(name)?;
        // SAFETY: valid C string.
        cvt(unsafe { libc::unlinkat(self.dir_fd(parent)?, c.as_ptr(), flags) })?;
        self.detach(parent, name);
        Ok(Vec::new())
    }

    fn rename(&mut self, old_dir: u64, old: &[u8], new_dir: u64, new: &[u8], flags: u32) -> Reply {
        self.writable(old_dir)?;
        self.writable(new_dir)?;
        if self.node(old_dir)?.share != self.node(new_dir)?.share {
            return Err(linux::EXDEV);
        }
        let (co, cn) = (check_name(old)?, check_name(new)?);
        let (fo, fnew) = (self.dir_fd(old_dir)?, self.dir_fd(new_dir)?);
        let exchange = flags & fuse::rename::EXCHANGE != 0;
        if flags & !(fuse::rename::EXCHANGE | fuse::rename::NOREPLACE) != 0 {
            return Err(linux::EINVAL);
        }
        rename_at(fo, &co, fnew, &cn, flags)?;
        let moved = self.by_name.remove(&(old_dir, old.to_vec()));
        let replaced = self.by_name.remove(&(new_dir, new.to_vec()));
        let place = |server: &mut Server, id: Option<u64>, dir: u64, name: &[u8]| {
            if let Some(id) = id
                && let Some(node) = server.nodes.get_mut(&id)
            {
                node.parent = dir;
                node.name = name.to_vec();
                server.by_name.insert((dir, name.to_vec()), id);
            }
        };
        place(self, moved, new_dir, new);
        if exchange {
            place(self, replaced, old_dir, old);
        } else if let Some(id) = replaced
            && let Some(node) = self.nodes.get_mut(&id)
        {
            node.detached = true;
        }
        Ok(Vec::new())
    }

    fn link(&mut self, target: u64, new_dir: u64, name: &[u8]) -> Reply {
        self.writable(new_dir)?;
        if self.node(target)?.share != self.node(new_dir)?.share {
            return Err(linux::EXDEV);
        }
        let Loc::Entry(from_dir, from_name) = self.loc(target)? else { return Err(linux::EPERM) };
        let from = cstr(from_name)?;
        let c = check_name(name)?;
        // SAFETY: valid C strings; no symlink following.
        cvt(unsafe { libc::linkat(from_dir, from.as_ptr(), self.dir_fd(new_dir)?, c.as_ptr(), 0) })?;
        let (id, attr) = self.lookup(new_dir, name)?;
        Ok(fuse::entry_out(id, &attr, TIMEOUT))
    }

    fn readlink(&self, id: u64) -> Reply {
        let Loc::Entry(dir, name) = self.loc(id)? else { return Err(linux::EINVAL) };
        let c = cstr(name)?;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: the buffer is valid for its length.
        let n = unsafe { libc::readlinkat(dir, c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(last_errno());
        }
        buf.truncate(n as usize);
        Ok(buf)
    }

    fn setattr(&mut self, id: u64, body: &[u8]) -> Reply {
        self.writable(id)?;
        let valid = u32_at(body, 0);
        let fh_fd = (valid & fuse::fattr::FH != 0)
            .then(|| self.files.get(&u64_at(body, 8)).map(|f| f.fd.as_raw_fd()))
            .flatten();
        // Changes through an open file, the node's own descriptor, or its parent and name.
        let loc = self.loc(id)?;
        let fd = fh_fd.or(match loc {
            Loc::Dir(fd) => Some(fd),
            _ => None,
        });
        if valid & fuse::fattr::MODE != 0 {
            let mode = (u32_at(body, 68) & 0o7777) as libc::mode_t;
            match (fd, &loc) {
                // SAFETY: open descriptor.
                (Some(fd), _) => cvt(unsafe { libc::fchmod(fd, mode) })?,
                (None, Loc::Entry(dir, name)) => {
                    let c = cstr(name)?;
                    // SAFETY: valid C string.
                    cvt(unsafe { libc::fchmodat(*dir, c.as_ptr(), mode, 0) })?
                }
                _ => return Err(linux::EROFS),
            };
        }
        if valid & (fuse::fattr::UID | fuse::fattr::GID) != 0 {
            let uid = if valid & fuse::fattr::UID != 0 { u32_at(body, 76) } else { u32::MAX };
            let gid = if valid & fuse::fattr::GID != 0 { u32_at(body, 80) } else { u32::MAX };
            match (fd, &loc) {
                // SAFETY: open descriptor.
                (Some(fd), _) => cvt(unsafe { libc::fchown(fd, uid, gid) })?,
                (None, Loc::Entry(dir, name)) => {
                    let c = cstr(name)?;
                    // SAFETY: valid C string.
                    cvt(unsafe { libc::fchownat(*dir, c.as_ptr(), uid, gid, libc::AT_SYMLINK_NOFOLLOW) })?
                }
                _ => return Err(linux::EROFS),
            };
        }
        if valid & fuse::fattr::SIZE != 0 {
            let size = u64_at(body, 16) as libc::off_t;
            let opened;
            let target = match (fh_fd, &loc) {
                (Some(fd), _) => fd,
                (None, Loc::Entry(dir, name)) => {
                    opened = openat(*dir, name, libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK, 0)?;
                    opened.as_raw_fd()
                }
                (None, _) => return Err(linux::EISDIR),
            };
            // SAFETY: open descriptor.
            cvt(unsafe { libc::ftruncate(target, size) })?;
        }
        if valid & (fuse::fattr::ATIME | fuse::fattr::MTIME) != 0 {
            let time = |set: u32, now: u32, secs: usize, nsecs: usize| {
                if valid & set == 0 {
                    libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT as _ }
                } else if valid & now != 0 {
                    libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW as _ }
                } else {
                    libc::timespec { tv_sec: u64_at(body, secs) as _, tv_nsec: u32_at(body, nsecs) as _ }
                }
            };
            let times = [
                time(fuse::fattr::ATIME, fuse::fattr::ATIME_NOW, 32, 56),
                time(fuse::fattr::MTIME, fuse::fattr::MTIME_NOW, 40, 60),
            ];
            match (fd, &loc) {
                // SAFETY: open descriptor; two timespecs.
                (Some(fd), _) => cvt(unsafe { libc::futimens(fd, times.as_ptr()) })?,
                (None, Loc::Entry(dir, name)) => {
                    let c = cstr(name)?;
                    // SAFETY: valid C string; two timespecs.
                    cvt(unsafe { libc::utimensat(*dir, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) })?
                }
                _ => return Err(linux::EROFS),
            };
        }
        let attr = match fh_fd {
            Some(fd) => host::attr(&fstat(fd)?),
            None => self.stat(id)?,
        };
        Ok(fuse::attr_out(&attr, TIMEOUT))
    }

    fn add_file(&mut self, fd: OwnedFd, node: u64, flags: i32) -> u64 {
        let fh = self.next_handle;
        self.next_handle += 1;
        self.files.insert(fh, OpenFile { fd, node, flags });
        fh
    }

    fn file(&self, fh: u64) -> Result<RawFd, i32> {
        self.files.get(&fh).map(|f| f.fd.as_raw_fd()).ok_or(linux::EBADF)
    }

    /// Open a regular file; anything else (devices, FIFOs, sockets) is refused, so the guest
    /// can't make the VMM block on one.
    fn open_regular(dir: RawFd, name: &[u8], flags: i32, mode: u32) -> Result<OwnedFd, i32> {
        let fd = openat(dir, name, flags | libc::O_NOFOLLOW | libc::O_NONBLOCK, mode)?;
        if !is_reg(&fstat(fd.as_raw_fd())?) {
            return Err(linux::EPERM);
        }
        Ok(fd)
    }

    fn open(&mut self, id: u64, flags: u32) -> Reply {
        if host::writes(flags) {
            self.writable(id)?;
        }
        let Loc::Entry(dir, name) = self.loc(id)? else { return Err(linux::EISDIR) };
        let host_flags = host::host_open_flags(flags) & !(libc::O_CREAT | libc::O_EXCL);
        let fd = Self::open_regular(dir, name, host_flags, 0)?;
        Ok(fuse::open_out(self.add_file(fd, id, host_flags)))
    }

    fn create(&mut self, parent: u64, name: &[u8], flags: u32, mode: u32) -> Reply {
        self.writable(parent)?;
        check_name(name)?;
        let host_flags = host::host_open_flags(flags) | libc::O_CREAT;
        let fd = Self::open_regular(self.dir_fd(parent)?, name, host_flags, mode & 0o7777)?;
        let (id, attr) = self.lookup(parent, name)?;
        let mut reply = fuse::entry_out(id, &attr, TIMEOUT);
        let reopen = host_flags & !(libc::O_CREAT | libc::O_EXCL | libc::O_TRUNC);
        reply.extend_from_slice(&fuse::open_out(self.add_file(fd, id, reopen)));
        Ok(reply)
    }

    fn read(&self, fh: u64, offset: u64, size: u32) -> Reply {
        let fd = self.file(fh)?;
        let mut buf = vec![0u8; size.min(fuse::MAX_IO) as usize];
        let mut done = 0;
        while done < buf.len() {
            // SAFETY: the buffer is valid from `done` to its end.
            let n = unsafe {
                libc::pread(
                    fd,
                    buf[done..].as_mut_ptr().cast(),
                    buf.len() - done,
                    (offset + done as u64) as libc::off_t,
                )
            };
            match n {
                n if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
                n if n < 0 => return Err(last_errno()),
                0 => break,
                n => done += n as usize,
            }
        }
        buf.truncate(done);
        Ok(buf)
    }

    fn write(&self, fh: u64, offset: u64, data: &[u8]) -> Reply {
        let fd = self.file(fh)?;
        let mut done = 0;
        while done < data.len() {
            // SAFETY: the data is valid from `done` to its end.
            let n = unsafe {
                libc::pwrite(fd, data[done..].as_ptr().cast(), data.len() - done, (offset + done as u64) as libc::off_t)
            };
            match n {
                n if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
                n if n < 0 => return Err(last_errno()),
                n => done += n as usize,
            }
        }
        let mut b = Vec::with_capacity(8);
        put_u32(&mut b, done as u32);
        put_u32(&mut b, 0);
        Ok(b)
    }

    fn fallocate(&self, fh: u64, offset: u64, length: u64, mode: u32) -> Reply {
        if mode != 0 {
            return Err(linux::EOPNOTSUPP);
        }
        let fd = self.file(fh)?;
        let end = offset.checked_add(length).ok_or(linux::EINVAL)?;
        if end > fstat(fd)?.st_size as u64 {
            // SAFETY: open descriptor.
            cvt(unsafe { libc::ftruncate(fd, end as libc::off_t) })?;
        }
        Ok(Vec::new())
    }

    fn statfs(&self, id: u64) -> Reply {
        let share = self.node(id)?.share.or_else(|| self.shares.iter().position(|s| s.fd.is_some()));
        let fd = share.and_then(|s| self.shares[s].fd.as_ref()).map(|f| f.as_raw_fd());
        let mut b = Vec::with_capacity(80);
        let Some(fd) = fd else {
            b.resize(80, 0);
            return Ok(b);
        };
        let mut st = unsafe { std::mem::zeroed::<libc::statvfs>() };
        // SAFETY: valid out-pointer.
        cvt(unsafe { libc::fstatvfs(fd, &mut st) })?;
        for v in [st.f_blocks as u64, st.f_bfree as u64, st.f_bavail as u64, st.f_files as u64, st.f_ffree as u64] {
            put_u64(&mut b, v);
        }
        put_u32(&mut b, st.f_bsize as u32);
        put_u32(&mut b, NAME_MAX as u32);
        put_u32(&mut b, st.f_frsize as u32);
        b.resize(80, 0);
        Ok(b)
    }

    fn opendir(&mut self, id: u64) -> Reply {
        let mut entries = vec![
            DirEntry { name: b".".to_vec(), ino: 0, kind: host::dirent_type(host::S_IFDIR) },
            DirEntry { name: b"..".to_vec(), ino: 0, kind: host::dirent_type(host::S_IFDIR) },
        ];
        match self.loc(id)? {
            Loc::Root => {
                for (i, s) in self.shares.iter().enumerate().filter(|(_, s)| s.fd.is_some()) {
                    entries.push(DirEntry {
                        name: s.name.clone(),
                        ino: i as u64 + 2,
                        kind: host::dirent_type(host::S_IFDIR),
                    });
                }
            }
            Loc::Dir(fd) => entries.extend(list_dir(fd)?),
            Loc::Entry(..) => return Err(linux::ENOTDIR),
        }
        let fh = self.next_handle;
        self.next_handle += 1;
        self.dirs.insert(fh, entries);
        Ok(fuse::open_out(fh))
    }

    fn readdir(&self, fh: u64, offset: u64, size: u32) -> Reply {
        let entries = self.dirs.get(&fh).ok_or(linux::EBADF)?;
        let max = size.min(fuse::MAX_IO) as usize;
        let mut b = Vec::new();
        for (i, e) in entries.iter().enumerate().skip(offset as usize) {
            if !fuse::push_dirent(&mut b, max, e.ino, i as u64 + 1, e.kind, &e.name) {
                break;
            }
        }
        Ok(b)
    }

    fn access(&self, id: u64, mask: u32) -> Reply {
        const W_OK: u32 = 2;
        if mask & W_OK != 0 {
            self.writable(id)?;
        }
        let (dir, name) = match self.loc(id)? {
            Loc::Root => return Ok(Vec::new()),
            Loc::Dir(fd) => (fd, &b"."[..]),
            Loc::Entry(dir, name) => (dir, name),
        };
        let c = cstr(name)?;
        // SAFETY: valid C string.
        cvt(unsafe { libc::faccessat(dir, c.as_ptr(), mask as libc::c_int, 0) })?;
        Ok(Vec::new())
    }
}

// --- suspend ------------------------------------------------------------------------------

impl Server {
    /// The names leading from node `id`'s share root down to it.
    fn path_of(&self, id: u64) -> Vec<Vec<u8>> {
        let mut path = Vec::new();
        let mut at = id;
        while let Some(node) = self.nodes.get(&at) {
            if matches!(node.kind, Kind::Root) || node.parent == fuse::ROOT_ID {
                break;
            }
            path.push(node.name.clone());
            at = node.parent;
        }
        path.reverse();
        path
    }

    /// Save the nodes the guest knows and the files and directories it has open. Host files
    /// can't be saved, so it's their places in the shares that are kept.
    pub fn save(&self, w: &mut StateWriter) {
        w.str("virtio-fs-server");
        w.u64(self.next_node);
        w.u64(self.next_handle);
        let mut ids: Vec<&u64> = self.nodes.keys().filter(|&&id| id != fuse::ROOT_ID).collect();
        ids.sort_by_key(|&&id| (self.path_of(id).len(), id));
        w.u64(ids.len() as u64);
        for &id in ids {
            let node = &self.nodes[&id];
            w.u64(id);
            w.u64(node.parent);
            w.bytes(&node.name);
            w.u64(node.share.map_or(u64::MAX, |s| s as u64));
            w.bool(matches!(node.kind, Kind::Dir(_)));
            w.u64(node.lookups);
            w.bool(node.detached);
        }
        let mut fhs: Vec<&u64> = self.files.keys().collect();
        fhs.sort();
        w.u64(fhs.len() as u64);
        for fh in fhs {
            let f = &self.files[fh];
            w.u64(*fh);
            w.u64(f.node);
            w.i64(f.flags as i64);
        }
        let mut dhs: Vec<&u64> = self.dirs.keys().collect();
        dhs.sort();
        w.u64(dhs.len() as u64);
        for dh in dhs {
            w.u64(*dh);
            let entries = &self.dirs[dh];
            w.u64(entries.len() as u64);
            for e in entries {
                w.bytes(&e.name);
                w.u64(e.ino);
                w.u32(e.kind);
            }
        }
    }

    /// Put back what [`Server::save`] wrote: look every node up again by name, and open
    /// the guest's files again. Anything that's gone from the host since is stale.
    pub fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        r.expect_tag("virtio-fs-server")?;
        self.reset();
        self.next_node = r.u64()?;
        self.next_handle = r.u64()?;
        // Parents come before their children, so their directories are open first.
        for _ in 0..r.count(40)? {
            let (id, parent, name) = (r.u64()?, r.u64()?, r.bytes()?.to_vec());
            let share = match r.u64()? {
                u64::MAX => None,
                s if (s as usize) < self.shares.len() => Some(s as usize),
                _ => return Err(snapshot::bad("a shared folder was removed since the VM was suspended")),
            };
            let (dir, lookups, mut detached) = (r.bool()?, r.u64()?, r.bool()?);
            let mut kind = Kind::Other;
            if dir && !detached {
                let opened = match (parent == fuse::ROOT_ID, share) {
                    (true, Some(s)) => self.shares[s].fd.as_ref().and_then(|fd| fd.try_clone().ok()),
                    _ => self.dir_fd(parent).ok().and_then(|fd| {
                        openat(fd, &name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, 0).ok()
                    }),
                };
                match opened {
                    Some(fd) => kind = Kind::Dir(fd),
                    None => detached = true,
                }
            }
            if !detached {
                self.by_name.insert((parent, name.clone()), id);
            }
            self.nodes.insert(id, Node { kind, parent, name, share, lookups, detached });
        }
        for _ in 0..r.count(24)? {
            let (fh, node, flags) = (r.u64()?, r.u64()?, r.i64()? as i32);
            let reopened = match self.loc(node) {
                Ok(Loc::Entry(dir, name)) => Self::open_regular(dir, name, flags, 0).ok(),
                _ => None,
            };
            match reopened {
                Some(fd) => {
                    self.files.insert(fh, OpenFile { fd, node, flags });
                }
                None => log::warn!("virtio-fs: a file the guest had open is gone from the host"),
            }
        }
        for _ in 0..r.count(16)? {
            let dh = r.u64()?;
            let entries = (0..r.count(20)?)
                .map(|_| Ok(DirEntry { name: r.bytes()?.to_vec(), ino: r.u64()?, kind: r.u32()? }))
                .collect::<Result<Vec<_>>>()?;
            self.dirs.insert(dh, entries);
        }
        Ok(())
    }
}

/// The entries of the open directory `fd`, apart from `.` and `..`.
fn list_dir(fd: RawFd) -> Result<Vec<DirEntry>, i32> {
    // A descriptor of its own, so the listing doesn't move the node's offset.
    let own = openat(fd, b".", libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    // SAFETY: fdopendir takes ownership of the descriptor; closedir closes it.
    let dir = unsafe { libc::fdopendir(own.as_raw_fd()) };
    if dir.is_null() {
        return Err(last_errno());
    }
    std::mem::forget(own);
    let mut out = Vec::new();
    loop {
        // SAFETY: a live DIR stream.
        let ent = unsafe { libc::readdir(dir) };
        if ent.is_null() {
            break;
        }
        // SAFETY: readdir returns a valid entry until the next call.
        let ent = unsafe { &*ent };
        let name = unsafe { std::ffi::CStr::from_ptr(ent.d_name.as_ptr()) }.to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        out.push(DirEntry { name: name.to_vec(), ino: ent.d_ino as u64, kind: ent.d_type as u32 });
    }
    // SAFETY: the stream from fdopendir, closed once.
    unsafe { libc::closedir(dir) };
    Ok(out)
}

/// `renameat`, with Linux's `RENAME_NOREPLACE` or `RENAME_EXCHANGE` if asked for.
fn rename_at(from_dir: RawFd, from: &CString, to_dir: RawFd, to: &CString, flags: u32) -> Result<(), i32> {
    if flags == 0 {
        // SAFETY: valid C strings.
        return cvt(unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) }).map(drop);
    }
    #[cfg(target_vendor = "apple")]
    {
        let f = if flags & fuse::rename::EXCHANGE != 0 { libc::RENAME_SWAP } else { libc::RENAME_EXCL };
        // SAFETY: valid C strings.
        cvt(unsafe { libc::renameatx_np(from_dir, from.as_ptr(), to_dir, to.as_ptr(), f) }).map(drop)
    }
    #[cfg(target_os = "linux")]
    {
        let f = if flags & fuse::rename::EXCHANGE != 0 { libc::RENAME_EXCHANGE } else { libc::RENAME_NOREPLACE };
        // SAFETY: valid C strings.
        cvt(unsafe { libc::renameat2(from_dir, from.as_ptr(), to_dir, to.as_ptr(), f) }).map(drop)
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    {
        let _ = (from_dir, from, to_dir, to);
        Err(linux::EINVAL)
    }
}

#[cfg(test)]
mod tests;
