//! The server against real temporary directories, driven with encoded FUSE requests.

use std::path::{Path, PathBuf};

use super::*;
use crate::fs::fuse::{Attr, ENTRY_OUT_LEN, InHeader, OUT_HEADER_LEN};

/// A temporary directory, removed afterwards.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "ferro-fs-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fs {
    server: Server,
    unique: u64,
}

impl Fs {
    fn new(dirs: &[(&str, &Path, bool)]) -> Fs {
        let dirs: Vec<SharedDir> = dirs
            .iter()
            .map(|&(name, path, ro)| SharedDir { name: name.into(), path: path.into(), read_only: ro })
            .collect();
        let mut fs = Fs { server: Server::new(&dirs), unique: 0 };
        let mut init = Vec::new();
        for v in [7u32, 41, 0x20000, u32::MAX] {
            init.extend_from_slice(&v.to_le_bytes());
        }
        let reply = fs.call(op::INIT, fuse::ROOT_ID, &init).unwrap();
        assert_eq!(u32_at(&reply, 0), 7);
        assert_eq!(u32_at(&reply, 4), 31);
        fs
    }

    /// Send a request; the reply's payload, or its (positive) error.
    fn call(&mut self, opcode: u32, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        self.unique += 1;
        let mut req = InHeader { opcode, unique: self.unique, nodeid, ..Default::default() }.encode(body.len());
        req.extend_from_slice(body);
        let reply = self.server.handle(&req).expect("a reply");
        assert_eq!(u32_at(&reply, 0) as usize, reply.len());
        assert_eq!(u64_at(&reply, 8), self.unique);
        let error = i32::from_le_bytes(reply[4..8].try_into().unwrap());
        if error < 0 { Err(-error) } else { Ok(reply[OUT_HEADER_LEN..].to_vec()) }
    }

    fn lookup(&mut self, parent: u64, name: &str) -> Result<(u64, Attr), i32> {
        let reply = self.call(op::LOOKUP, parent, &cname(name))?;
        assert_eq!(reply.len(), ENTRY_OUT_LEN);
        Ok((u64_at(&reply, 0), Attr::parse(&reply[40..])))
    }

    /// CREATE a file, returning its node and file handle.
    fn create(&mut self, parent: u64, name: &str) -> Result<(u64, u64), i32> {
        let mut body = Vec::new();
        for v in [0o2u32 /* O_RDWR */, 0o644, 0, 0] {
            body.extend_from_slice(&v.to_le_bytes());
        }
        body.extend_from_slice(&cname(name));
        let reply = self.call(op::CREATE, parent, &body)?;
        Ok((u64_at(&reply, 0), u64_at(&reply, ENTRY_OUT_LEN)))
    }

