//! Guest physical RAM.
//!
//! Modelled on QEMU's `system/memory.c` guest RAM MemoryRegion, but a plain
//! host allocation instead of `mmap`/`VirtualAlloc`: a `Vec<u8>` keeps the
//! core dependency-free and portable, and on Windows the WHPX backend maps
//! exactly this buffer with `WHvMapGpaRange`. A future `VirtualAlloc`-backed
//! variant only needs to change this type (large pages / hugepages).

use crate::error::{CoreError, CoreResult};

#[derive(Debug)]
pub struct GuestMemory {
    /// Over-allocated storage; the guest-visible window starts at `offset`
    /// so that `as_ptr()` is always 4 KiB-aligned. WHPX `WHvMapGpaRange`
    /// rejects unaligned host pointers with `E_INVALIDARG`, and a plain
    /// `Vec<u8>` only guarantees 1-byte alignment.
    storage: Vec<u8>,
    offset: usize,
    len: usize,
}

impl GuestMemory {
    /// Allocate `size` bytes of zeroed guest RAM. Size is rounded up by the
    /// caller to a whole MiB (WHPX GPA mappings want page-multiple sizes).
    pub fn new(size: usize) -> Self {
        const PAGE: usize = 4096;
        let mut storage = vec![0u8; size + PAGE];
        let base = storage.as_mut_ptr() as usize;
        let offset = (PAGE - (base % PAGE)) % PAGE;
        Self {
            storage,
            offset,
            len: size,
        }
    }

    fn data(&self) -> &[u8] {
        &self.storage[self.offset..self.offset + self.len]
    }

    fn data_mut(&mut self) -> &mut [u8] {
        &mut self.storage[self.offset..self.offset + self.len]
    }

    pub fn size(&self) -> u64 {
        self.len as u64
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Host pointer to the first byte (4 KiB-aligned, see struct docs).
    /// Used by the WHPX backend for `WHvMapGpaRange`. The buffer must not
    /// move while mapped (it lives inside `Machine`, which is not moved
    /// after mapping starts).
    #[allow(unsafe_code)]
    pub fn as_ptr(&self) -> *const u8 {
        // SAFETY: `self.offset < PAGE <= self.storage.len()`, so `add(self.offset)`
        // stays within the allocated `Vec<u8>` buffer.
        unsafe { self.storage.as_ptr().add(self.offset) }
    }

    #[allow(unsafe_code)]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        // SAFETY: `self.offset < PAGE <= self.storage.len()`, so `add(self.offset)`
        // stays within the allocated `Vec<u8>` buffer.
        unsafe { self.storage.as_mut_ptr().add(self.offset) }
    }

    pub fn contains(&self, addr: u64, len: usize) -> bool {
        let end = addr.checked_add(len as u64);
        matches!(end, Some(e) if e <= self.len as u64)
    }

    pub fn read_bytes(&self, addr: u64, buf: &mut [u8]) -> CoreResult<()> {
        if !self.contains(addr, buf.len()) {
            return Err(CoreError::OutOfBounds {
                addr,
                len: buf.len(),
                size: self.len as u64,
            });
        }
        let start = addr as usize;
        buf.copy_from_slice(&self.data()[start..start + buf.len()]);
        Ok(())
    }

    pub fn write_bytes(&mut self, addr: u64, buf: &[u8]) -> CoreResult<()> {
        if !self.contains(addr, buf.len()) {
            return Err(CoreError::OutOfBounds {
                addr,
                len: buf.len(),
                size: self.len as u64,
            });
        }
        let start = addr as usize;
        self.data_mut()[start..start + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    /// Read a little-endian unsigned integer of `size` bytes (1/2/4/8).
    pub fn read_uint(&self, addr: u64, size: u8) -> CoreResult<u64> {
        check_size(size)?;
        let mut tmp = [0u8; 8];
        self.read_bytes(addr, &mut tmp[..size as usize])?;
        Ok(u64::from_le_bytes(tmp))
    }

    /// Write the low `size` bytes of `val`, little-endian.
    pub fn write_uint(&mut self, addr: u64, size: u8, val: u64) -> CoreResult<()> {
        check_size(size)?;
        self.write_bytes(addr, &val.to_le_bytes()[..size as usize])
    }

    /// Load a legacy PC BIOS image so it ends exactly at the 1 MiB boundary
    /// (256 KiB SeaBIOS lands at `0xC0000..0x100000`, reset vector alias at
    /// `0xFFFF0`). Returns the GPA where the image was placed.
    pub fn load_legacy_bios(&mut self, image: &[u8]) -> CoreResult<u64> {
        const LEGACY_TOP: u64 = 0x10_0000;
        if (image.len() as u64) > LEGACY_TOP || (self.size() < LEGACY_TOP && !image.is_empty()) {
            return Err(CoreError::FirmwareTooLarge { len: image.len() });
        }
        let gpa = LEGACY_TOP - image.len() as u64;
        self.write_bytes(gpa, image)?;
        Ok(gpa)
    }
}

fn check_size(size: u8) -> CoreResult<()> {
    match size {
        1 | 2 | 4 | 8 => Ok(()),
        _ => Err(CoreError::InvalidAccessSize(size)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_write_uint_roundtrip() {
        let mut m = GuestMemory::new(1024);
        m.write_uint(0x10, 2, 0xBEEF).unwrap();
        m.write_uint(0x20, 8, 0x1122_3344_5566_7788).unwrap();
        assert_eq!(m.read_uint(0x10, 2).unwrap(), 0xBEEF);
        assert_eq!(m.read_uint(0x20, 8).unwrap(), 0x1122_3344_5566_7788);
        assert_eq!(m.read_uint(0x11, 1).unwrap(), 0xBE);
    }

    #[test]
    fn out_of_bounds_is_error() {
        let m = GuestMemory::new(64);
        assert!(m.read_uint(0x100, 4).is_err());
        assert!(m.read_uint(0, 3).is_err());
    }

    #[test]
    fn host_pointer_is_page_aligned() {
        // WHvMapGpaRange requires a page-aligned host address.
        for size in [4096usize, 1024 * 1024, 128 * 1024 * 1024] {
            let m = GuestMemory::new(size);
            assert_eq!(m.as_ptr() as usize % 4096, 0, "size {size}");
        }
    }

    #[test]
    fn legacy_bios_lands_at_top_of_1mib() {
        let mut m = GuestMemory::new(16 * 1024 * 1024);
        let img = vec![0xAAu8; 256 * 1024];
        let gpa = m.load_legacy_bios(&img).unwrap();
        assert_eq!(gpa, 0xC0000);
        // Reset vector 0xFFFF0 is the last 16 bytes of the image.
        assert_eq!(m.read_uint(0xFFFF0, 1).unwrap(), 0xAA);
    }
}
