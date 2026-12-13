//! A USB CD/DVD drive holding an ISO image: USB mass storage with the bulk-only transport,
//! speaking SCSI (MMC) as a read-only optical drive with 2048-byte sectors. EDK2 boots
//! installer ISOs from it, and Linux and Windows read them with their own drivers.
//!
//! The host sends a 31-byte command block wrapper (CBW) on the bulk OUT endpoint; the
//! device runs the SCSI command in it, returns any data on the bulk IN endpoint, then a
//! 13-byte status wrapper (CSW).

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

use super::usb::{Setup, Speed, Transfer, UsbDevice, device_descriptor, req, standard_request, string_descriptor};
use crate::snapshot::{self, StateReader, StateWriter};
use crate::{Error, Result};

/// Sector size of an optical disc.
const SECTOR: u64 = 2048;
/// "USBC" and "USBS".
const CBW_SIGNATURE: u32 = 0x4342_5355;
const CSW_SIGNATURE: u32 = 0x5342_5355;
/// The largest single READ the device serves at once (larger ones come back in pieces).
const MAX_READ: u64 = 1 << 20;

/// SCSI sense: key, additional sense code, qualifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sense(u8, u8, u8);

const NO_SENSE: Sense = Sense(0, 0, 0);
const INVALID_COMMAND: Sense = Sense(0x05, 0x20, 0x00);
const INVALID_FIELD: Sense = Sense(0x05, 0x24, 0x00);
const LBA_OUT_OF_RANGE: Sense = Sense(0x05, 0x21, 0x00);
const WRITE_PROTECTED: Sense = Sense(0x07, 0x27, 0x00);
const READ_ERROR: Sense = Sense(0x03, 0x11, 0x00);

enum State {
    /// Waiting for a CBW.
    Command,
    /// Sending a command's data: what's left, the tag, and the residue and status to report.
    DataIn { data: Vec<u8>, at: usize, tag: u32, residue: u32, status: u8 },
    /// Sending a READ's sectors, read from the image as the host takes them: the next byte
    /// of the image and how many bytes are left to send.
    Reading { offset: u64, left: u64, tag: u32, residue: u32 },
    /// Taking (and discarding) data the host insists on sending.
    DataOut { left: u32, tag: u32, status: u8 },
    /// The CSW to send.
    Status { tag: u32, residue: u32, status: u8 },
}

/// A read-only USB optical drive.
pub struct UsbCdrom {
    file: File,
    sectors: u64,
    configuration: u8,
    sense: Sense,
    state: State,
}

impl UsbCdrom {
    /// A drive holding the ISO image at `path`.
    pub fn open(path: &Path) -> Result<UsbCdrom> {
        let file_err = |source| Error::File { path: path.to_owned(), source };
        let file = File::open(path).map_err(file_err)?;
        let sectors = file.metadata().map_err(file_err)?.len() / SECTOR;
        Ok(UsbCdrom { file, sectors, configuration: 0, sense: NO_SENSE, state: State::Command })
    }

    fn config_descriptor() -> Vec<u8> {
        let mut d = vec![9, req::CONFIGURATION, 32, 0, 1, 1, 0, 0x80, 50];
        d.extend([9, 4, 0, 0, 2, 0x08, 0x06, 0x50, 0]); // mass storage, SCSI, bulk-only
        d.extend([7, 5, 0x81, 2, 0x00, 0x02, 0]); // bulk IN, 512 bytes
        d.extend([7, 5, 0x02, 2, 0x00, 0x02, 0]); // bulk OUT, 512 bytes
        d
    }

    /// The disc's profile: a CD if it fits on one, else a DVD.
    fn profile(&self) -> u16 {
        if self.sectors * SECTOR <= 700 << 20 { 0x0008 } else { 0x0010 }
    }

