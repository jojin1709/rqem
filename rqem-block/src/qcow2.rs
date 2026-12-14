//! qcow2 reading and copy-on-write allocation.
//!
//! Field layout and flag masks follow `qemu-master/block/qcow2.h`
//! (`QCowHeader`, `L1E_OFFSET_MASK`, `L2E_OFFSET_MASK`) and the on-disk
//! spec in `docs/interop/qcow2.txt`. All multi-byte fields are big-endian.
//!
//! Writes: allocated standard clusters are written in place; writes to
//! unallocated clusters allocate a new data cluster (appended at EOF,
//! zero-padded), allocating a new L2 table first when the L1 entry is
//! empty. New clusters get refcount 1 via the refcount table/block
//! machinery (blocks are allocated on demand; growing the refcount
//! *table* itself beyond its initial clusters is rejected — see
//! `set_cluster_refcount`). Compressed clusters and external data files
//! are rejected on open.

use crate::{BlockDevice, BlockError, BlockResult};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

const QCOW_MAGIC: u32 = 0x5146_49FB;
const L1E_OFFSET_MASK: u64 = 0x00FF_FFFF_FFFF_FE00;
const OFLAG_COPIED: u64 = 1 << 63;
const OFLAG_COMPRESSED: u64 = 1 << 62;
const OFLAG_ZERO: u64 = 1 << 0;

/// Parsed on-disk header (`QCowHeader` in qcow2.h).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Qcow2Header {
    pub version: u32,
    pub backing_file_offset: u64,
    pub backing_file_size: u32,
    pub cluster_bits: u32,
    pub virtual_size: u64,
    pub crypt_method: u32,
    pub l1_size: u32,
    pub l1_table_offset: u64,
    pub refcount_table_offset: u64,
    pub refcount_table_clusters: u32,
    pub refcount_order: u32,
    pub incompatible_features: u64,
    pub compression_type: u8,
}

impl Qcow2Header {
    pub fn cluster_size(&self) -> u64 {
        1u64 << self.cluster_bits
    }
    /// Entries per L1/L2 table cluster (standard 8-byte entries).
    pub fn entries_per_cluster(&self) -> u64 {
        self.cluster_size() / 8
    }
    /// Bits per refcount entry (2^refcount_order; 0 in header means 4).
    pub fn refcount_bits(&self) -> u32 {
        let order = if self.refcount_order == 0 {
            4
        } else {
            self.refcount_order
        };
        1u32 << order
    }
}

pub struct Qcow2Image {
    file: Mutex<std::fs::File>,
    header: Qcow2Header,
    writable: bool,
}