    fn write(&mut self, node: u64, fh: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
        let mut body = Vec::new();
        body.extend_from_slice(&fh.to_le_bytes());
        body.extend_from_slice(&offset.to_le_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.resize(40, 0);
        body.extend_from_slice(data);
        Ok(u32_at(&self.call(op::WRITE, node, &body)?, 0))
    }

    fn read(&mut self, node: u64, fh: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let mut body = Vec::new();
        body.extend_from_slice(&fh.to_le_bytes());
        body.extend_from_slice(&offset.to_le_bytes());
        body.extend_from_slice(&size.to_le_bytes());
        body.resize(40, 0);
        self.call(op::READ, node, &body)
    }

    fn open(&mut self, node: u64, flags: u32) -> Result<u64, i32> {
        let mut body = flags.to_le_bytes().to_vec();
        body.resize(8, 0);
        Ok(u64_at(&self.call(op::OPEN, node, &body)?, 0))
    }

    fn mkdir(&mut self, parent: u64, name: &str) -> Result<u64, i32> {
        let mut body = 0o755u32.to_le_bytes().to_vec();
        body.resize(8, 0);
        body.extend_from_slice(&cname(name));
        Ok(u64_at(&self.call(op::MKDIR, parent, &body)?, 0))
    }

    /// The names OPENDIR and READDIR list, in order.
    fn list(&mut self, dir: u64) -> Vec<String> {
        let fh = u64_at(&self.call(op::OPENDIR, dir, &[0; 8]).unwrap(), 0);
        let mut body = fh.to_le_bytes().to_vec();
        body.extend_from_slice(&0u64.to_le_bytes());
        body.extend_from_slice(&4096u32.to_le_bytes());
        body.resize(40, 0);
        let b = self.call(op::READDIR, dir, &body).unwrap();
        self.call(op::RELEASEDIR, dir, &body[..24]).unwrap();
        let mut names = Vec::new();
        let mut at = 0;
        while at + 24 <= b.len() {
            let len = u32_at(&b, at + 16) as usize;
            names.push(String::from_utf8(b[at + 24..at + 24 + len].to_vec()).unwrap());
            at += (24 + len).next_multiple_of(8);
        }
        names
    }
}

fn cname(name: &str) -> Vec<u8> {
    let mut b = name.as_bytes().to_vec();
    b.push(0);
    b
}

#[test]
fn the_root_lists_the_shares() {
    let (a, b) = (TempDir::new("root-a"), TempDir::new("root-b"));
    let missing = a.0.join("does-not-exist");
    let mut fs = Fs::new(&[("docs", &a.0, false), ("code", &b.0, true), ("gone", &missing, false)]);
    assert_eq!(fs.list(fuse::ROOT_ID), [".", "..", "docs", "code"], "a missing share is left out");
    let (docs, attr) = fs.lookup(fuse::ROOT_ID, "docs").unwrap();
    assert_eq!(attr.mode & host::S_IFMT, host::S_IFDIR);
    assert_eq!(fs.lookup(fuse::ROOT_ID, "docs").unwrap().0, docs, "same node for the same name");
    assert_eq!(fs.lookup(fuse::ROOT_ID, "nope"), Err(linux::ENOENT));
    assert_eq!(fs.lookup(fuse::ROOT_ID, "gone"), Err(linux::ENOENT));
    assert_eq!(fs.mkdir(fuse::ROOT_ID, "new"), Err(linux::EROFS), "the root is virtual");
}

#[test]
fn creates_writes_reads_and_lists_files() {
    let dir = TempDir::new("rw");
    let mut fs = Fs::new(&[("share", &dir.0, false)]);
    let (share, _) = fs.lookup(fuse::ROOT_ID, "share").unwrap();
    let (file, fh) = fs.create(share, "hello.txt").unwrap();
    assert_eq!(fs.write(file, fh, 0, b"hello, ").unwrap(), 7);
    assert_eq!(fs.write(file, fh, 7, b"world").unwrap(), 5);
    assert_eq!(fs.read(file, fh, 0, 100).unwrap(), b"hello, world");
    assert_eq!(fs.read(file, fh, 7, 3).unwrap(), b"wor");
    assert_eq!(std::fs::read(dir.0.join("hello.txt")).unwrap(), b"hello, world", "it's on the host");

    let (_, attr) = fs.lookup(share, "hello.txt").unwrap();
    assert_eq!(attr.size, 12);
    assert_eq!(attr.mode & host::S_IFMT, host::S_IFREG);

    let sub = fs.mkdir(share, "sub").unwrap();
    assert!(dir.0.join("sub").is_dir());
    let (inner, ifh) = fs.create(sub, "inner").unwrap();
    fs.write(inner, ifh, 0, b"x").unwrap();
    let mut names = fs.list(share);
    names.sort();
    assert_eq!(names, [".", "..", "hello.txt", "sub"]);

    // Files changed on the host are seen by the guest.
    std::fs::write(dir.0.join("from-host"), b"made on the Mac").unwrap();
    let (host_file, _) = fs.lookup(share, "from-host").unwrap();
    let hfh = fs.open(host_file, 0).unwrap();
    assert_eq!(fs.read(host_file, hfh, 0, 100).unwrap(), b"made on the Mac");
}

#[test]
fn renames_and_removes() {
    let dir = TempDir::new("mv");
    let mut fs = Fs::new(&[("share", &dir.0, false)]);
    let (share, _) = fs.lookup(fuse::ROOT_ID, "share").unwrap();
    let (file, fh) = fs.create(share, "a").unwrap();
    fs.write(file, fh, 0, b"data").unwrap();
    let sub = fs.mkdir(share, "sub").unwrap();

    let mut body = sub.to_le_bytes().to_vec();
    body.extend_from_slice(&cname("a"));
    body.extend_from_slice(&cname("b"));
    fs.call(op::RENAME, share, &body).unwrap();
    assert!(dir.0.join("sub/b").is_file() && !dir.0.join("a").exists());
    // The node follows the file.
    assert_eq!(fs.call(op::GETATTR, file, &[0; 16]).map(|r| Attr::parse(&r[16..]).size), Ok(4));
    assert_eq!(fs.lookup(sub, "b").unwrap().0, file);

    // RENAME_NOREPLACE refuses to overwrite.
    fs.create(share, "c").unwrap();
    let mut body = share.to_le_bytes().to_vec();
    body.extend_from_slice(&fuse::rename::NOREPLACE.to_le_bytes());
    body.extend_from_slice(&[0; 4]);
    body.extend_from_slice(&cname("c"));
    body.extend_from_slice(&cname("c2"));
    fs.call(op::RENAME2, share, &body).unwrap();
    fs.create(share, "d").unwrap();
    let mut clash = share.to_le_bytes().to_vec();
    clash.extend_from_slice(&fuse::rename::NOREPLACE.to_le_bytes());
    clash.extend_from_slice(&[0; 4]);
    clash.extend_from_slice(&cname("d"));
    clash.extend_from_slice(&cname("c2"));
    assert!(fs.call(op::RENAME2, share, &clash).is_err());

    fs.call(op::UNLINK, sub, &cname("b")).unwrap();
    assert!(!dir.0.join("sub/b").exists());
    assert_eq!(fs.call(op::GETATTR, file, &[0; 16]), Err(linux::ESTALE), "an unlinked node is stale");
    // ...but its open file still works, through the handle.
    let mut getattr_fh = 1u32.to_le_bytes().to_vec();
    getattr_fh.extend_from_slice(&[0; 4]);
    getattr_fh.extend_from_slice(&fh.to_le_bytes());
    assert!(fs.call(op::GETATTR, file, &getattr_fh).is_ok());

    assert_eq!(fs.call(op::RMDIR, share, &cname("sub")), Ok(Vec::new()));
    assert!(!dir.0.join("sub").exists());
}

#[test]
fn read_only_shares_refuse_changes() {
    let dir = TempDir::new("ro");
    std::fs::write(dir.0.join("keep"), b"original").unwrap();
    let mut fs = Fs::new(&[("ro", &dir.0, true)]);
    let (share, _) = fs.lookup(fuse::ROOT_ID, "ro").unwrap();
    let (file, _) = fs.lookup(share, "keep").unwrap();
    let fh = fs.open(file, 0).unwrap();
    assert_eq!(fs.read(file, fh, 0, 100).unwrap(), b"original");
    assert_eq!(fs.open(file, 1), Err(linux::EROFS), "open for writing");
    assert_eq!(fs.open(file, host::open_flag::TRUNC), Err(linux::EROFS), "truncate");
    assert_eq!(fs.write(file, fh, 0, b"x"), Err(linux::EROFS));
    assert_eq!(fs.create(share, "new"), Err(linux::EROFS));
    assert_eq!(fs.mkdir(share, "new"), Err(linux::EROFS));
    assert_eq!(fs.call(op::UNLINK, share, &cname("keep")), Err(linux::EROFS));
    assert_eq!(std::fs::read(dir.0.join("keep")).unwrap(), b"original");
}

#[test]
fn nothing_reaches_outside_the_share() {
    let outside = TempDir::new("outside");
    std::fs::write(outside.0.join("secret"), b"host only").unwrap();
    let dir = TempDir::new("jail");
    let mut fs = Fs::new(&[("share", &dir.0, false)]);
    let (share, _) = fs.lookup(fuse::ROOT_ID, "share").unwrap();

    // Names with a slash, or `..`, are refused outright.
    assert_eq!(fs.lookup(share, ".."), Err(linux::EINVAL));
    assert_eq!(fs.lookup(share, "../outside"), Err(linux::EINVAL));
    assert_eq!(fs.create(share, "a/b"), Err(linux::EINVAL));

    // A symlink pointing out (made by the guest, or already there) is a symlink: its target
    // is for the guest to resolve, and the host never follows it.
    let target = outside.0.join("secret");
    let mut body = cname("link");
    body.extend_from_slice(&cname(target.to_str().unwrap()));
    let link = u64_at(&fs.call(op::SYMLINK, share, &body).unwrap(), 0);
    assert_eq!(fs.call(op::READLINK, link, &[]).unwrap(), target.to_str().unwrap().as_bytes());
    let (_, attr) = fs.lookup(share, "link").unwrap();
    assert_eq!(attr.mode & host::S_IFMT, 0o120000, "seen as a symlink, not as the secret file");
    assert!(fs.open(link, 0).is_err(), "opening the link itself fails (O_NOFOLLOW)");
    let mut setattr = vec![0u8; 88];
    setattr[0..4].copy_from_slice(&fuse::fattr::SIZE.to_le_bytes());
    assert!(fs.call(op::SETATTR, link, &setattr).is_err(), "truncating through the link fails");
    assert_eq!(std::fs::read(&target).unwrap(), b"host only");

    std::os::unix::fs::symlink(&outside.0, dir.0.join("dirlink")).unwrap();
    let (dirlink, attr) = fs.lookup(share, "dirlink").unwrap();
    assert_eq!(attr.mode & host::S_IFMT, 0o120000);
    assert_eq!(fs.lookup(dirlink, "secret"), Err(linux::ENOTDIR), "can't look inside a symlinked directory");

    // Special files can't be opened, so the guest can't make the VMM block on one.
    let mut mknod = (0o010644u32).to_le_bytes().to_vec(); // S_IFIFO
    mknod.resize(16, 0);
    mknod.extend_from_slice(&cname("fifo"));
    assert_eq!(fs.call(op::MKNOD, share, &mknod), Err(linux::EPERM));
}

#[test]
fn forgetting_frees_nodes_and_unknown_requests_are_enosys() {
    let dir = TempDir::new("forget");
    std::fs::write(dir.0.join("f"), b"").unwrap();
    let mut fs = Fs::new(&[("share", &dir.0, false)]);
    let (share, _) = fs.lookup(fuse::ROOT_ID, "share").unwrap();
    let (f, _) = fs.lookup(share, "f").unwrap();
    fs.lookup(share, "f").unwrap();
    let mut forget = InHeader { opcode: op::FORGET, nodeid: f, ..Default::default() }.encode(8);
    forget.extend_from_slice(&1u64.to_le_bytes());
    assert!(fs.server.handle(&forget).is_none(), "FORGET has no reply");
    assert!(fs.server.nodes.contains_key(&f), "one lookup left");
    assert!(fs.server.handle(&forget).is_none());
    assert!(!fs.server.nodes.contains_key(&f), "all lookups forgotten");
    assert_eq!(fs.call(op::GETATTR, f, &[0; 16]), Err(linux::ESTALE));
    assert_eq!(fs.call(22 /* GETXATTR */, share, &[0; 8]), Err(linux::ENOSYS));
    assert!(fs.server.handle(&[0; 10]).is_none(), "too short for a header");
}
