//! virtio-gpu in 2D mode: the guest's display.
//!
//! The guest creates 2D resources (images) on the host, backs each with pages of its own
//! memory, draws into those pages, then asks the device to copy changed rectangles into the
//! resource (`TRANSFER_TO_HOST_2D`) and to show them (`RESOURCE_FLUSH`). The resource set as
//! scanout 0 is what the [`Screen`] shows; flushes copy into the screen's frame.
//!
//! When the host wants another resolution, the device raises a display event in its config
//! space; the guest then asks for the display info again and switches mode.
//!
//! The cursor queue's commands are accepted and ignored: the host's own pointer is shown,
//! and the absolute tablet (`input`) keeps the guest's in the same place.

use std::collections::HashMap;

use super::queue::Queue;
use super::{VirtioDevice, device_type};
use crate::display::Screen;
use crate::memory::GuestMemory;
use crate::snapshot::{self, StateReader, StateWriter};
use crate::{Error, Result};

/// The control queue's index.
pub const CONTROL: usize = 0;
/// The cursor queue's index.
pub const CURSOR: usize = 1;

const QUEUE_SIZE: u16 = 256;
/// Bytes of host memory all of a guest's resources may use together.
const MAX_RESOURCE_BYTES: u64 = 512 << 20;
/// The widest or tallest resource.
const MAX_DIMENSION: u32 = 16384;
/// The most backing pages one resource may have.
const MAX_BACKING_ENTRIES: u32 = 1 << 18;
/// The longest request read from a queue: attaching backing lists 16 bytes per page.
const MAX_REQUEST: usize = 16 + 24 + 16 * MAX_BACKING_ENTRIES as usize;

/// Command and response types.
mod cmd {
    pub const GET_DISPLAY_INFO: u32 = 0x0100;
    pub const RESOURCE_CREATE_2D: u32 = 0x0101;
    pub const RESOURCE_UNREF: u32 = 0x0102;
    pub const SET_SCANOUT: u32 = 0x0103;
    pub const RESOURCE_FLUSH: u32 = 0x0104;
    pub const TRANSFER_TO_HOST_2D: u32 = 0x0105;
    pub const RESOURCE_ATTACH_BACKING: u32 = 0x0106;
    pub const RESOURCE_DETACH_BACKING: u32 = 0x0107;
    pub const UPDATE_CURSOR: u32 = 0x0300;
    pub const MOVE_CURSOR: u32 = 0x0301;

    pub const OK_NODATA: u32 = 0x1100;
    pub const OK_DISPLAY_INFO: u32 = 0x1101;
    pub const ERR_UNSPEC: u32 = 0x1200;
    pub const ERR_OUT_OF_MEMORY: u32 = 0x1201;
    pub const ERR_INVALID_SCANOUT_ID: u32 = 0x1202;
    pub const ERR_INVALID_RESOURCE_ID: u32 = 0x1203;
    pub const ERR_INVALID_PARAMETER: u32 = 0x1205;
}

/// `virtio_gpu_ctrl_hdr.flags`: the guest wants a fence signalled when this completes.
const FLAG_FENCE: u32 = 1;
/// `events_read` bit: the display configuration changed.
const EVENT_DISPLAY: u32 = 1;
/// Size of `struct virtio_gpu_ctrl_hdr`.
const HEADER_LEN: usize = 24;
/// Scanouts the device reports (the protocol allows 16).
const MAX_SCANOUTS: usize = 16;