    /// Run SCSI command `cdb`; its data (for IN commands) or a sense to fail with.
    fn scsi(&mut self, cdb: &[u8], allocation: u32) -> std::result::Result<Vec<u8>, Sense> {
        match cdb[0] {
            0x00 | 0x1b | 0x1e | 0x35 | 0xbb => Ok(Vec::new()), // test unit ready, start/stop, lock, sync, speed
            0x03 => {
                // Request sense: fixed format, then the sense is cleared.
                let s = std::mem::replace(&mut self.sense, NO_SENSE);
                let mut d = vec![0u8; 18];
                d[0] = 0x70;
                d[2] = s.0;
                d[7] = 10;
                d[12] = s.1;
                d[13] = s.2;
                Ok(d)
            }
            0x12 => {
                if cdb[1] & 1 != 0 {
                    // Vital product data: the supported list and a serial number.
                    return match cdb[2] {
                        0x00 => Ok(vec![5, 0x00, 0, 2, 0x00, 0x80]),
                        0x80 => Ok([&[5u8, 0x80, 0, 8][..], b"FERRO001"].concat()),
                        _ => Err(INVALID_FIELD),
                    };
                }
                let mut d = vec![5, 0x80, 5, 2, 31, 0, 0, 0]; // CD/DVD, removable, SPC-3
                d.extend(b"Ferro   ");
                d.extend(b"Virtual DVD-ROM ");
                d.extend(b"1.0 ");
                Ok(d)
            }
            0x25 => {
                let last = self.sectors.saturating_sub(1) as u32;
                Ok([last.to_be_bytes(), (SECTOR as u32).to_be_bytes()].concat())
            }
            0x1a | 0x5a => {
                // Mode sense: a header saying the medium is write protected, no pages.
                Ok(if cdb[0] == 0x1a { vec![3, 0, 0x80, 0] } else { vec![0, 6, 0, 0x80, 0, 0, 0, 0] })
            }
            0x43 => {
                // Read TOC, format 0: one data track and the lead-out.
                let msf = cdb[1] & 2 != 0;
                let addr = |lba: u64| -> [u8; 4] {
                    if msf {
                        let f = lba + 150;
                        [0, (f / 75 / 60) as u8, (f / 75 % 60) as u8, (f % 75) as u8]
                    } else {
                        (lba as u32).to_be_bytes()
                    }
                };
                let mut d = vec![0, 18, 1, 1];
                d.extend([0, 0x14, 1, 0]);
                d.extend(addr(0));
                d.extend([0, 0x14, 0xaa, 0]);
                d.extend(addr(self.sectors));
                Ok(d)
            }
            0x46 => {
                // Get configuration: the header with the current profile.
                let mut d = vec![0, 0, 0, 4, 0, 0];
                d.extend(self.profile().to_be_bytes());
                Ok(d)
            }
            0x4a => {
                // Get event status notification (polled): media class, no change, present.
                Ok(vec![0, 6, 4, 0x10, 0, 0x02, 0, 0])
            }
            0x2a | 0xaa => Err(WRITE_PROTECTED),
            _ => {
                log::debug!("usb-storage: unsupported SCSI command {:#x} ({allocation} bytes)", cdb[0]);
                Err(INVALID_COMMAND)
            }
        }
    }

    fn csw(tag: u32, residue: u32, status: u8) -> Vec<u8> {
        let mut d = CSW_SIGNATURE.to_le_bytes().to_vec();
        d.extend(tag.to_le_bytes());
        d.extend(residue.to_le_bytes());
        d.push(status);
        d
    }

    fn command(&mut self, cbw: &[u8]) -> Transfer {
        if cbw.len() != 31 || u32::from_le_bytes(cbw[0..4].try_into().unwrap()) != CBW_SIGNATURE {
            return Transfer::Stall;
        }
        let tag = u32::from_le_bytes(cbw[4..8].try_into().unwrap());
        let length = u32::from_le_bytes(cbw[8..12].try_into().unwrap());
        let is_in = cbw[12] & 0x80 != 0;
        let cdb = &cbw[15..15 + (cbw[14] as usize).clamp(1, 16)];
        if !is_in && length > 0 {
            // Host-to-device data: only writes do that, and the disc is read only.
            self.sense = WRITE_PROTECTED;
            self.state = State::DataOut { left: length, tag, status: 1 };
            return Transfer::Data(Vec::new());
        }
        if matches!(cdb[0], 0x28 | 0xa8) {
            let lba = u32::from_be_bytes(cdb[2..6].try_into().unwrap()) as u64;
            let count = if cdb[0] == 0x28 {
                u16::from_be_bytes([cdb[7], cdb[8]]) as u64
            } else {
                u32::from_be_bytes(cdb[6..10].try_into().unwrap()) as u64
            };
            self.state = if lba.checked_add(count).is_none_or(|end| end > self.sectors) {
                self.sense = LBA_OUT_OF_RANGE;
                self.failed(tag, length, is_in)
            } else {
                let bytes = (count * SECTOR).min(length as u64);
                State::Reading { offset: lba * SECTOR, left: bytes, tag, residue: length - bytes as u32 }
            };
            return Transfer::Data(Vec::new());
        }
        self.state = match self.scsi(cdb, length) {
            Ok(mut data) if length > 0 => {
                let residue = length.saturating_sub(data.len() as u32);
                data.truncate(length as usize);
                State::DataIn { data, at: 0, tag, residue, status: 0 }
            }
            Ok(_) => State::Status { tag, residue: 0, status: 0 },
            Err(sense) => {
                self.sense = sense;
                self.failed(tag, length, is_in)
            }
        };
        Transfer::Data(Vec::new())
    }

