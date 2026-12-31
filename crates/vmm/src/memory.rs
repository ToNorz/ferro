//! Guest RAM: one anonymous host mapping, seen by the guest at a fixed physical address.
//!
//! The guest writes to this memory concurrently with the VMM, so the VMM never holds Rust
//! references into it. Every access copies through raw pointers after a bounds check, and
//! guest-supplied addresses that fall outside RAM are an [`Error::GuestMemory`], never a
//! crash.

use std::ptr::{self, NonNull};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::hypervisor::hvf::{allocate_ram, deallocate_ram};
use crate::{Error, Result};

/// Guest RAM.
pub struct GuestMemory {
    host: NonNull<u8>,
    base: u64,
    size: u64,
}

// SAFETY: the mapping is plain memory owned by this struct for its whole life. Concurrent
// access is by copying through raw pointers, which is how guest memory is always shared:
// the guest itself writes to it from other threads (its vCPUs) at any time.
unsafe impl Send for GuestMemory {}
// SAFETY: as above; no method hands out references into the mapping.
unsafe impl Sync for GuestMemory {}

impl GuestMemory {
    /// Allocate `size` bytes of zeroed RAM for the guest to see at physical address `base`.
    /// Both must be multiples of the host page size, which Hypervisor.framework requires.
    pub fn new(base: u64, size: u64) -> Result<GuestMemory> {
        let page = page_size();
        if size == 0 || !size.is_multiple_of(page) || !base.is_multiple_of(page) {
            return Err(Error::Config(format!(
                "guest RAM at {base:#x}, {size:#x} bytes, isn't aligned to the {page:#x}-byte page size"
            )));
        }
        if base.checked_add(size).is_none() {
            return Err(Error::Config("guest RAM wraps past the top of the address space".into()));
        }
        let len = usize::try_from(size).map_err(|_| Error::Config("guest RAM is too large".into()))?;
        let host = allocate_ram(len)?;
        Ok(GuestMemory { host, base, size })
    }

    /// The first guest physical address of RAM.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// The size of RAM in bytes.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// One past the last guest physical address of RAM.
    pub fn end(&self) -> u64 {
        self.base + self.size
    }

    /// The host address of the start of RAM, for mapping it into the guest.
    pub fn host_address(&self) -> *mut u8 {
        self.host.as_ptr()
    }

    /// Whether `[addr, addr + len)` lies entirely in RAM.
    pub fn contains(&self, addr: u64, len: u64) -> bool {
        addr >= self.base && addr.checked_add(len).is_some_and(|end| end <= self.end())
    }

    /// A host pointer to `len` bytes at guest address `addr`, after a bounds check.
    fn host_ptr(&self, addr: u64, len: usize) -> Result<*mut u8> {
        if !self.contains(addr, len as u64) {
            return Err(Error::GuestMemory { addr, len: len as u64 });
        }
        // SAFETY: the range was just checked to lie inside the mapping.
        Ok(unsafe { self.host.as_ptr().add((addr - self.base) as usize) })
    }