/// Pixel formats, as the byte offsets of red, green and blue in each 4-byte pixel.
fn channel_offsets(format: u32) -> Option<[usize; 3]> {
    Some(match format {
        1 | 2 => [2, 1, 0],    // B8G8R8A8, B8G8R8X8
        3 | 4 => [1, 2, 3],    // A8R8G8B8, X8R8G8B8
        67 | 134 => [0, 1, 2], // R8G8B8A8, R8G8B8X8
        68 | 121 => [3, 2, 1], // X8B8G8R8, A8B8G8R8
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Rect {
    fn parse(b: &[u8]) -> Rect {
        Rect { x: u32_at(b, 0), y: u32_at(b, 4), width: u32_at(b, 8), height: u32_at(b, 12) }
    }

    /// Whether it lies within a `width` × `height` image.
    fn fits(&self, width: u32, height: u32) -> bool {
        self.x.checked_add(self.width).is_some_and(|r| r <= width)
            && self.y.checked_add(self.height).is_some_and(|b| b <= height)
    }
}

fn u32_at(b: &[u8], offset: usize) -> u32 {
    b.get(offset..offset + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()))
}

fn u64_at(b: &[u8], offset: usize) -> u64 {
    b.get(offset..offset + 8).map_or(0, |s| u64::from_le_bytes(s.try_into().unwrap()))
}

/// A 2D resource: an image on the host, and the guest pages it's copied from.
struct Resource {
    format: u32,
    width: u32,
    height: u32,
    /// `width * height * 4` bytes in `format`.
    data: Vec<u8>,
    /// The guest pages backing it, as (address, length), and the offset of each.
    backing: Vec<(u64, u32)>,
    backing_offsets: Vec<u64>,
}

impl Resource {
    fn stride(&self) -> usize {
        self.width as usize * 4
    }

    /// Copy `buf.len()` bytes starting `offset` bytes into the backing.
    fn read_backing(&self, mem: &GuestMemory, offset: u64, buf: &mut [u8]) -> Result<()> {
        let mut entry = self.backing_offsets.partition_point(|&o| o <= offset).saturating_sub(1);
        let mut done = 0;
        let mut offset = offset;
        while done < buf.len() {
            let Some(&(addr, len)) = self.backing.get(entry) else {
                return Err(Error::Guest("virtio-gpu: transfer reads past the resource's backing".into()));
            };
            let within = offset - self.backing_offsets[entry];
            let n = ((len as u64 - within) as usize).min(buf.len() - done);
            mem.read(addr + within, &mut buf[done..done + n])?;
            done += n;
            offset += n as u64;
            entry += 1;
        }
        Ok(())
    }
}

/// What scanout 0 shows.
#[derive(Clone, Copy, Debug, Default)]
struct Scanout {
    resource: u32,
    rect: Rect,
}

/// A virtio GPU with one scanout, drawing into a [`Screen`].
pub struct Gpu {
    screen: Screen,
    has_ramfb: bool,
    resources: HashMap<u32, Resource>,
    resource_bytes: u64,
    scanout: Scanout,
    events_read: u32,
}

impl Gpu {
    /// A GPU showing its scanout on `screen`.
    pub fn new(screen: Screen) -> Gpu {
        Self::with_display(screen, false)
    }

    pub(crate) fn with_display(screen: Screen, has_ramfb: bool) -> Gpu {
        // The window and its screen can survive a guest reboot.
        screen.set_gpu_active(false);
        Gpu {
            screen,
            has_ramfb,
            resources: HashMap::new(),
            resource_bytes: 0,
            scanout: Scanout::default(),
            events_read: 0,
        }
    }

    /// The host asked for a new resolution: raise a display event. The transport signals
    /// the config change.
    pub(crate) fn display_changed(&mut self) {
        self.events_read |= EVENT_DISPLAY;
    }

    /// Carry out one control command. Returns the response type and any payload after the
    /// header.
    fn command(&mut self, req: &[u8], mem: &GuestMemory) -> Result<(u32, Vec<u8>)> {
        let body = &req[HEADER_LEN..];
        Ok(match u32_at(req, 0) {
            cmd::GET_DISPLAY_INFO => {
                let (w, h) = self.screen.preferred_size();
                log::debug!("virtio-gpu: the guest asked for the display's size: {w}x{h}");
                (cmd::OK_DISPLAY_INFO, self.display_info())
            }
            cmd::RESOURCE_CREATE_2D => (self.create_2d(body), Vec::new()),
            cmd::RESOURCE_UNREF => (self.unref(u32_at(body, 0)), Vec::new()),
            cmd::SET_SCANOUT => (self.set_scanout(Rect::parse(body), u32_at(body, 16), u32_at(body, 20)), Vec::new()),
            cmd::RESOURCE_FLUSH => (self.flush(Rect::parse(body), u32_at(body, 16)), Vec::new()),
            cmd::TRANSFER_TO_HOST_2D => {
                (self.transfer(Rect::parse(body), u64_at(body, 16), u32_at(body, 24), mem)?, Vec::new())
            }
            cmd::RESOURCE_ATTACH_BACKING => (self.attach_backing(body, mem), Vec::new()),
            cmd::RESOURCE_DETACH_BACKING => (self.detach_backing(u32_at(body, 0)), Vec::new()),
            other => {
                log::debug!("virtio-gpu: unsupported command {other:#x}");
                (cmd::ERR_UNSPEC, Vec::new())
            }
        })
    }

    fn display_info(&self) -> Vec<u8> {
        let (width, height) = self.screen.preferred_size();
        let mut info = vec![0; MAX_SCANOUTS * 24];
        info[8..12].copy_from_slice(&width.to_le_bytes());
        info[12..16].copy_from_slice(&height.to_le_bytes());
        info[16..20].copy_from_slice(&1u32.to_le_bytes()); // enabled
        info
    }

    fn create_2d(&mut self, body: &[u8]) -> u32 {
        let (id, format, width, height) = (u32_at(body, 0), u32_at(body, 4), u32_at(body, 8), u32_at(body, 12));
        if id == 0 || self.resources.contains_key(&id) {
            return cmd::ERR_INVALID_RESOURCE_ID;
        }
        if channel_offsets(format).is_none() || width == 0 || height == 0 {
            return cmd::ERR_INVALID_PARAMETER;
        }
        if width > MAX_DIMENSION || height > MAX_DIMENSION {
            return cmd::ERR_INVALID_PARAMETER;
        }
        let bytes = width as u64 * height as u64 * 4;
        if self.resource_bytes + bytes > MAX_RESOURCE_BYTES {
            return cmd::ERR_OUT_OF_MEMORY;
        }
        self.resource_bytes += bytes;
        let data = vec![0; bytes as usize];
        self.resources
            .insert(id, Resource { format, width, height, data, backing: Vec::new(), backing_offsets: Vec::new() });
        cmd::OK_NODATA
    }

    fn unref(&mut self, id: u32) -> u32 {
        let Some(res) = self.resources.remove(&id) else { return cmd::ERR_INVALID_RESOURCE_ID };
        self.resource_bytes -= res.data.len() as u64;
        if self.scanout.resource == id {
            self.blank();
        }
        cmd::OK_NODATA
    }

    fn set_scanout(&mut self, rect: Rect, scanout: u32, id: u32) -> u32 {
        if scanout != 0 {
            return cmd::ERR_INVALID_SCANOUT_ID;
        }
        if id == 0 {
            self.blank();
            return cmd::OK_NODATA;
        }
        let Some(res) = self.resources.get(&id) else { return cmd::ERR_INVALID_RESOURCE_ID };
        if rect.width == 0 || rect.height == 0 || !rect.fits(res.width, res.height) {
            return cmd::ERR_INVALID_PARAMETER;
        }
        self.scanout = Scanout { resource: id, rect };
        // Show what the resource holds now; flushes keep it current.
        self.copy_to_screen(Rect { x: 0, y: 0, width: rect.width, height: rect.height });
        cmd::OK_NODATA
    }

    fn blank(&mut self) {
        self.scanout = Scanout::default();
        let mut frame = self.screen.frame();
        self.screen.set_gpu_active(false);
        *frame = crate::display::Frame::default();
        self.screen.changed();
    }

    fn flush(&mut self, rect: Rect, id: u32) -> u32 {
        let Some(res) = self.resources.get(&id) else { return cmd::ERR_INVALID_RESOURCE_ID };
        if !rect.fits(res.width, res.height) {
            return cmd::ERR_INVALID_PARAMETER;
        }
        if id == self.scanout.resource {
            // The flushed rectangle, in resource coordinates, made relative to the scanout.
            let s = self.scanout.rect;
            let x0 = rect.x.max(s.x);
            let y0 = rect.y.max(s.y);
            let x1 = (rect.x + rect.width).min(s.x + s.width);
            let y1 = (rect.y + rect.height).min(s.y + s.height);
            if x1 > x0 && y1 > y0 {
                self.copy_to_screen(Rect { x: x0 - s.x, y: y0 - s.y, width: x1 - x0, height: y1 - y0 });
            }
        }
        cmd::OK_NODATA
    }

    /// Copy `rect` (in scanout coordinates) of the scanout's resource into the screen's
    /// frame, converting to its pixel format.
    fn copy_to_screen(&mut self, mut rect: Rect) {
        let Some(res) = self.resources.get(&self.scanout.resource) else { return };
        let Some([r, g, b]) = channel_offsets(res.format) else { return };
        let s = self.scanout.rect;
        let mut frame = self.screen.frame();
        // After Plymouth releases the GPU, Linux can select an empty scanout
        // while its text console keeps drawing into the EFI framebuffer. Wait
        // for actual RGB content before taking over. Once active, the GPU can
        // still paint the screen black (e.g. for a screen lock).
        if self.has_ramfb && !self.screen.gpu_active() {
            let visible = (rect.y..rect.y + rect.height).any(|row| {
                let start = (s.y + row) as usize * res.stride() + (s.x + rect.x) as usize * 4;
                res.data[start..start + rect.width as usize * 4]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|p| p[r] | p[g] | p[b] != 0)
            });
            if !visible {
                return;
            }
            // Even a one-pixel flush must replace the entire firmware frame.
            rect = Rect { x: 0, y: 0, width: s.width, height: s.height };
        }
        self.screen.set_gpu_active(true);
        if (frame.width, frame.height) != (s.width, s.height) {
            frame.width = s.width;
            frame.height = s.height;
            frame.pixels.resize(s.width as usize * s.height as usize * 4, 0);
        }
        let frame_stride = frame.stride();
        for row in rect.y..rect.y + rect.height {
            let src = ((s.y + row) as usize * res.stride()) + (s.x + rect.x) as usize * 4;
            let dst = row as usize * frame_stride + rect.x as usize * 4;
            let src = &res.data[src..src + rect.width as usize * 4];
            let dst = &mut frame.pixels[dst..dst + rect.width as usize * 4];
            if [r, g, b] == [2, 1, 0] {
                dst.copy_from_slice(src);
            } else {
                for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0) {
                    d.copy_from_slice(&[s[b], s[g], s[r], 0xff]);
                }
            }
            // The guest's first picture of its own ends the host's splash.
            if self.screen.splash() && dst.as_chunks::<4>().0.iter().any(|px| crate::display::lit(px)) {
                self.screen.set_splash(false);
            }
        }
        self.screen.changed();
    }

    fn transfer(&mut self, rect: Rect, offset: u64, id: u32, mem: &GuestMemory) -> Result<u32> {
        let Some(res) = self.resources.get_mut(&id) else { return Ok(cmd::ERR_INVALID_RESOURCE_ID) };
        if !rect.fits(res.width, res.height) {
            return Ok(cmd::ERR_INVALID_PARAMETER);
        }
        if res.backing.is_empty() {
            return Ok(cmd::ERR_UNSPEC);
        }
        let stride = res.stride();
        let row_len = rect.width as usize * 4;
        let backing_len = res.backing_offsets.last().zip(res.backing.last()).map_or(0, |(&o, &(_, l))| o + l as u64);
        let mut data = std::mem::take(&mut res.data);
        let mut result = Ok(cmd::OK_NODATA);
        for row in 0..rect.height as usize {
            let src = offset + (stride * row) as u64;
            if src + row_len as u64 > backing_len {
                result = Ok(cmd::ERR_INVALID_PARAMETER);
                break;
            }
            let dst = (rect.y as usize + row) * stride + rect.x as usize * 4;
            if let Err(e) = res.read_backing(mem, src, &mut data[dst..dst + row_len]) {
                result = Err(e);
                break;
            }
        }
        res.data = data;
        result
    }

    fn attach_backing(&mut self, body: &[u8], mem: &GuestMemory) -> u32 {
        let (id, count) = (u32_at(body, 0), u32_at(body, 4));
        let Some(res) = self.resources.get_mut(&id) else { return cmd::ERR_INVALID_RESOURCE_ID };
        if count == 0 || count > MAX_BACKING_ENTRIES || body.len() < 8 + 16 * count as usize {
            return cmd::ERR_INVALID_PARAMETER;
        }
        let mut backing = Vec::with_capacity(count as usize);
        let mut offsets = Vec::with_capacity(count as usize);
        let mut total = 0u64;
        for i in 0..count as usize {
            let e = &body[8 + 16 * i..];
            let (addr, len) = (u64_at(e, 0), u32_at(e, 8));
            if len == 0 || !mem.contains(addr, len as u64) {
                return cmd::ERR_INVALID_PARAMETER;
            }
            backing.push((addr, len));
            offsets.push(total);
            total += len as u64;
        }
        res.backing = backing;
        res.backing_offsets = offsets;
        cmd::OK_NODATA
    }

    fn detach_backing(&mut self, id: u32) -> u32 {
        let Some(res) = self.resources.get_mut(&id) else { return cmd::ERR_INVALID_RESOURCE_ID };
        res.backing.clear();
        res.backing_offsets.clear();
        cmd::OK_NODATA
    }

    fn process_control(&mut self, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            let mut reader = chain.reader(mem);
            let len = reader.remaining().min(MAX_REQUEST);
            let mut req = vec![0; len];
            reader.read_exact(&mut req)?;
            let mut writer = chain.writer(mem);
            let written = if len < HEADER_LEN {
                log::debug!("virtio-gpu: {len}-byte request is shorter than its header");
                0
            } else {
                let (kind, payload) = self.command(&req, mem)?;
                let mut resp = vec![0; HEADER_LEN];
                resp[0..4].copy_from_slice(&kind.to_le_bytes());
                if u32_at(&req, 4) & FLAG_FENCE != 0 {
                    // Commands complete before they're returned, so a fence is already
                    // signalled: echo it back.
                    resp[4..8].copy_from_slice(&FLAG_FENCE.to_le_bytes());
                    resp[8..16].copy_from_slice(&req[8..16]);
                    resp[16..24].copy_from_slice(&req[16..24]);
                }
                resp.extend_from_slice(&payload);
                let n = resp.len().min(writer.remaining());
                writer.write_all(&resp[..n])?;
                n
            };
            queue.add_used(mem, chain.head, written as u32)?;
            used = true;
        }
        Ok(used)
    }

    fn process_cursor(&mut self, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        let mut used = false;
        while let Some(chain) = queue.pop(mem)? {
            let mut header = [0; 4];
            if chain.reader(mem).read_exact(&mut header).is_ok() {
                match u32::from_le_bytes(header) {
                    cmd::UPDATE_CURSOR | cmd::MOVE_CURSOR => {}
                    other => log::debug!("virtio-gpu: unsupported cursor command {other:#x}"),
                }
            }
            queue.add_used(mem, chain.head, 0)?;
            used = true;
        }
        Ok(used)
    }
}

