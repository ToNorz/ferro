//! virtio-fs: a FUSE transport. Each request is one descriptor chain: the device-readable
//! buffers hold the FUSE request, the device-writable ones take the reply. Requests are
//! answered by a [`Server`], synchronously, on the vCPU thread that queued them.

use super::queue::Queue;
use super::{VirtioDevice, device_type};
use crate::Result;
use crate::fs::{FsSpec, MAX_TAG_LEN, Server};
use crate::memory::GuestMemory;
use crate::snapshot::{StateReader, StateWriter};

/// The high-priority queue (FORGET and INTERRUPT).
pub const HIPRIO: usize = 0;
/// The one request queue.
pub const REQUEST: usize = 1;

/// Entries in each queue.
const QUEUE_SIZE: u16 = 1024;
/// The longest request read: a maximum-size write plus headers.
const MAX_REQUEST: usize = crate::fs::server_max_request();

/// A virtio-fs device.
pub struct Fs {
    tag: [u8; MAX_TAG_LEN],
    server: Server,
}

impl Fs {
    /// A device for `spec`. The tag is cut to 36 bytes.
    pub fn new(spec: &FsSpec) -> Fs {
        let mut tag = [0; MAX_TAG_LEN];
        let n = spec.tag.len().min(MAX_TAG_LEN);
        tag[..n].copy_from_slice(&spec.tag.as_bytes()[..n]);
        Fs { tag, server: Server::new(&spec.dirs) }
    }
}

impl VirtioDevice for Fs {
    fn device_type(&self) -> u32 {
        device_type::FS
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // tag[36], num_request_queues.
        let mut config = [0; MAX_TAG_LEN + 4];
        config[..MAX_TAG_LEN].copy_from_slice(&self.tag);
        config[MAX_TAG_LEN..].copy_from_slice(&1u32.to_le_bytes());
        super::read_config_bytes(&config, offset, data);
    }

    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        if index > REQUEST {
            return Ok(false);
        }
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            let mut reader = chain.reader(mem);
            let mut req = vec![0; reader.remaining().min(MAX_REQUEST)];
            reader.read_exact(&mut req)?;
            let mut written = 0;
            if let Some(reply) = self.server.handle(&req) {
                let mut writer = chain.writer(mem);
                if reply.len() <= writer.remaining() {
                    writer.write_all(&reply)?;
                    written = reply.len();
                } else {
                    log::debug!("virtio-fs: a {}-byte reply doesn't fit in {} bytes", reply.len(), writer.remaining());
                }
            }
            queue.add_used(mem, chain.head, written as u32)?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        // The guest mounts again after a reset, with a fresh INIT that resets the server.
    }

    fn save(&self, w: &mut StateWriter) {
        self.server.save(w);
    }

    fn restore(&mut self, r: &mut StateReader, _mem: &GuestMemory) -> Result<()> {
        self.server.restore(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::tests::{Driver, QUEUE};
    use crate::fs::SharedDir;

    #[test]
    fn carries_requests_and_replies() {
        let dir = std::env::temp_dir();
        let spec =
            FsSpec { tag: "ferro".into(), dirs: vec![SharedDir { name: "tmp".into(), path: dir, read_only: true }] };
        let mut fs = Fs::new(&spec);
        let mut cfg = [0; 40];
        fs.read_config(0, &mut cfg);
        assert_eq!(&cfg[..6], b"ferro\0");
        assert_eq!(u32::from_le_bytes(cfg[36..].try_into().unwrap()), 1);

        // INIT, then a LOOKUP of the share in the root.
        let mut d = Driver::new(&fs);
        let (req, resp) = (QUEUE + 0x10000, QUEUE + 0x20000);
        let send = |d: &mut Driver, fs: &mut Fs, opcode: u32, nodeid: u64, body: &[u8], resp_len: u32| {
            let mut r = crate::fs::test_header(opcode, nodeid, body.len());
            r.extend_from_slice(body);
            d.mem.write(req, &r).unwrap();
            d.push(&[(req, r.len() as u32, false), (resp, resp_len, true)]);
            assert!(fs.process_queue(REQUEST, &mut d.queue, &d.mem).unwrap());
            let (_, len) = d.used().pop().unwrap();
            let mut out = vec![0; len as usize];
            d.mem.read(resp, &mut out).unwrap();
            out
        };
        let init: Vec<u8> = [7u32, 41, 0, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
        let out = send(&mut d, &mut fs, 26, 1, &init, 80);
        assert_eq!(out.len(), 16 + 64);
        assert_eq!(&out[4..8], &0i32.to_le_bytes(), "no error");
        let out = send(&mut d, &mut fs, 1, 1, b"tmp\0", 160);
        assert_eq!(out.len(), 16 + 128, "an entry");
        let out = send(&mut d, &mut fs, 1, 1, b"nope\0", 160);
        assert_eq!(i32::from_le_bytes(out[4..8].try_into().unwrap()), -2, "ENOENT");
    }
}