    /// Copy guest memory at `addr` into `buf`.
    pub fn read(&self, addr: u64, buf: &mut [u8]) -> Result<()> {
        let src = self.host_ptr(addr, buf.len())?;
        // SAFETY: `src` covers `buf.len()` bytes of the mapping, which never overlaps `buf`.
        unsafe { ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), buf.len()) };
        Ok(())
    }

    /// Copy `data` into guest memory at `addr`.
    pub fn write(&self, addr: u64, data: &[u8]) -> Result<()> {
        let dst = self.host_ptr(addr, data.len())?;
        // SAFETY: `dst` covers `data.len()` bytes of the mapping, which never overlaps `data`.
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
        Ok(())
    }

    /// Set `len` bytes at `addr` to zero.
    pub fn zero(&self, addr: u64, len: usize) -> Result<()> {
        let dst = self.host_ptr(addr, len)?;
        // SAFETY: `dst` covers `len` bytes of the mapping.
        unsafe { ptr::write_bytes(dst, 0, len) };
        Ok(())
    }

    /// Give the host memory behind the whole host pages in `[addr, addr + len)` back to the
    /// system: the guest has said it doesn't need what's there (a balloon, or free page
    /// reporting). The pages stay mapped; touched again, they read as zeros (or, if the system
    /// hadn't needed them yet, as before). Returns how many bytes were given back.
    pub fn discard(&self, addr: u64, len: u64) -> Result<u64> {
        if !self.contains(addr, len) {
            return Err(Error::GuestMemory { addr, len });
        }
        let page = page_size();
        let start = addr.next_multiple_of(page);
        let end = (addr + len) / page * page;
        if end <= start {
            return Ok(0);
        }
        let host = self.host_ptr(start, (end - start) as usize)?;
        #[cfg(target_os = "macos")]
        let advice = libc::MADV_FREE_REUSABLE;
        #[cfg(not(target_os = "macos"))]
        let advice = libc::MADV_DONTNEED;
        // SAFETY: the range is whole pages inside the mapping; the advice only drops their
        // contents, which nothing holds references into.
        if unsafe { libc::madvise(host.cast(), (end - start) as usize, advice) } != 0 {
            return Err(Error::Os { context: "giving guest memory back", source: std::io::Error::last_os_error() });
        }
        Ok(end - start)
    }

    /// Read a little-endian `u16`.
    pub fn read_u16(&self, addr: u64) -> Result<u16> {
        let mut b = [0; 2];
        self.read(addr, &mut b)?;
        Ok(u16::from_le_bytes(b))
    }

    /// Read a little-endian `u32`.
    pub fn read_u32(&self, addr: u64) -> Result<u32> {
        let mut b = [0; 4];
        self.read(addr, &mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    /// Read a little-endian `u64`.
    pub fn read_u64(&self, addr: u64) -> Result<u64> {
        let mut b = [0; 8];
        self.read(addr, &mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    /// Write a little-endian `u16`.
    pub fn write_u16(&self, addr: u64, value: u16) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }

    /// Write a little-endian `u32`.
    pub fn write_u32(&self, addr: u64, value: u32) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }

    /// Write a little-endian `u64`.
    pub fn write_u64(&self, addr: u64, value: u64) -> Result<()> {
        self.write(addr, &value.to_le_bytes())
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: the mapping was created in `new` with exactly this address and length, and
        // nothing can use it after drop. The backend unmaps it from the guest first.
        unsafe { deallocate_ram(self.host, self.size as usize) };
    }
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn allocate_ram(len: usize) -> Result<NonNull<u8>> {
    // SAFETY: an anonymous private mapping has no preconditions; the result is checked.
    let addr = unsafe {
        libc::mmap(ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANON, -1, 0)
    };
    if addr == libc::MAP_FAILED {
        return Err(Error::Os { context: "allocating guest RAM", source: std::io::Error::last_os_error() });
    }
    Ok(NonNull::new(addr.cast()).expect("mmap returned NULL without failing"))
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
unsafe fn deallocate_ram(host: NonNull<u8>, len: usize) {
    // SAFETY: the caller passes the original mapping after its last use.
    unsafe { libc::munmap(host.as_ptr().cast(), len) };
}

impl std::fmt::Debug for GuestMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GuestMemory({:#x}..{:#x})", self.base, self.end())
    }
}

/// The host's page size: 16 KiB on Apple Silicon, 4 KiB on most other machines.
pub fn page_size() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 { size as u64 } else { 4096 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x4000_0000;

    fn mem() -> GuestMemory {
        GuestMemory::new(BASE, 1 << 20).unwrap()
    }

    #[test]
    fn discarded_memory_takes_new_writes_and_only_whole_pages_go() {
        let page = page_size();
        let mem = GuestMemory::new(0x4000_0000, 8 * page).unwrap();
        mem.write(0x4000_0000, &vec![0xab; (8 * page) as usize]).unwrap();
        // Half a page either side of three whole pages: only the three go.
        assert_eq!(mem.discard(0x4000_0000 + page / 2, 4 * page).unwrap(), 3 * page);
        assert_eq!(mem.read_u32(0x4000_0000).unwrap(), 0xabab_abab, "a partial page is kept");
        // The guest uses the memory again: it holds what it's given.
        mem.write(0x4000_0000 + page, &vec![0x5a; page as usize]).unwrap();
        let mut back = vec![0; page as usize];
        mem.read(0x4000_0000 + page, &mut back).unwrap();
        assert!(back.iter().all(|&b| b == 0x5a));
        assert!(mem.discard(0x4000_0000 + 7 * page, 2 * page).is_err(), "past the end of RAM");
    }

    #[test]
    fn starts_zeroed_and_round_trips() {
        let m = mem();
        assert_eq!(m.read_u64(BASE).unwrap(), 0);
        m.write_u32(BASE + 8, 0xdead_beef).unwrap();
        assert_eq!(m.read_u32(BASE + 8).unwrap(), 0xdead_beef);
        assert_eq!(m.read_u16(BASE + 8).unwrap(), 0xbeef);
        m.write_u64(m.end() - 8, u64::MAX).unwrap();
        assert_eq!(m.read_u64(m.end() - 8).unwrap(), u64::MAX);
        m.zero(m.end() - 8, 8).unwrap();
        assert_eq!(m.read_u64(m.end() - 8).unwrap(), 0);
    }

    #[test]
    fn rejects_accesses_outside_ram() {
        let m = mem();
        assert!(matches!(m.read_u32(BASE - 4), Err(Error::GuestMemory { .. })));
        assert!(m.read_u32(m.end() - 2).is_err(), "straddles the end");
        assert!(m.write(u64::MAX - 1, &[0; 4]).is_err(), "wraps around");
        assert!(m.contains(BASE, 1 << 20) && !m.contains(BASE, (1 << 20) + 1));
    }

    #[test]
    fn rejects_unaligned_layouts() {
        assert!(GuestMemory::new(BASE, 100).is_err());
        assert!(GuestMemory::new(BASE + 1, 1 << 20).is_err());
        assert!(GuestMemory::new(BASE, 0).is_err());
    }
}