impl VirtioDevice for Gpu {
    fn device_type(&self) -> u32 {
        device_type::GPU
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // events_read, events_clear, num_scanouts, num_capsets.
        let mut config = [0; 16];
        config[0..4].copy_from_slice(&self.events_read.to_le_bytes());
        config[8..12].copy_from_slice(&1u32.to_le_bytes());
        super::read_config_bytes(&config, offset, data);
    }

    fn write_config(&mut self, offset: u64, data: &[u8]) {
        // events_clear: the guest acknowledges events.
        if offset == 4 && data.len() == 4 {
            self.events_read &= !u32::from_le_bytes(data.try_into().unwrap());
        }
    }

    fn process_queue(&mut self, index: usize, queue: &mut Queue, mem: &GuestMemory) -> Result<bool> {
        match index {
            CONTROL => self.process_control(queue, mem),
            CURSOR => self.process_cursor(queue, mem),
            _ => Ok(false),
        }
    }

    fn reset(&mut self) {
        self.resources.clear();
        self.resource_bytes = 0;
        self.events_read = 0;
        self.blank();
    }

    fn config_changed(&mut self) {
        self.display_changed();
    }

    fn save(&self, w: &mut StateWriter) {
        w.str("virtio-gpu");
        w.u32(self.events_read);
        w.u32(self.scanout.resource);
        let s = self.scanout.rect;
        for v in [s.x, s.y, s.width, s.height] {
            w.u32(v);
        }
        let mut ids: Vec<&u32> = self.resources.keys().collect();
        ids.sort();
        w.u64(ids.len() as u64);
        for id in ids {
            let res = &self.resources[id];
            w.u32(*id);
            w.u32(res.format);
            w.u32(res.width);
            w.u32(res.height);
            w.bytes(&res.data);
            w.u64(res.backing.len() as u64);
            for &(addr, len) in &res.backing {
                w.u64(addr);
                w.u32(len);
            }
        }
    }