fn be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]).swap_bytes()
}
fn be_u64(b: &[u8], off: usize) -> u64 {
    u64::from_be_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

impl Qcow2Image {
    pub fn open(path: &Path) -> BlockResult<Self> {
        Self::open_inner(path, true)
    }

    pub fn open_readonly(path: &Path) -> BlockResult<Self> {
        Self::open_inner(path, false)
    }

    fn open_inner(path: &Path, writable: bool) -> BlockResult<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        if writable {
            opts.write(true);
        }
        let file = opts.open(path)?;
        let img = Self {
            file: Mutex::new(file),
            header: Qcow2Header {
                version: 0,
                backing_file_offset: 0,
                backing_file_size: 0,
                cluster_bits: 0,
                virtual_size: 0,
                crypt_method: 0,
                l1_size: 0,
                l1_table_offset: 0,
                refcount_table_offset: 0,
                refcount_table_clusters: 0,
                refcount_order: 0,
                incompatible_features: 0,
                compression_type: 0,
            },
            writable,
        };
        let header = img.read_header()?;
        Ok(Self { header, ..img })
    }

    pub fn header(&self) -> &Qcow2Header {
        &self.header
    }

    fn read_header(&self) -> BlockResult<Qcow2Header> {
        let mut b = [0u8; 128];
        {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(0))?;
            f.read_exact(&mut b)?;
        }
        let magic = be_u32(&b, 0);
        if magic != QCOW_MAGIC {
            return Err(BlockError::BadMagic { found: magic });
        }
        let version = be_u32(&b, 4);
        if version != 2 && version != 3 {
            return Err(BlockError::UnsupportedVersion(version));
        }
        let incompatible = if version >= 3 { be_u64(&b, 72) } else { 0 };
        if incompatible & !0b1001 != 0 {
            return Err(BlockError::UnsupportedFeature(
                "incompatible_features beyond dirty/compression-type",
            ));
        }
        let crypt = be_u32(&b, 32);
        if crypt != 0 {
            return Err(BlockError::UnsupportedFeature("encrypted qcow2 image"));
        }
        let backing_file_offset = be_u64(&b, 8);
        let backing_file_size = be_u32(&b, 16);
        if backing_file_offset != 0 || backing_file_size != 0 {
            return Err(BlockError::UnsupportedFeature(
                "qcow2 backing files are not supported",
            ));
        }
        let refcount_order = if version >= 3 { be_u32(&b, 96) } else { 0 };
        if refcount_order != 0 && !(3..=4).contains(&refcount_order) {
            return Err(BlockError::UnsupportedFeature(
                "refcount_order must be 0, 3 (8-bit), or 4 (16-bit)",
            ));
        }
        let cluster_bits = be_u32(&b, 20);
        if !(9..=21).contains(&cluster_bits) {
            return Err(BlockError::UnsupportedFeature(
                "cluster_bits out of range 9..=21",
            ));
        }
        Ok(Qcow2Header {
            version,
            backing_file_offset,
            backing_file_size,
            cluster_bits,
            virtual_size: be_u64(&b, 24),
            crypt_method: crypt,
            l1_size: be_u32(&b, 36),
            l1_table_offset: be_u64(&b, 40),
            refcount_table_offset: be_u64(&b, 48),
            refcount_table_clusters: be_u32(&b, 56),
            refcount_order,
            incompatible_features: incompatible,
            compression_type: if version >= 3 { b[104] } else { 0 },
        })
    }

    fn read_be_u64_at(&self, host_off: u64) -> BlockResult<u64> {
        let mut buf = [0u8; 8];
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(host_off))?;
        f.read_exact(&mut buf)?;
        Ok(u64::from_be_bytes(buf))
    }

    fn write_be_u64_at(&self, host_off: u64, val: u64) -> BlockResult<()> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(host_off))?;
        f.write_all(&val.to_be_bytes())?;
        Ok(())
    }

    /// Host offset of the data cluster backing `guest_off`, `Ok(None)` for
    /// unallocated/zero clusters.
    fn cluster_host_offset(&self, guest_off: u64) -> BlockResult<Option<u64>> {
        let h = &self.header;
        let guest_cluster = guest_off >> h.cluster_bits;
        let l2_entries = h.entries_per_cluster();
        let l1_index = guest_cluster / l2_entries;
        let l2_index = guest_cluster % l2_entries;
        if l1_index >= h.l1_size as u64 {
            return Ok(None);
        }
        let l1_entry = self.read_be_u64_at(h.l1_table_offset + l1_index * 8)?;
        let l2_table_off = l1_entry & L1E_OFFSET_MASK;
        if l2_table_off == 0 {
            return Ok(None);
        }
        let l2_entry = self.read_be_u64_at(l2_table_off + l2_index * 8)?;
        if l2_entry & OFLAG_COMPRESSED != 0 {
            return Err(BlockError::CompressedCluster {
                guest_offset: guest_off,
            });
        }
        if l2_entry & OFLAG_ZERO != 0 {
            return Ok(None);
        }
        let host_off = l2_entry & L1E_OFFSET_MASK;
        if host_off == 0 {
            return Ok(None);
        }
        Ok(Some(host_off))
    }

    // ---- allocation (copy-on-write) ----

    fn entries_per_refcount_block(&self) -> u64 {
        self.header.cluster_size() * 8 / self.header.refcount_bits() as u64
    }

    fn refcount_block_offset(&self, block_idx: u64) -> BlockResult<Option<u64>> {
        let h = &self.header;
        if h.refcount_table_offset == 0 {
            return Ok(None);
        }
        let entry = self.read_be_u64_at(h.refcount_table_offset + block_idx * 8)?;
        let off = entry & L1E_OFFSET_MASK;
        Ok(if off == 0 { None } else { Some(off) })
    }

    /// Current refcount of the cluster at `host_off` (0 if unallocated in
    /// the refcount structures).
    pub fn cluster_refcount(&self, host_off: u64) -> BlockResult<u16> {
        let bits = self.header.refcount_bits();
        let per_block = self.entries_per_refcount_block();
        let cluster_idx = host_off >> self.header.cluster_bits;
        let Some(block_off) = self.refcount_block_offset(cluster_idx / per_block)? else {
            return Ok(0);
        };
        let slot = cluster_idx % per_block;
        let entry_off = block_off + slot * (bits as u64 / 8);
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(entry_off))?;
        let v: u16 = if bits <= 8 {
            let mut b = [0u8; 1];
            f.read_exact(&mut b)?;
            b[0] as u16
        } else {
            let mut b = [0u8; 2];
            f.read_exact(&mut b)?;
            u16::from_be_bytes(b)
        };
        let _ = OFLAG_COPIED;
        Ok(v)
    }

    fn set_cluster_refcount(&self, host_off: u64, count: u16) -> BlockResult<()> {
        let h = &self.header;
        if h.refcount_table_offset == 0 {
            return Err(BlockError::UnsupportedFeature(
                "cannot allocate: image has no refcount table",
            ));
        }
        let bits = h.refcount_bits();
        let per_block = self.entries_per_refcount_block();
        let cluster_idx = host_off >> h.cluster_bits;
        let block_idx = cluster_idx / per_block;
        let slot = cluster_idx % per_block;

        let block_off = match self.refcount_block_offset(block_idx)? {
            Some(o) => o,
            None => {
                // Refcount table capacity: clusters * cluster_size / 8 entries.
                let capacity_blocks = h.refcount_table_clusters as u64 * (h.cluster_size() / 8);
                if block_idx >= capacity_blocks {
                    return Err(BlockError::UnsupportedFeature(
                        "refcount table full (growth not supported in v0.1)",
                    ));
                }
                let off = self.alloc_cluster()?;
                self.write_be_u64_at(h.refcount_table_offset + block_idx * 8, off | OFLAG_COPIED)?;
                off
            }
        };
        let entry_off = block_off + slot * (bits as u64 / 8);
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(entry_off))?;
        if bits <= 8 {
            f.write_all(&[count as u8])?;
        } else {
            f.write_all(&count.to_be_bytes())?;
        }
        Ok(())
    }

    /// Append a fresh zeroed cluster at EOF; returns its host offset.
    fn alloc_cluster(&self) -> BlockResult<u64> {
        let cs = self.header.cluster_size();
        let mut f = self.file.lock().unwrap();
        let len = f.metadata()?.len();
        let off = len.div_ceil(cs) * cs;
        f.seek(SeekFrom::Start(off))?;
        f.write_all(&vec![0u8; cs as usize])?;
        Ok(off)
    }

    /// Host offset of the cluster for `guest_off`, allocating L2 table /
    /// data cluster (and refcounts) as needed. Caller must have checked
    /// the image is writable.
    fn ensure_cluster_allocated(&self, guest_off: u64) -> BlockResult<u64> {
        let h = &self.header;
        let guest_cluster = guest_off >> h.cluster_bits;
        let l2_entries = h.entries_per_cluster();
        let l1_index = guest_cluster / l2_entries;
        let l2_index = guest_cluster % l2_entries;
        if l1_index >= h.l1_size as u64 {
            return Err(BlockError::OutOfRange {
                offset: guest_off,
                len: 1,
                size: h.virtual_size,
            });
        }
        let l1_slot = h.l1_table_offset + l1_index * 8;
        let l1_entry = self.read_be_u64_at(l1_slot)?;
        let mut l2_table_off = l1_entry & L1E_OFFSET_MASK;
        if l2_table_off == 0 {
            l2_table_off = self.alloc_cluster()?;
            self.set_cluster_refcount(l2_table_off, 1)?;
            self.write_be_u64_at(l1_slot, l2_table_off | OFLAG_COPIED)?;
        }
        let l2_slot = l2_table_off + l2_index * 8;
        let l2_entry = self.read_be_u64_at(l2_slot)?;
        if l2_entry & OFLAG_COMPRESSED != 0 {
            return Err(BlockError::CompressedCluster {
                guest_offset: guest_off,
            });
        }
        let host_off = l2_entry & L1E_OFFSET_MASK;
        if host_off != 0 {
            if l2_entry & OFLAG_ZERO != 0 {
                // Preallocated zero cluster: zero it on disk and clear OFLAG_ZERO.
                let cs = h.cluster_size() as usize;
                {
                    let mut f = self.file.lock().unwrap();
                    f.seek(SeekFrom::Start(host_off))?;
                    f.write_all(&vec![0u8; cs])?;
                }
                self.write_be_u64_at(l2_slot, host_off | OFLAG_COPIED)?;
            }
            return Ok(host_off);
        }
        let data_off = self.alloc_cluster()?;
        self.set_cluster_refcount(data_off, 1)?;
        self.write_be_u64_at(l2_slot, data_off | OFLAG_COPIED)?;
        Ok(data_off)
    }
}