    /// What follows a failed command: no data (if the host expects some), then a failed CSW.
    fn failed(&self, tag: u32, length: u32, is_in: bool) -> State {
        if length > 0 && is_in {
            State::DataIn { data: Vec::new(), at: 0, tag, residue: length, status: 1 }
        } else {
            State::Status { tag, residue: length, status: 1 }
        }
    }
}

impl UsbDevice for UsbCdrom {
    fn speed(&self) -> Speed {
        Speed::High
    }

    fn control(&mut self, setup: &Setup, _data: &[u8]) -> Transfer {
        if let Some(t) = standard_request(setup, &mut self.configuration, |kind, index| match kind {
            req::DEVICE => Some(device_descriptor(0, 64, 3, 0x0200)),
            req::CONFIGURATION => Some(Self::config_descriptor()),
            req::STRING => string_descriptor(index, &["Ferro", "Virtual DVD-ROM", "ferro-dvd-1"]),
            _ => None,
        }) {
            return t;
        }
        match (setup.request_type, setup.request) {
            (0xa1, 0xfe) => Transfer::Data(vec![0]), // get max LUN: one
            (0x21, 0xff) => {
                // Bulk-only mass storage reset.
                self.state = State::Command;
                Transfer::Data(Vec::new())
            }
            _ => Transfer::Stall,
        }
    }

    fn transfer_in(&mut self, ep: u8, max: usize) -> Transfer {
        if ep != 1 {
            return Transfer::Stall;
        }
        match std::mem::replace(&mut self.state, State::Command) {
            State::DataIn { data, at, tag, residue, status } => {
                let n = (data.len() - at).min(max);
                let chunk = data[at..at + n].to_vec();
                self.state = if at + n < data.len() {
                    State::DataIn { data, at: at + n, tag, residue, status }
                } else {
                    State::Status { tag, residue, status }
                };
                Transfer::Data(chunk)
            }
            State::Reading { offset, left, tag, residue } => {
                let n = left.min(max as u64).min(MAX_READ) as usize;
                let mut chunk = vec![0u8; n];
                if self.file.read_exact_at(&mut chunk, offset).is_err() {
                    self.sense = READ_ERROR;
                    self.state = State::Status { tag, residue: residue + left as u32, status: 1 };
                    return Transfer::Data(Vec::new());
                }
                self.state = if left > n as u64 {
                    State::Reading { offset: offset + n as u64, left: left - n as u64, tag, residue }
                } else {
                    State::Status { tag, residue, status: 0 }
                };
                Transfer::Data(chunk)
            }
            State::Status { tag, residue, status } => Transfer::Data(Self::csw(tag, residue, status)),
            other => {
                self.state = other;
                Transfer::Nak
            }
        }
    }

    fn transfer_out(&mut self, ep: u8, data: &[u8]) -> Transfer {
        if ep != 2 {
            return Transfer::Stall;
        }
        match std::mem::replace(&mut self.state, State::Command) {
            State::Command => self.command(data),
            State::DataOut { left, tag, status } => {
                let left = left.saturating_sub(data.len() as u32);
                self.state = if left > 0 {
                    State::DataOut { left, tag, status }
                } else {
                    State::Status { tag, residue: 0, status }
                };
                Transfer::Data(Vec::new())
            }
            other => {
                self.state = other;
                Transfer::Stall
            }
        }
    }

    fn reset(&mut self) {
        self.configuration = 0;
        self.state = State::Command;
        self.sense = NO_SENSE;
    }

    fn save(&self, w: &mut StateWriter) {
        w.u8(self.configuration);
        for b in [self.sense.0, self.sense.1, self.sense.2] {
            w.u8(b);
        }
        match &self.state {
            State::Command => w.u8(0),
            State::DataIn { data, at, tag, residue, status } => {
                w.u8(1);
                w.bytes(data);
                w.u64(*at as u64);
                w.u32(*tag);
                w.u32(*residue);
                w.u8(*status);
            }
            State::Reading { offset, left, tag, residue } => {
                w.u8(2);
                w.u64(*offset);
                w.u64(*left);
                w.u32(*tag);
                w.u32(*residue);
            }
            State::DataOut { left, tag, status } => {
                w.u8(3);
                w.u32(*left);
                w.u32(*tag);
                w.u8(*status);
            }
            State::Status { tag, residue, status } => {
                w.u8(4);
                w.u32(*tag);
                w.u32(*residue);
                w.u8(*status);
            }
        }
    }