    fn restore(&mut self, r: &mut StateReader, mem: &GuestMemory) -> Result<()> {
        r.expect_tag("virtio-gpu")?;
        self.events_read = r.u32()?;
        let resource = r.u32()?;
        let rect = Rect { x: r.u32()?, y: r.u32()?, width: r.u32()?, height: r.u32()? };
        self.resources.clear();
        self.resource_bytes = 0;
        for _ in 0..r.count(20)? {
            let id = r.u32()?;
            let (format, width, height) = (r.u32()?, r.u32()?, r.u32()?);
            let data = r.bytes()?.to_vec();
            if channel_offsets(format).is_none()
                || width > MAX_DIMENSION
                || height > MAX_DIMENSION
                || data.len() as u64 != width as u64 * height as u64 * 4
            {
                return Err(snapshot::bad("a saved GPU resource is malformed"));
            }
            let mut backing = Vec::new();
            let mut offsets = Vec::new();
            let mut total = 0;
            for _ in 0..r.count(12)? {
                let (addr, len) = (r.u64()?, r.u32()?);
                if !mem.contains(addr, len as u64) {
                    return Err(snapshot::bad("a saved GPU resource is backed outside guest RAM"));
                }
                backing.push((addr, len));
                offsets.push(total);
                total += len as u64;
            }
            self.resource_bytes += data.len() as u64;
            self.resources.insert(id, Resource { format, width, height, data, backing, backing_offsets: offsets });
        }
        if resource != 0 && self.set_scanout(rect, 0, resource) != cmd::OK_NODATA {
            return Err(snapshot::bad("the saved GPU scanout doesn't match its resources"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::virtio::tests::{Driver, QUEUE};

    const REQ: u64 = QUEUE + 0x10000;
    const RESP: u64 = QUEUE + 0x20000;
    const PIXELS: u64 = QUEUE + 0x40000;

    /// Send one control command and return the response type and payload.
    fn send(gpu: &mut Gpu, d: &mut Driver, kind: u32, body: &[u8], resp_len: u32) -> (u32, Vec<u8>) {
        let mut req = vec![0; HEADER_LEN];
        req[0..4].copy_from_slice(&kind.to_le_bytes());
        req.extend_from_slice(body);
        d.mem.write(REQ, &req).unwrap();
        d.push(&[(REQ, req.len() as u32, false), (RESP, resp_len, true)]);
        assert!(gpu.process_queue(CONTROL, &mut d.queue, &d.mem).unwrap());
        let (_, len) = d.used().pop().unwrap();
        let mut resp = vec![0; len as usize];
        d.mem.read(RESP, &mut resp).unwrap();
        (u32_at(&resp, 0), resp[HEADER_LEN.min(resp.len())..].to_vec())
    }

    fn words(w: &[u32]) -> Vec<u8> {
        w.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn reports_the_preferred_display_size() {
        let screen = Screen::new(1280, 800);
        let mut gpu = Gpu::new(screen.clone());
        let mut d = Driver::new(&gpu);
        let (kind, info) = send(&mut gpu, &mut d, cmd::GET_DISPLAY_INFO, &[], 24 + 16 * 24);
        assert_eq!(kind, cmd::OK_DISPLAY_INFO);
        assert_eq!(&info[8..20], &words(&[1280, 800, 1])[..]);

        // A resize raises a display event until the guest clears it.
        gpu.config_changed();
        let mut cfg = [0; 4];
        gpu.read_config(0, &mut cfg);
        assert_eq!(u32::from_le_bytes(cfg), EVENT_DISPLAY);
        gpu.write_config(4, &EVENT_DISPLAY.to_le_bytes());
        gpu.read_config(0, &mut cfg);
        assert_eq!(u32::from_le_bytes(cfg), 0);
    }

    #[test]
    fn draws_a_resource_onto_the_screen() {
        let screen = Screen::new(640, 480);
        let mut gpu = Gpu::new(screen.clone());
        let mut d = Driver::new(&gpu);
        // A 4x2 XRGB resource (format 2: B8G8R8X8), backed by two 16-byte pieces.
        assert_eq!(send(&mut gpu, &mut d, cmd::RESOURCE_CREATE_2D, &words(&[7, 2, 4, 2]), 24).0, cmd::OK_NODATA);
        let mut attach = words(&[7, 2]);
        for i in 0..2u64 {
            attach.extend_from_slice(&(PIXELS + 0x100 * i).to_le_bytes());
            attach.extend_from_slice(&words(&[16, 0]));
        }
        assert_eq!(send(&mut gpu, &mut d, cmd::RESOURCE_ATTACH_BACKING, &attach, 24).0, cmd::OK_NODATA);
        let row0: Vec<u8> = (0..16).collect();
        let row1: Vec<u8> = (16..32).collect();
        d.mem.write(PIXELS, &row0).unwrap();
        d.mem.write(PIXELS + 0x100, &row1).unwrap();

        let mut transfer = words(&[0, 0, 4, 2]);
        transfer.extend_from_slice(&0u64.to_le_bytes());
        transfer.extend_from_slice(&words(&[7, 0]));
        assert_eq!(send(&mut gpu, &mut d, cmd::TRANSFER_TO_HOST_2D, &transfer, 24).0, cmd::OK_NODATA);
        let g = screen.generation();
        assert!(screen.splash(), "nothing of the guest's own yet");
        assert_eq!(send(&mut gpu, &mut d, cmd::SET_SCANOUT, &words(&[0, 0, 4, 2, 0, 7]), 24).0, cmd::OK_NODATA);
        assert!(screen.generation() > g);
        assert!(!screen.splash(), "the guest's first lit picture ends the splash");
        screen.with_frame(|f| {
            assert_eq!((f.width, f.height), (4, 2));
            assert_eq!(&f.pixels[..16], &row0[..]);
            assert_eq!(&f.pixels[16..], &row1[..]);
        });

        // Change one pixel and flush just it.
        d.mem.write(PIXELS + 0x100 + 4, &[0xaa; 4]).unwrap();
        assert_eq!(send(&mut gpu, &mut d, cmd::TRANSFER_TO_HOST_2D, &transfer, 24).0, cmd::OK_NODATA);
        assert_eq!(send(&mut gpu, &mut d, cmd::RESOURCE_FLUSH, &words(&[1, 1, 1, 1, 7, 0]), 24).0, cmd::OK_NODATA);
        screen.with_frame(|f| assert_eq!(&f.pixels[20..24], &[0xaa; 4]));

        assert_eq!(send(&mut gpu, &mut d, cmd::RESOURCE_UNREF, &words(&[7, 0]), 24).0, cmd::OK_NODATA);
        screen.with_frame(|f| assert_eq!(f.width, 0, "unref'ing the scanout's resource blanks it"));
    }

    #[test]
    fn empty_scanout_leaves_the_efi_console_visible_until_the_first_draw() {
        let screen = Screen::new(640, 480);
        let mut gpu = Gpu::with_display(screen.clone(), true);
        let full = Rect { x: 0, y: 0, width: 2, height: 1 };
        let right = Rect { x: 1, width: 1, ..full };
        gpu.create_2d(&words(&[1, 2, 2, 1]));
        // Plymouth displays an image, then disables its scanout.
        gpu.resources.get_mut(&1).unwrap().data[0] = 255;
        gpu.set_scanout(full, 0, 1);
        assert!(screen.gpu_active());
        gpu.set_scanout(full, 0, 0);
        *screen.frame() = crate::display::Frame { width: 1, height: 1, pixels: vec![42; 4] };
        let generation = screen.generation();

        // Linux selects a black XRGB buffer. The unused byte is not a colour.
        gpu.create_2d(&words(&[2, 4, 2, 1]));
        gpu.resources.get_mut(&2).unwrap().data[0] = 255;
        gpu.set_scanout(full, 0, 2);
        gpu.flush(full, 2);
        assert!(!screen.gpu_active());
        assert_eq!(screen.generation(), generation);
        screen.with_frame(|f| assert_eq!(f.pixels, [42; 4]));

        // A partial update takes over the whole frame, including the black left pixel.
        gpu.resources.get_mut(&2).unwrap().data[5] = 1;
        gpu.flush(right, 2);
        assert!(screen.gpu_active());
        screen.with_frame(|f| assert_eq!(f.pixels, [0, 0, 0, 255, 0, 0, 1, 255]));
        gpu.resources.get_mut(&2).unwrap().data[5] = 0;
        gpu.flush(right, 2);
        assert!(screen.gpu_active(), "an active desktop can still blank the screen");
    }

    #[test]
    fn black_scanout_is_valid_without_a_firmware_display() {
        let screen = Screen::new(640, 480);
        let mut gpu = Gpu::new(screen.clone());
        gpu.create_2d(&words(&[1, 2, 1, 1]));
        gpu.set_scanout(Rect { width: 1, height: 1, ..Rect::default() }, 0, 1);
        assert!(screen.gpu_active());
        screen.with_frame(|f| assert_eq!(f.pixels, [0; 4]));
    }

    #[test]
    fn converts_other_pixel_formats() {
        let screen = Screen::new(640, 480);
        let mut gpu = Gpu::new(screen.clone());
        let mut d = Driver::new(&gpu);
        send(&mut gpu, &mut d, cmd::RESOURCE_CREATE_2D, &words(&[1, 67, 1, 1]), 24); // R8G8B8A8
        let mut attach = words(&[1, 1]);
        attach.extend_from_slice(&PIXELS.to_le_bytes());
        attach.extend_from_slice(&words(&[4, 0]));
        send(&mut gpu, &mut d, cmd::RESOURCE_ATTACH_BACKING, &attach, 24);
        d.mem.write(PIXELS, &[0x11, 0x22, 0x33, 0x44]).unwrap();
        let mut transfer = words(&[0, 0, 1, 1]);
        transfer.extend_from_slice(&0u64.to_le_bytes());
        transfer.extend_from_slice(&words(&[1, 0]));
        send(&mut gpu, &mut d, cmd::TRANSFER_TO_HOST_2D, &transfer, 24);
        send(&mut gpu, &mut d, cmd::SET_SCANOUT, &words(&[0, 0, 1, 1, 0, 1]), 24);
        screen.with_frame(|f| assert_eq!(f.pixels, vec![0x33, 0x22, 0x11, 0xff]));
    }

    #[test]
    fn rejects_bad_requests() {
        let mut gpu = Gpu::new(Screen::new(640, 480));
        let mut d = Driver::new(&gpu);
        let create = |w: u32, h: u32, f: u32| words(&[3, f, w, h]);
        assert_eq!(send(&mut gpu, &mut d, cmd::RESOURCE_CREATE_2D, &create(0, 1, 2), 24).0, cmd::ERR_INVALID_PARAMETER);
        assert_eq!(
            send(&mut gpu, &mut d, cmd::RESOURCE_CREATE_2D, &create(1, 1, 99), 24).0,
            cmd::ERR_INVALID_PARAMETER
        );
        assert_eq!(
            send(&mut gpu, &mut d, cmd::RESOURCE_CREATE_2D, &create(16384, 16384, 2), 24).0,
            cmd::ERR_OUT_OF_MEMORY
        );
        assert_eq!(
            send(&mut gpu, &mut d, cmd::SET_SCANOUT, &words(&[0, 0, 1, 1, 0, 9]), 24).0,
            cmd::ERR_INVALID_RESOURCE_ID
        );
        assert_eq!(
            send(&mut gpu, &mut d, cmd::SET_SCANOUT, &words(&[0, 0, 1, 1, 3, 9]), 24).0,
            cmd::ERR_INVALID_SCANOUT_ID
        );
        send(&mut gpu, &mut d, cmd::RESOURCE_CREATE_2D, &create(4, 4, 2), 24);
        // Backing outside guest RAM, and a transfer with no backing.
        let mut attach = words(&[3, 1]);
        attach.extend_from_slice(&0x10u64.to_le_bytes());
        attach.extend_from_slice(&words(&[64, 0]));
        assert_eq!(send(&mut gpu, &mut d, cmd::RESOURCE_ATTACH_BACKING, &attach, 24).0, cmd::ERR_INVALID_PARAMETER);
        let mut transfer = words(&[0, 0, 4, 4]);
        transfer.extend_from_slice(&0u64.to_le_bytes());
        transfer.extend_from_slice(&words(&[3, 0]));
        assert_eq!(send(&mut gpu, &mut d, cmd::TRANSFER_TO_HOST_2D, &transfer, 24).0, cmd::ERR_UNSPEC);
        assert_eq!(send(&mut gpu, &mut d, 0x0999, &[], 24).0, cmd::ERR_UNSPEC);
    }
}