impl BlockDevice for Qcow2Image {
    fn size_bytes(&self) -> u64 {
        self.header.virtual_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        let cluster_size = self.header.cluster_size() as usize;
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let within = (guest_off as usize) & (cluster_size - 1);
            let chunk = (buf.len() - done).min(cluster_size - within);
            match self.cluster_host_offset(guest_off)? {
                None => {
                    for b in &mut buf[done..done + chunk] {
                        *b = 0;
                    }
                }
                Some(host_off) => {
                    let mut f = self.file.lock().unwrap();
                    f.seek(SeekFrom::Start(host_off + within as u64))?;
                    f.read_exact(&mut buf[done..done + chunk])?;
                }
            }
            done += chunk;
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> BlockResult<()> {
        if !self.writable {
            return Err(BlockError::ReadOnly);
        }
        self.check_range(offset, buf.len())?;
        let cluster_size = self.header.cluster_size() as usize;
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let within = (guest_off as usize) & (cluster_size - 1);
            let chunk = (buf.len() - done).min(cluster_size - within);
            // COW: allocate L2/data clusters on demand (refcounts updated),
            // then write into the (now) allocated host cluster.
            let host_off = self.ensure_cluster_allocated(guest_off)?;
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(host_off + within as u64))?;
            f.write_all(&buf[done..done + chunk])?;
            done += chunk;
        }
        Ok(())
    }

    fn flush(&mut self) -> BlockResult<()> {
        self.file.lock().unwrap().sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlockDevice;

    /// Hand-built qcow2 (cluster_bits=16, 64 KiB clusters):
    ///   c0 header, c1 refcount table, c2 refcount block,
    ///   c3 L1 (2 entries), c4 L2, c5 data ("DATA" at guest 0).
    /// Refcounts for c0..c5 are 1 in the refcount block.
    fn make_image(path: &Path, virtual_size: u64) {
        let cs = 65536usize;
        let mut img = vec![0u8; cs * 6];
        let put32 =
            |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_be_bytes());
        let put64 =
            |b: &mut [u8], off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_be_bytes());
        put32(&mut img, 0, QCOW_MAGIC);
        put32(&mut img, 4, 3);
        put32(&mut img, 20, 16); // cluster_bits
        put64(&mut img, 24, virtual_size);
        put32(&mut img, 36, 2); // l1_size
        put64(&mut img, 40, (3 * cs) as u64); // l1 offset
        put64(&mut img, 48, cs as u64); // refcount table offset
        put32(&mut img, 56, 1); // refcount table clusters
        put32(&mut img, 96, 4); // refcount_order (16-bit)
        put32(&mut img, 100, 104); // header_length
                                   // Refcount table[0] -> block at 2*cs
        put64(&mut img, cs, (2 * cs) as u64 | OFLAG_COPIED);
        // Refcount block entries 0..6 = 1 (big-endian u16)
        for i in 0..6usize {
            img[2 * cs + i * 2..2 * cs + i * 2 + 2].copy_from_slice(&1u16.to_be_bytes());
        }
        // L1[0] -> L2 at 4*cs ; L1[1] unallocated
        put64(&mut img, 3 * cs, (4 * cs) as u64 | OFLAG_COPIED);
        // L2[0] -> data at 5*cs ; rest unallocated
        put64(&mut img, 4 * cs, (5 * cs) as u64 | OFLAG_COPIED);
        img[5 * cs..5 * cs + 4].copy_from_slice(b"DATA");
        std::fs::write(path, img).unwrap();
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rqem-{name}-{}.qcow2", std::process::id()))
    }

    fn l2_entry(path: &Path, l1_slot: usize, l2_slot: usize, cs: usize) -> u64 {
        let img = std::fs::read(path).unwrap();
        let l1 = u64::from_be_bytes(
            img[3 * cs + l1_slot * 8..3 * cs + l1_slot * 8 + 8]
                .try_into()
                .unwrap(),
        );
        let l2off = (l1 & L1E_OFFSET_MASK) as usize;
        if l2off == 0 {
            return 0;
        }
        u64::from_be_bytes(
            img[l2off + l2_slot * 8..l2off + l2_slot * 8 + 8]
                .try_into()
                .unwrap(),
        )
    }

    #[test]
    fn qcow2_header_and_reads() {
        let path = tmp("qcow2");
        make_image(&path, 200_000);
        let img = Qcow2Image::open(&path).unwrap();
        assert_eq!(img.size_bytes(), 200_000);
        assert_eq!(img.header().version, 3);
        assert_eq!(img.header().cluster_size(), 65536);
        assert_eq!(img.header().refcount_table_offset, 65536);
        let mut buf = [0u8; 4];
        img.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"DATA");
        img.read_at(65536, &mut buf).unwrap();
        assert_eq!(buf, [0, 0, 0, 0]);
        // Existing refcounts from our synthetic image.
        assert_eq!(img.cluster_refcount((5 * 65536) as u64).unwrap(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qcow2_cow_allocates_data_cluster() {
        let path = tmp("qcow2cow");
        make_image(&path, 0x2100_0000);
        let mut img = Qcow2Image::open(&path).unwrap();
        // Write to unallocated guest cluster 1 (offset 64 KiB).
        img.write_at(65536, b"COWD!").unwrap();
        let mut buf = [0u8; 5];
        img.read_at(65536, &mut buf).unwrap();
        assert_eq!(&buf, b"COWD!");
        // L2[1] now points at a fresh cluster with refcount 1, COPIED set.
        let e = l2_entry(&path, 0, 1, 65536);
        assert_ne!(e & L1E_OFFSET_MASK, 0);
        assert_ne!(e & OFLAG_COPIED, 0);
        assert_eq!(img.cluster_refcount(e & L1E_OFFSET_MASK).unwrap(), 1);
        // Allocated-cluster write still works in place.
        img.write_at(0, b"WXYZ").unwrap();
        let mut b4 = [0u8; 4];
        img.read_at(0, &mut b4).unwrap();
        assert_eq!(&b4, b"WXYZ");
        // Spanning write: allocated -> newly allocated boundary.
        img.write_at(65530, b"0123456789AB").unwrap();
        let mut b12 = [0u8; 12];
        img.read_at(65530, &mut b12).unwrap();
        assert_eq!(&b12, b"0123456789AB");
        img.flush().unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qcow2_cow_allocates_new_l2_table() {
        let path = tmp("qcow2l2");
        make_image(&path, 0x2100_0000);
        let mut img = Qcow2Image::open(&path).unwrap();
        // Guest cluster 8192 -> L1 index 1 (second L2 table, unallocated).
        let off = 8192u64 * 65536;
        img.write_at(off, b"L2NEW").unwrap();
        let mut buf = [0u8; 5];
        img.read_at(off, &mut buf).unwrap();
        assert_eq!(&buf, b"L2NEW");
        let e = l2_entry(&path, 1, 0, 65536);
        assert_ne!(e & L1E_OFFSET_MASK, 0);
        assert_eq!(img.cluster_refcount(e & L1E_OFFSET_MASK).unwrap(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qcow2_readonly_rejects_writes() {
        let path = tmp("qcow2ro");
        make_image(&path, 200_000);
        let mut img = Qcow2Image::open_readonly(&path).unwrap();
        let mut buf = [0u8; 4];
        img.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"DATA");
        assert!(matches!(img.write_at(0, b"no"), Err(BlockError::ReadOnly)));
        let _ = std::fs::remove_file(path);
    }
}