    fn restore(&mut self, r: &mut StateReader) -> Result<()> {
        self.configuration = r.u8()?;
        self.sense = Sense(r.u8()?, r.u8()?, r.u8()?);
        self.state = match r.u8()? {
            0 => State::Command,
            1 => {
                let data = r.bytes()?.to_vec();
                let at = r.u64()? as usize;
                if at > data.len() {
                    return Err(snapshot::bad("a saved DVD transfer is past its data"));
                }
                State::DataIn { data, at, tag: r.u32()?, residue: r.u32()?, status: r.u8()? }
            }
            2 => State::Reading { offset: r.u64()?, left: r.u64()?, tag: r.u32()?, residue: r.u32()? },
            3 => State::DataOut { left: r.u32()?, tag: r.u32()?, status: r.u8()? },
            4 => State::Status { tag: r.u32()?, residue: r.u32()?, status: r.u8()? },
            _ => return Err(snapshot::bad("unknown saved DVD drive state")),
        };
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cbw(tag: u32, length: u32, is_in: bool, cdb: &[u8]) -> Vec<u8> {
        let mut c = CBW_SIGNATURE.to_le_bytes().to_vec();
        c.extend(tag.to_le_bytes());
        c.extend(length.to_le_bytes());
        c.push(if is_in { 0x80 } else { 0 });
        c.push(0);
        c.push(cdb.len() as u8);
        let mut block = [0u8; 16];
        block[..cdb.len()].copy_from_slice(cdb);
        c.extend(block);
        c
    }

    /// Run a command; its data and CSW status.
    fn run(dev: &mut UsbCdrom, tag: u32, length: u32, cdb: &[u8]) -> (Vec<u8>, u8, u32) {
        assert_eq!(dev.transfer_out(2, &cbw(tag, length, true, cdb)), Transfer::Data(Vec::new()));
        let mut data = Vec::new();
        loop {
            let Transfer::Data(chunk) = dev.transfer_in(1, 4096) else { panic!("stalled") };
            if chunk.len() == 13 && chunk[0..4] == CSW_SIGNATURE.to_le_bytes() {
                assert_eq!(u32::from_le_bytes(chunk[4..8].try_into().unwrap()), tag);
                return (data, chunk[12], u32::from_le_bytes(chunk[8..12].try_into().unwrap()));
            }
            data.extend(chunk);
        }
    }

    #[test]
    fn reads_an_iso_as_a_dvd_drive() {
        let path = std::env::temp_dir().join(format!("ferro-usbcd-{}", std::process::id()));
        let image: Vec<u8> = (0..8 * SECTOR as usize).map(|i| (i / SECTOR as usize) as u8).collect();
        std::fs::write(&path, &image).unwrap();
        let mut cd = UsbCdrom::open(&path).unwrap();
        let Transfer::Data(c) = cd.control(
            &Setup { request_type: 0x80, request: req::GET_DESCRIPTOR, value: 0x200, index: 0, length: 64 },
            &[],
        ) else {
            panic!()
        };
        assert_eq!((c.len(), c[9 + 5], c[9 + 7]), (32, 8, 0x50), "mass storage, bulk-only");

        let (inquiry, status, _) = run(&mut cd, 1, 36, &[0x12, 0, 0, 0, 36, 0]);
        assert_eq!((status, inquiry[0], &inquiry[16..31]), (0, 5, &b"Virtual DVD-ROM"[..]));
        let (cap, _, _) = run(&mut cd, 2, 8, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(cap, [0, 0, 0, 7, 0, 0, 8, 0], "last LBA 7, 2048-byte sectors");
        let (data, status, residue) = run(&mut cd, 3, 2 * SECTOR as u32, &[0x28, 0, 0, 0, 0, 3, 0, 0, 2, 0]);
        assert_eq!((status, residue), (0, 0));
        assert_eq!(&data[..], &image[3 * SECTOR as usize..5 * SECTOR as usize]);
        let (_, status, _) = run(&mut cd, 4, SECTOR as u32, &[0x28, 0, 0, 0, 0, 8, 0, 0, 1, 0]);
        assert_eq!(status, 1, "past the end");
        let (sense, _, _) = run(&mut cd, 5, 18, &[0x03, 0, 0, 0, 18, 0]);
        assert_eq!((sense[2], sense[12]), (0x05, 0x21), "LBA out of range");
        let (toc, _, _) = run(&mut cd, 6, 20, &[0x43, 0, 0, 0, 0, 0, 0, 0, 20, 0]);
        assert_eq!(&toc[16..20], &8u32.to_be_bytes(), "lead-out at the end");
        let (_, status, _) = run(&mut cd, 7, 0, &[0x00, 0, 0, 0, 0, 0]);
        assert_eq!(status, 0, "unit ready");
        let (_, status, _) = run(&mut cd, 8, 0, &[0xfd, 0, 0, 0, 0, 0]);
        assert_eq!(status, 1, "unknown command fails");
        let _ = std::fs::remove_file(&path);
    }
}
