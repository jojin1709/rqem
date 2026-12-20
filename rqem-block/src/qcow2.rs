//! qcow2 reading, copy-on-write allocation, refcount table growth, cluster reuse, and backing files.
//!
//! Field layout and flag masks follow the QEMU QCOW2 specification (`docs/interop/qcow2.txt`).
//! All multi-byte header and table fields are big-endian.
//!
//! Supported:
//! - QCOW2 v2 and v3 headers with strict bounds/alignment validation.
//! - `refcount_order` 3..=6 (8, 16, 32, and 64-bit refcounts; `0` in header = 4 / 16-bit).
//! - Dynamic refcount block allocation (including self-refcount) and refcount table growth.
//! - Cluster reuse (`refcount == 0` scan) and shared-cluster COW (`OFLAG_COPIED == 0` / `refcount > 1`).
//! - Read-only backing files (raw or qcow2, depth-capped to prevent cycles).
//!
//! Unsupported features (explicitly rejected on open or access):
//! - Sub-byte refcounts (`refcount_order < 3` when non-zero), encrypted images,
//!   writes to compressed clusters, and unknown `incompatible_features`.

use crate::{open_image_with_depth, BlockDevice, BlockError, BlockResult};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

const QCOW_MAGIC: u32 = 0x5146_49FB;
const L1E_OFFSET_MASK: u64 = 0x00FF_FFFF_FFFF_FE00;
const OFLAG_COPIED: u64 = 1 << 63;
const OFLAG_COMPRESSED: u64 = 1 << 62;
const OFLAG_ZERO: u64 = 1 << 0;

/// Cap L1 table at 32 MiB (4,194,304 entries) to avoid unbounded allocations from corrupt headers.
const MAX_L1_ENTRIES: u64 = 4 * 1024 * 1024;
/// Cap refcount table at 4096 clusters to avoid unbounded allocations from corrupt headers.
const MAX_REFCOUNT_TABLE_CLUSTERS: u64 = 4096;
/// Cap backing file path length at 4096 bytes.
const MAX_BACKING_FILE_SIZE: u32 = 4096;
/// Cap backing file chain depth to reject cyclic or excessively deep chains.
const MAX_BACKING_DEPTH: usize = 16;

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

    /// Bits per refcount entry (`2^refcount_order`; `0` in header means `4`, i.e. 16-bit).
    pub fn refcount_bits(&self) -> u32 {
        let order = if self.refcount_order == 0 {
            4
        } else {
            self.refcount_order
        };
        1u32 << order
    }

    pub fn refcount_bytes(&self) -> u64 {
        (self.refcount_bits() / 8) as u64
    }

    pub fn max_refcount(&self) -> u64 {
        match self.refcount_bits() {
            8 => u8::MAX as u64,
            16 => u16::MAX as u64,
            32 => u32::MAX as u64,
            _ => u64::MAX,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClusterRead {
    Host(u64),
    Compressed(u64),
    Zero,
    Unallocated,
}

pub struct Qcow2Image {
    file: Mutex<std::fs::File>,
    header: Qcow2Header,
    backing: Option<Box<dyn BlockDevice>>,
    writable: bool,
    next_free_cluster: u64,
}

fn be_u32(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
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
        Self::open_with_depth(path, true, 0)
    }

    pub fn open_readonly(path: &Path) -> BlockResult<Self> {
        Self::open_with_depth(path, false, 0)
    }

    pub(crate) fn open_with_depth(path: &Path, writable: bool, depth: usize) -> BlockResult<Self> {
        if depth > MAX_BACKING_DEPTH {
            return Err(BlockError::InvalidMetadata(format!(
                "backing file chain exceeds maximum depth ({MAX_BACKING_DEPTH})"
            )));
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        if writable {
            opts.write(true);
        }
        let mut file = opts.open(path)?;
        let (header, backing_rel) = Self::read_and_validate_header(&mut file)?;

        let backing = if let Some(rel) = backing_rel {
            let backing_path = if Path::new(&rel).is_absolute() {
                std::path::PathBuf::from(&rel)
            } else {
                path.parent().unwrap_or_else(|| Path::new(".")).join(&rel)
            };
            Some(open_image_with_depth(&backing_path, true, depth + 1)?)
        } else {
            None
        };

        Ok(Self {
            file: Mutex::new(file),
            header,
            backing,
            writable,
            next_free_cluster: 1,
        })
    }

    pub fn header(&self) -> &Qcow2Header {
        &self.header
    }

    fn file_len_locked(f: &std::fs::File) -> BlockResult<u64> {
        Ok(f.metadata()?.len())
    }

    fn read_compressed_cluster(&self, l2_entry: u64) -> BlockResult<Vec<u8>> {
        let cb = self.header.cluster_bits;
        let x = 62u32.checked_sub(cb.saturating_sub(8)).ok_or_else(|| {
            BlockError::InvalidMetadata("invalid cluster_bits for compressed cluster".into())
        })?;
        let offset_mask = (1u64 << x) - 1;
        let host_off = l2_entry & offset_mask;
        let sectors = ((l2_entry >> x) & ((1u64 << (62 - x)) - 1)) + 1;
        let comp_len = sectors.checked_mul(512).ok_or_else(|| {
            BlockError::InvalidMetadata("compressed cluster size overflow".into())
        })?;
        let file_len = self.file_len()?;
        let end = host_off.checked_add(comp_len).ok_or_else(|| {
            BlockError::InvalidMetadata("compressed cluster offset overflow".into())
        })?;
        if end > file_len {
            return Err(BlockError::InvalidMetadata(
                "compressed cluster extends past EOF".into(),
            ));
        }
        let mut comp = vec![0u8; comp_len as usize];
        {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(host_off))?;
            f.read_exact(&mut comp)?;
        }
        let cluster_size = self.header.cluster_size() as usize;
        let mut out = vec![0u8; cluster_size];
        let mut dec = flate2::read::DeflateDecoder::new(&comp[..]);
        let mut filled = 0usize;
        while filled < cluster_size {
            match dec.read(&mut out[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) => {
                    return Err(BlockError::InvalidMetadata(format!(
                        "deflate decompression failed: {e}"
                    )));
                }
            }
        }
        Ok(out)
    }

    fn file_len(&self) -> BlockResult<u64> {
        let f = self.file.lock().unwrap();
        Self::file_len_locked(&f)
    }

    fn read_and_validate_header(
        f: &mut std::fs::File,
    ) -> BlockResult<(Qcow2Header, Option<String>)> {
        let file_len = Self::file_len_locked(f)?;
        if file_len < 72 {
            return Err(BlockError::InvalidMetadata(format!(
                "truncated qcow2 header: {file_len} bytes (need >= 72)"
            )));
        }

        let mut b = [0u8; 128];
        f.seek(SeekFrom::Start(0))?;
        f.read_exact(&mut b[..72])?;

        let magic = be_u32(&b, 0);
        if magic != QCOW_MAGIC {
            return Err(BlockError::BadMagic { found: magic });
        }
        let version = be_u32(&b, 4);
        if version != 2 && version != 3 {
            return Err(BlockError::UnsupportedVersion(version));
        }

        let cluster_bits = be_u32(&b, 20);
        if !(9..=21).contains(&cluster_bits) {
            return Err(BlockError::UnsupportedFeature(
                "cluster_bits out of range 9..=21",
            ));
        }
        let cs = 1u64 << cluster_bits;

        let min_hdr_len: u64 = if version >= 3 {
            if file_len < 104 {
                return Err(BlockError::InvalidMetadata(format!(
                    "truncated qcow2 v3 header: {file_len} bytes (need >= 104)"
                )));
            }
            let to_read = (file_len.min(128) as usize) - 72;
            f.read_exact(&mut b[72..72 + to_read])?;
            let hlen = be_u32(&b, 100) as u64;
            if hlen < 104 || hlen > cs || hlen > file_len || !hlen.is_multiple_of(8) {
                return Err(BlockError::InvalidMetadata(format!(
                    "invalid v3 header_length {hlen}"
                )));
            }
            hlen
        } else {
            72
        };

        let incompatible = if version >= 3 { be_u64(&b, 72) } else { 0 };
        if incompatible & !0b1001 != 0 {
            return Err(BlockError::UnsupportedFeature(
                "incompatible_features beyond dirty/compression-type",
            ));
        }
        let compression_type = if version >= 3 && min_hdr_len > 104 {
            b[104]
        } else {
            0
        };
        if compression_type != 0 {
            return Err(BlockError::UnsupportedFeature(
                "non-zlib qcow2 compression_type",
            ));
        }

        let crypt = be_u32(&b, 32);
        if crypt != 0 {
            return Err(BlockError::UnsupportedFeature("encrypted qcow2 image"));
        }

        let refcount_order = if version >= 3 { be_u32(&b, 96) } else { 0 };
        if refcount_order != 0 && !(3..=6).contains(&refcount_order) {
            return Err(BlockError::UnsupportedFeature(
                "refcount_order must be 0 or 3..=6 (8..=64-bit)",
            ));
        }

        let virtual_size = be_u64(&b, 24);
        let l1_size = be_u32(&b, 36);
        let l1_table_offset = be_u64(&b, 40);
        let refcount_table_offset = be_u64(&b, 48);
        let refcount_table_clusters = be_u32(&b, 56);

        if (l1_size as u64) > MAX_L1_ENTRIES {
            return Err(BlockError::InvalidMetadata(format!(
                "l1_size {l1_size} exceeds maximum {MAX_L1_ENTRIES}"
            )));
        }
        if l1_size > 0 {
            if l1_table_offset < cs || !l1_table_offset.is_multiple_of(cs) {
                return Err(BlockError::InvalidMetadata(format!(
                    "l1_table_offset {l1_table_offset:#x} not aligned to cluster_size {cs:#x}"
                )));
            }
            let l1_bytes = (l1_size as u64)
                .checked_mul(8)
                .and_then(|n| l1_table_offset.checked_add(n))
                .ok_or_else(|| BlockError::InvalidMetadata("l1_table_offset overflow".into()))?;
            if l1_bytes > file_len {
                return Err(BlockError::InvalidMetadata(format!(
                    "l1 table end {l1_bytes:#x} exceeds file length {file_len:#x}"
                )));
            }
        }

        if (refcount_table_clusters as u64) > MAX_REFCOUNT_TABLE_CLUSTERS {
            return Err(BlockError::InvalidMetadata(format!(
                "refcount_table_clusters {refcount_table_clusters} exceeds maximum {MAX_REFCOUNT_TABLE_CLUSTERS}"
            )));
        }
        if refcount_table_clusters > 0 {
            if refcount_table_offset < cs || !refcount_table_offset.is_multiple_of(cs) {
                return Err(BlockError::InvalidMetadata(format!(
                    "refcount_table_offset {refcount_table_offset:#x} not aligned to cluster_size {cs:#x}"
                )));
            }
            let rt_end = (refcount_table_clusters as u64)
                .checked_mul(cs)
                .and_then(|n| refcount_table_offset.checked_add(n))
                .ok_or_else(|| {
                    BlockError::InvalidMetadata("refcount_table_offset overflow".into())
                })?;
            if rt_end > file_len {
                return Err(BlockError::InvalidMetadata(format!(
                    "refcount table end {rt_end:#x} exceeds file length {file_len:#x}"
                )));
            }
        }

        let backing_file_offset = be_u64(&b, 8);
        let backing_file_size = be_u32(&b, 16);
        let backing_rel = if backing_file_offset != 0 || backing_file_size != 0 {
            if backing_file_offset == 0 || backing_file_size == 0 {
                return Err(BlockError::InvalidMetadata(
                    "inconsistent backing_file_offset / backing_file_size".into(),
                ));
            }
            if backing_file_size > MAX_BACKING_FILE_SIZE {
                return Err(BlockError::InvalidMetadata(format!(
                    "backing_file_size {backing_file_size} exceeds maximum {MAX_BACKING_FILE_SIZE}"
                )));
            }
            let end = backing_file_offset
                .checked_add(backing_file_size as u64)
                .ok_or_else(|| {
                    BlockError::InvalidMetadata("backing_file_offset overflow".into())
                })?;
            if backing_file_offset < min_hdr_len || end > cs || end > file_len {
                return Err(BlockError::InvalidMetadata(format!(
                    "backing_file range {backing_file_offset:#x}..{end:#x} out of header cluster bounds"
                )));
            }
            let mut path_bytes = vec![0u8; backing_file_size as usize];
            f.seek(SeekFrom::Start(backing_file_offset))?;
            f.read_exact(&mut path_bytes)?;
            let s = std::str::from_utf8(&path_bytes).map_err(|_| {
                BlockError::InvalidMetadata("backing file path is not valid UTF-8".into())
            })?;
            if s.is_empty() || s.contains('\0') {
                return Err(BlockError::InvalidMetadata(
                    "backing file path is empty or contains NUL".into(),
                ));
            }
            Some(s.to_string())
        } else {
            None
        };

        Ok((
            Qcow2Header {
                version,
                backing_file_offset,
                backing_file_size,
                cluster_bits,
                virtual_size,
                crypt_method: crypt,
                l1_size,
                l1_table_offset,
                refcount_table_offset,
                refcount_table_clusters,
                refcount_order,
                incompatible_features: incompatible,
                compression_type,
            },
            backing_rel,
        ))
    }

    fn validate_cluster_offset(&self, off: u64, what: &str) -> BlockResult<()> {
        let cs = self.header.cluster_size();
        if off < cs || !off.is_multiple_of(cs) {
            return Err(BlockError::InvalidMetadata(format!(
                "{what} offset {off:#x} not aligned to cluster_size {cs:#x}"
            )));
        }
        let end = off
            .checked_add(cs)
            .ok_or_else(|| BlockError::InvalidMetadata(format!("{what} offset overflow")))?;
        let file_len = self.file_len()?;
        if end > file_len {
            return Err(BlockError::InvalidMetadata(format!(
                "{what} cluster {off:#x}..{end:#x} exceeds file length {file_len:#x}"
            )));
        }
        Ok(())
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

    fn write_be_u32_at(&self, host_off: u64, val: u32) -> BlockResult<()> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(host_off))?;
        f.write_all(&val.to_be_bytes())?;
        Ok(())
    }

    fn read_cluster(&self, host_off: u64) -> BlockResult<Vec<u8>> {
        self.validate_cluster_offset(host_off, "cluster read")?;
        let cs = self.header.cluster_size() as usize;
        let mut buf = vec![0u8; cs];
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(host_off))?;
        f.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn write_cluster(&self, host_off: u64, data: &[u8]) -> BlockResult<()> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(host_off))?;
        f.write_all(data)?;
        Ok(())
    }

    /// Resolve `guest_off` to host cluster offset, explicit zero, or unallocated.
    fn resolve_cluster_read(&self, guest_off: u64) -> BlockResult<ClusterRead> {
        let h = &self.header;
        if h.l1_table_offset == 0 || h.l1_size == 0 {
            return Ok(ClusterRead::Unallocated);
        }
        let guest_cluster = guest_off >> h.cluster_bits;
        let l2_entries = h.entries_per_cluster();
        let l1_index = guest_cluster / l2_entries;
        let l2_index = guest_cluster % l2_entries;
        if l1_index >= h.l1_size as u64 {
            return Ok(ClusterRead::Unallocated);
        }
        let l1_slot = h
            .l1_table_offset
            .checked_add(l1_index * 8)
            .ok_or_else(|| BlockError::InvalidMetadata("l1 slot overflow".into()))?;
        let l1_entry = self.read_be_u64_at(l1_slot)?;
        let l2_table_off = l1_entry & L1E_OFFSET_MASK;
        if l2_table_off == 0 {
            return Ok(ClusterRead::Unallocated);
        }
        self.validate_cluster_offset(l2_table_off, "L2 table")?;

        let l2_slot = l2_table_off
            .checked_add(l2_index * 8)
            .ok_or_else(|| BlockError::InvalidMetadata("l2 slot overflow".into()))?;
        let l2_entry = self.read_be_u64_at(l2_slot)?;
        if l2_entry & OFLAG_COMPRESSED != 0 {
            return Ok(ClusterRead::Compressed(l2_entry));
        }
        if l2_entry & OFLAG_ZERO != 0 {
            return Ok(ClusterRead::Zero);
        }
        let host_off = l2_entry & L1E_OFFSET_MASK;
        if host_off == 0 {
            return Ok(ClusterRead::Unallocated);
        }
        self.validate_cluster_offset(host_off, "data")?;
        Ok(ClusterRead::Host(host_off))
    }

    // ---- refcount management ----

    fn entries_per_refcount_block(&self) -> u64 {
        self.header.cluster_size() * 8 / self.header.refcount_bits() as u64
    }

    fn refcount_table_capacity(&self) -> u64 {
        (self.header.refcount_table_clusters as u64) * self.header.entries_per_cluster()
    }

    fn refcount_block_offset(&self, block_idx: u64) -> BlockResult<Option<u64>> {
        let h = &self.header;
        if h.refcount_table_offset == 0 || block_idx >= self.refcount_table_capacity() {
            return Ok(None);
        }
        let rt_slot = h
            .refcount_table_offset
            .checked_add(block_idx * 8)
            .ok_or_else(|| BlockError::InvalidMetadata("refcount table slot overflow".into()))?;
        let entry = self.read_be_u64_at(rt_slot)?;
        let off = entry & L1E_OFFSET_MASK;
        if off == 0 {
            return Ok(None);
        }
        self.validate_cluster_offset(off, "refcount block")?;
        Ok(Some(off))
    }

    fn read_refcount_entry(&self, block_off: u64, slot: u64) -> BlockResult<u64> {
        let rbytes = self.header.refcount_bytes();
        let entry_off = block_off + slot * rbytes;
        let mut buf = [0u8; 8];
        let slice = &mut buf[8 - rbytes as usize..8];
        {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(entry_off))?;
            f.read_exact(slice)?;
        }
        Ok(u64::from_be_bytes(buf))
    }

    fn write_refcount_entry(&self, block_off: u64, slot: u64, count: u64) -> BlockResult<()> {
        if count > self.header.max_refcount() {
            return Err(BlockError::InvalidMetadata(format!(
                "refcount {count} overflows {}-bit entry",
                self.header.refcount_bits()
            )));
        }
        let rbytes = self.header.refcount_bytes();
        let entry_off = block_off + slot * rbytes;
        let bytes = count.to_be_bytes();
        let slice = &bytes[8 - rbytes as usize..8];
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(entry_off))?;
        f.write_all(slice)?;
        Ok(())
    }

    /// Current refcount of the cluster at `host_off` (0 if unallocated in refcount structures).
    pub fn cluster_refcount(&self, host_off: u64) -> BlockResult<u64> {
        let cs = self.header.cluster_size();
        if !host_off.is_multiple_of(cs) {
            return Err(BlockError::InvalidMetadata(format!(
                "cluster_refcount offset {host_off:#x} not cluster-aligned"
            )));
        }
        let per_block = self.entries_per_refcount_block();
        let cluster_idx = host_off >> self.header.cluster_bits;
        let Some(block_off) = self.refcount_block_offset(cluster_idx / per_block)? else {
            return Ok(0);
        };
        self.read_refcount_entry(block_off, cluster_idx % per_block)
    }

    /// Append `count` contiguous zeroed clusters at EOF; returns the starting host offset.
    fn append_zeroed_clusters(&self, count: u64) -> BlockResult<u64> {
        let cs = self.header.cluster_size();
        let mut f = self.file.lock().unwrap();
        let len = f.metadata()?.len();
        let start = len.div_ceil(cs) * cs;
        let zeros = vec![0u8; cs as usize];
        f.seek(SeekFrom::Start(start))?;
        for _ in 0..count {
            f.write_all(&zeros)?;
        }
        Ok(start)
    }

    /// Grow the refcount table so it can index at least `min_block_idx`.
    ///
    /// Allocates contiguous clusters for the new table, copies existing entries,
    /// allocates and initializes any refcount blocks needed to self-refcount the
    /// new table and new blocks, atomically updates the on-disk header, and frees
    /// the old refcount table clusters.
    fn grow_refcount_table(&mut self, min_block_idx: u64) -> BlockResult<()> {
        let cs = self.header.cluster_size();
        let epc = self.header.entries_per_cluster();
        let per_block = self.entries_per_refcount_block();

        let old_rt_off = self.header.refcount_table_offset;
        let old_rt_clusters = self.header.refcount_table_clusters as u64;

        let needed_clusters = (min_block_idx + 1).div_ceil(epc);
        let mut new_rt_clusters = (old_rt_clusters.max(1)) * 2;
        while new_rt_clusters < needed_clusters {
            new_rt_clusters = new_rt_clusters.checked_mul(2).ok_or_else(|| {
                BlockError::InvalidMetadata("refcount table size overflow".into())
            })?;
        }
        if new_rt_clusters > MAX_REFCOUNT_TABLE_CLUSTERS {
            if needed_clusters <= MAX_REFCOUNT_TABLE_CLUSTERS {
                new_rt_clusters = needed_clusters;
            } else {
                return Err(BlockError::InvalidMetadata(format!(
                    "required refcount_table_clusters {needed_clusters} exceeds maximum {MAX_REFCOUNT_TABLE_CLUSTERS}"
                )));
            }
        }

        // Read existing refcount table contents.
        let mut rt_bytes = vec![0u8; (new_rt_clusters * cs) as usize];
        if old_rt_off != 0 && old_rt_clusters > 0 {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(old_rt_off))?;
            f.read_exact(&mut rt_bytes[..(old_rt_clusters * cs) as usize])?;
        }

        // Reserve contiguous clusters at EOF for the new refcount table.
        let new_rt_off = self.append_zeroed_clusters(new_rt_clusters)?;
        let rt_start_cluster = new_rt_off >> self.header.cluster_bits;
        let rt_end_cluster = rt_start_cluster + new_rt_clusters - 1;

        // Ensure refcount blocks exist for all clusters of the new refcount table
        // and for any new refcount blocks we allocate at EOF.
        let first_rb_idx = rt_start_cluster / per_block;
        let last_rb_idx = rt_end_cluster / per_block;
        // At most two distinct refcount blocks could be spanned unless new_rt_clusters > per_block,
        // so loop until every newly allocated refcount block is also covered.
        let mut new_blocks: Vec<(u64, u64)> = Vec::new();
        let mut max_covered_cluster = rt_end_cluster;
        let mut idx = first_rb_idx;
        while idx <= max_covered_cluster / per_block || idx <= last_rb_idx {
            let off_in_rt = (idx as usize) * 8;
            let existing = if off_in_rt + 8 <= rt_bytes.len() {
                be_u64(&rt_bytes, off_in_rt) & L1E_OFFSET_MASK
            } else {
                0
            };
            if existing == 0 && !new_blocks.iter().any(|&(bidx, _)| bidx == idx) {
                // If this block is beyond new_rt_clusters, expand (practically unreachable under MAX_REFCOUNT_TABLE_CLUSTERS).
                if idx >= new_rt_clusters * epc {
                    return Err(BlockError::InvalidMetadata(
                        "refcount table growth exceeded capacity".into(),
                    ));
                }
                let rb_off = self.append_zeroed_clusters(1)?;
                let rb_cluster = rb_off >> self.header.cluster_bits;
                rt_bytes[off_in_rt..off_in_rt + 8].copy_from_slice(&rb_off.to_be_bytes());
                new_blocks.push((idx, rb_off));
                if rb_cluster > max_covered_cluster {
                    max_covered_cluster = rb_cluster;
                }
            }
            idx += 1;
        }

        // Write the populated new refcount table to disk.
        {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(new_rt_off))?;
            f.write_all(&rt_bytes)?;
        }

        // Switch header to the new refcount table (on disk and in memory).
        self.write_be_u64_at(48, new_rt_off)?;
        self.write_be_u32_at(56, new_rt_clusters as u32)?;
        self.header.refcount_table_offset = new_rt_off;
        self.header.refcount_table_clusters = new_rt_clusters as u32;

        // Now mark refcount = 1 for every cluster of the new refcount table and every new refcount block.
        for c in rt_start_cluster..=rt_end_cluster {
            self.set_cluster_refcount_direct(c * cs, 1)?;
        }
        for &(_, rb_off) in &new_blocks {
            self.set_cluster_refcount_direct(rb_off, 1)?;
        }

        // Free old refcount table clusters so they can be reused.
        if old_rt_off != 0 && old_rt_clusters > 0 {
            for i in 0..old_rt_clusters {
                self.decrement_refcount(old_rt_off + i * cs)?;
            }
        }
        Ok(())
    }

    /// Set refcount assuming the refcount table is already large enough for `host_off`.
    fn set_cluster_refcount_direct(&mut self, host_off: u64, count: u64) -> BlockResult<()> {
        let cs = self.header.cluster_size();
        let per_block = self.entries_per_refcount_block();
        let cluster_idx = host_off >> self.header.cluster_bits;
        let block_idx = cluster_idx / per_block;
        let slot = cluster_idx % per_block;

        let block_off = match self.refcount_block_offset(block_idx)? {
            Some(o) => o,
            None => {
                // Allocate a new refcount block cluster and record it in the refcount table.
                let rb_off = self.append_zeroed_clusters(1)?;
                let rt_slot = self.header.refcount_table_offset + block_idx * 8;
                self.write_be_u64_at(rt_slot, rb_off)?;
                // Set the refcount of the new refcount block itself to 1!
                let rb_cluster = rb_off >> self.header.cluster_bits;
                let rb_block_idx = rb_cluster / per_block;
                let rb_slot = rb_cluster % per_block;
                if rb_block_idx == block_idx {
                    self.write_refcount_entry(rb_off, rb_slot, 1)?;
                } else {
                    if rb_block_idx >= self.refcount_table_capacity() {
                        self.grow_refcount_table(rb_block_idx)?;
                    }
                    self.set_cluster_refcount_direct(rb_cluster * cs, 1)?;
                }
                rb_off
            }
        };
        self.write_refcount_entry(block_off, slot, count)
    }

    /// Set refcount for `host_off`, allocating refcount blocks and growing the refcount table as needed.
    pub fn set_cluster_refcount(&mut self, host_off: u64, count: u64) -> BlockResult<()> {
        if self.header.refcount_table_offset == 0 {
            return Err(BlockError::UnsupportedFeature(
                "cannot allocate: image has no refcount table",
            ));
        }
        let cs = self.header.cluster_size();
        if host_off < cs || !host_off.is_multiple_of(cs) {
            return Err(BlockError::InvalidMetadata(format!(
                "refcount target {host_off:#x} not aligned"
            )));
        }
        let per_block = self.entries_per_refcount_block();
        let cluster_idx = host_off >> self.header.cluster_bits;
        let block_idx = cluster_idx / per_block;
        if block_idx >= self.refcount_table_capacity() {
            self.grow_refcount_table(block_idx)?;
        }
        self.set_cluster_refcount_direct(host_off, count)
    }

    pub fn increment_refcount(&mut self, host_off: u64) -> BlockResult<u64> {
        let cur = self.cluster_refcount(host_off)?;
        let next = cur
            .checked_add(1)
            .filter(|&v| v <= self.header.max_refcount())
            .ok_or_else(|| BlockError::InvalidMetadata("refcount overflow".into()))?;
        self.set_cluster_refcount(host_off, next)?;
        Ok(next)
    }

    pub fn decrement_refcount(&mut self, host_off: u64) -> BlockResult<u64> {
        let cur = self.cluster_refcount(host_off)?;
        if cur == 0 {
            return Err(BlockError::InvalidMetadata(format!(
                "cannot decrement zero refcount at {host_off:#x}"
            )));
        }
        let next = cur - 1;
        self.set_cluster_refcount(host_off, next)?;
        if next == 0 {
            let c = host_off >> self.header.cluster_bits;
            if c < self.next_free_cluster {
                self.next_free_cluster = c.max(1);
            }
        }
        Ok(next)
    }

    /// Allocate a zeroed cluster (reusing a `refcount == 0` cluster if available, else appending
    /// at EOF) and mark its refcount as `1`.
    fn alloc_cluster(&mut self) -> BlockResult<u64> {
        let cs = self.header.cluster_size();
        let total_clusters = self.file_len()? / cs;
        let per_block = self.entries_per_refcount_block();
        let zeros = vec![0u8; cs as usize];

        let mut c = self.next_free_cluster.max(1);
        while c < total_clusters {
            let block_idx = c / per_block;
            if let Some(block_off) = self.refcount_block_offset(block_idx)? {
                let slot = c % per_block;
                if self.read_refcount_entry(block_off, slot)? == 0 {
                    let off = c * cs;
                    self.write_cluster(off, &zeros)?;
                    self.write_refcount_entry(block_off, slot, 1)?;
                    self.next_free_cluster = c + 1;
                    return Ok(off);
                }
            } else {
                // Skip ahead to next refcount block if this block doesn't exist.
                c = (block_idx + 1) * per_block;
                continue;
            }
            c += 1;
        }

        let off = self.append_zeroed_clusters(1)?;
        self.set_cluster_refcount(off, 1)?;
        self.next_free_cluster = (off >> self.header.cluster_bits) + 1;
        Ok(off)
    }

    /// Host offset of the cluster for `guest_off`, allocating or copy-on-writing L2 table /
    /// data cluster (and refcounts) as needed. Caller must have checked the image is writable.
    fn ensure_cluster_allocated(&mut self, guest_off: u64) -> BlockResult<u64> {
        let cs = self.header.cluster_size();
        let guest_cluster = guest_off >> self.header.cluster_bits;
        let l2_entries = self.header.entries_per_cluster();
        let l1_index = guest_cluster / l2_entries;
        let l2_index = guest_cluster % l2_entries;
        if l1_index >= self.header.l1_size as u64 {
            return Err(BlockError::OutOfRange {
                offset: guest_off,
                len: 1,
                size: self.header.virtual_size,
            });
        }

        let l1_slot = self.header.l1_table_offset + l1_index * 8;
        let l1_entry = self.read_be_u64_at(l1_slot)?;
        let mut l2_table_off = l1_entry & L1E_OFFSET_MASK;
        if l2_table_off == 0 {
            l2_table_off = self.alloc_cluster()?;
            self.write_be_u64_at(l1_slot, l2_table_off | OFLAG_COPIED)?;
        } else {
            self.validate_cluster_offset(l2_table_off, "L2 table")?;
            if (l1_entry & OFLAG_COPIED == 0) || self.cluster_refcount(l2_table_off)? > 1 {
                let old_l2 = l2_table_off;
                let data = self.read_cluster(old_l2)?;
                let new_l2 = self.alloc_cluster()?;
                self.write_cluster(new_l2, &data)?;
                self.write_be_u64_at(l1_slot, new_l2 | OFLAG_COPIED)?;
                self.decrement_refcount(old_l2)?;
                l2_table_off = new_l2;
            }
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
            self.validate_cluster_offset(host_off, "data")?;
            let shared = (l2_entry & OFLAG_COPIED == 0) || self.cluster_refcount(host_off)? > 1;
            if l2_entry & OFLAG_ZERO != 0 {
                if shared {
                    let new_off = self.alloc_cluster()?;
                    self.write_be_u64_at(l2_slot, new_off | OFLAG_COPIED)?;
                    self.decrement_refcount(host_off)?;
                    return Ok(new_off);
                }
                let zeros = vec![0u8; cs as usize];
                self.write_cluster(host_off, &zeros)?;
                self.write_be_u64_at(l2_slot, host_off | OFLAG_COPIED)?;
                return Ok(host_off);
            }
            if shared {
                let old_data = self.read_cluster(host_off)?;
                let new_off = self.alloc_cluster()?;
                self.write_cluster(new_off, &old_data)?;
                self.write_be_u64_at(l2_slot, new_off | OFLAG_COPIED)?;
                self.decrement_refcount(host_off)?;
                return Ok(new_off);
            }
            return Ok(host_off);
        }

        // Unallocated (or OFLAG_ZERO without host cluster).
        let data_off = self.alloc_cluster()?;
        if l2_entry & OFLAG_ZERO == 0 {
            if let Some(backing) = self.backing.as_ref() {
                let cluster_guest_start = guest_cluster << self.header.cluster_bits;
                let bsize = backing.size_bytes();
                if cluster_guest_start < bsize {
                    let avail = (bsize - cluster_guest_start).min(cs) as usize;
                    let mut buf = vec![0u8; cs as usize];
                    backing.read_at(cluster_guest_start, &mut buf[..avail])?;
                    self.write_cluster(data_off, &buf)?;
                }
            }
        }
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
            match self.resolve_cluster_read(guest_off)? {
                ClusterRead::Zero => {
                    buf[done..done + chunk].fill(0);
                }
                ClusterRead::Unallocated => {
                    if let Some(backing) = &self.backing {
                        let bsize = backing.size_bytes();
                        if guest_off < bsize {
                            let avail = ((bsize - guest_off).min(chunk as u64)) as usize;
                            backing.read_at(guest_off, &mut buf[done..done + avail])?;
                            buf[done + avail..done + chunk].fill(0);
                        } else {
                            buf[done..done + chunk].fill(0);
                        }
                    } else {
                        buf[done..done + chunk].fill(0);
                    }
                }
                ClusterRead::Host(host_off) => {
                    let mut f = self.file.lock().unwrap();
                    f.seek(SeekFrom::Start(host_off + within as u64))?;
                    f.read_exact(&mut buf[done..done + chunk])?;
                }
                ClusterRead::Compressed(l2_entry) => {
                    let cluster = self.read_compressed_cluster(l2_entry)?;
                    buf[done..done + chunk].copy_from_slice(&cluster[within..within + chunk]);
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
        make_image_with_bits(path, 16, virtual_size, 4, true);
    }

    fn make_image_with_bits(
        path: &Path,
        cluster_bits: u32,
        virtual_size: u64,
        refcount_order: u32,
        with_initial_data: bool,
    ) {
        let cs = 1usize << cluster_bits;
        let epc = cs / 8;
        let l1_size = ((virtual_size.div_ceil(cs as u64)).div_ceil(epc as u64)).max(2) as u32;
        let l1_clusters = (l1_size as usize * 8).div_ceil(cs);
        let l2_cluster = 3 + l1_clusters;
        let data_cluster = l2_cluster + 1;
        let num_clusters = if with_initial_data {
            data_cluster + 1
        } else {
            l2_cluster
        };
        let mut img = vec![0u8; cs * num_clusters];
        let put32 =
            |b: &mut [u8], off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_be_bytes());
        let put64 =
            |b: &mut [u8], off: usize, v: u64| b[off..off + 8].copy_from_slice(&v.to_be_bytes());
        put32(&mut img, 0, QCOW_MAGIC);
        put32(&mut img, 4, 3);
        put32(&mut img, 20, cluster_bits);
        put64(&mut img, 24, virtual_size);
        put32(&mut img, 36, l1_size);
        put64(&mut img, 40, (3 * cs) as u64); // l1 offset
        put64(&mut img, 48, cs as u64); // refcount table offset
        put32(&mut img, 56, 1); // refcount table clusters
        put32(&mut img, 96, refcount_order);
        put32(&mut img, 100, 104); // header_length
                                   // Refcount table[0] -> block at 2*cs
        put64(&mut img, cs, (2 * cs) as u64);
        let rbytes = (1usize << refcount_order) / 8;
        for i in 0..num_clusters {
            let off = 2 * cs + i * rbytes;
            let bytes = 1u64.to_be_bytes();
            img[off..off + rbytes].copy_from_slice(&bytes[8 - rbytes..8]);
        }
        if with_initial_data {
            // L1[0] -> L2 at l2_cluster*cs ; L1[1] unallocated
            put64(&mut img, 3 * cs, (l2_cluster * cs) as u64 | OFLAG_COPIED);
            // L2[0] -> data at data_cluster*cs ; rest unallocated
            put64(
                &mut img,
                l2_cluster * cs,
                (data_cluster * cs) as u64 | OFLAG_COPIED,
            );
            img[data_cluster * cs..data_cluster * cs + 4].copy_from_slice(b"DATA");
        }
        std::fs::write(path, img).unwrap();
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("rqem-{name}-{}.qcow2", std::process::id()))
    }

    fn l2_entry(path: &Path, l1_slot: usize, l2_slot: usize, cs: usize) -> u64 {
        let img = std::fs::read(path).unwrap();
        let l1_off = u64::from_be_bytes(img[40..48].try_into().unwrap()) as usize;
        let l1 = u64::from_be_bytes(
            img[l1_off + l1_slot * 8..l1_off + l1_slot * 8 + 8]
                .try_into()
                .unwrap(),
        );
        let l2off = (l1 & L1E_OFFSET_MASK) as usize;
        if l2off == 0 {
            return 0;
        }
        let _ = cs;
        u64::from_be_bytes(
            img[l2off + l2_slot * 8..l2off + l2_slot * 8 + 8]
                .try_into()
                .unwrap(),
        )
    }

    #[test]
    fn qcow2_reads_deflate_compressed_cluster() {
        let path = tmp("qcow2_compressed");
        make_image(&path, 131072);
        let mut img_bytes = std::fs::read(&path).unwrap();
        let cs = 65536usize;
        let comp_off = img_bytes.len();
        let mut raw_cluster = vec![0u8; cs];
        raw_cluster[..19].copy_from_slice(b"HELLO_COMPRESSED_OK");
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&raw_cluster).unwrap();
        let mut compressed = enc.finish().unwrap();
        let sectors = compressed.len().div_ceil(512);
        compressed.resize(sectors * 512, 0);
        img_bytes.extend_from_slice(&compressed);

        // Encode QCOW2 compressed L2 descriptor for cluster 0.
        let x = 62u32 - (16 - 8); // 54
        let desc = OFLAG_COMPRESSED
            | (((sectors as u64 - 1) & ((1u64 << (62 - x)) - 1)) << x)
            | (comp_off as u64 & ((1u64 << x) - 1));
        img_bytes[4 * cs..4 * cs + 8].copy_from_slice(&desc.to_be_bytes());
        std::fs::write(&path, img_bytes).unwrap();

        let img = Qcow2Image::open(&path).unwrap();
        let mut out = [0u8; 19];
        img.read_at(0, &mut out).unwrap();
        assert_eq!(&out, b"HELLO_COMPRESSED_OK");
        let _ = std::fs::remove_file(path);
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
        assert_eq!(img.cluster_refcount((5 * 65536) as u64).unwrap(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qcow2_cow_allocates_data_cluster() {
        let path = tmp("qcow2cow");
        make_image(&path, 0x2100_0000);
        let mut img = Qcow2Image::open(&path).unwrap();
        img.write_at(65536, b"COWD!").unwrap();
        let mut buf = [0u8; 5];
        img.read_at(65536, &mut buf).unwrap();
        assert_eq!(&buf, b"COWD!");
        let e = l2_entry(&path, 0, 1, 65536);
        assert_ne!(e & L1E_OFFSET_MASK, 0);
        assert_ne!(e & OFLAG_COPIED, 0);
        assert_eq!(img.cluster_refcount(e & L1E_OFFSET_MASK).unwrap(), 1);
        img.write_at(0, b"WXYZ").unwrap();
        let mut b4 = [0u8; 4];
        img.read_at(0, &mut b4).unwrap();
        assert_eq!(&b4, b"WXYZ");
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

    #[test]
    fn qcow2_refcount_block_alloc_has_self_refcount_and_inc_dec_reuse() {
        // cluster_bits=9 (512B clusters), refcount_order=4 (16-bit) => 256 entries per refcount block.
        let path = tmp("refblock");
        make_image_with_bits(&path, 9, 512 * 1024, 4, true);
        let mut img = Qcow2Image::open(&path).unwrap();

        // Cluster 260 is in refcount block 1 (clusters 256..511), forcing new refcount block allocation.
        let c260 = 260u64 * 512;
        img.set_cluster_refcount(c260, 1).unwrap();
        assert_eq!(img.cluster_refcount(c260).unwrap(), 1);
        let rb1_off = img.refcount_block_offset(1).unwrap().unwrap();
        assert_eq!(
            img.cluster_refcount(rb1_off).unwrap(),
            1,
            "newly allocated refcount block must have self-refcount 1"
        );

        // Increment and decrement refcount on an in-file cluster (cluster 5); when 0, alloc_cluster must reuse it.
        let c5 = 5u64 * 512;
        assert_eq!(img.increment_refcount(c5).unwrap(), 2);
        assert_eq!(img.cluster_refcount(c5).unwrap(), 2);
        assert_eq!(img.decrement_refcount(c5).unwrap(), 1);
        assert_eq!(img.decrement_refcount(c5).unwrap(), 0);

        let reused = img.alloc_cluster().unwrap();
        assert_eq!(reused, c5, "alloc_cluster should reuse freed cluster 5");
        assert_eq!(img.cluster_refcount(reused).unwrap(), 1);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qcow2_refcount_table_growth_and_reopen() {
        // cluster_bits=9 (512B clusters, 64 entries/table cluster), refcount_order=4 (256 entries/block).
        // Capacity of 1 refcount table cluster = 64 * 256 = 16384 clusters.
        // Setting refcount for cluster 16400 (block_idx = 64) triggers refcount table growth!
        let path = tmp("rtgrow");
        make_image_with_bits(&path, 9, 16 * 1024 * 1024, 4, true);
        {
            let mut img = Qcow2Image::open(&path).unwrap();
            let old_rt_off = img.header().refcount_table_offset;
            assert_eq!(img.header().refcount_table_clusters, 1);

            let target = 16400u64 * 512;
            img.set_cluster_refcount(target, 1).unwrap();
            assert_eq!(img.cluster_refcount(target).unwrap(), 1);
            assert!(
                img.header().refcount_table_clusters >= 2,
                "refcount_table_clusters should have grown"
            );
            assert_ne!(img.header().refcount_table_offset, old_rt_off);
            // Old refcount table cluster must have been freed (refcount == 0).
            assert_eq!(img.cluster_refcount(old_rt_off).unwrap(), 0);
            // New refcount table clusters must have refcount == 1.
            let new_rt = img.header().refcount_table_offset;
            for i in 0..img.header().refcount_table_clusters as u64 {
                assert_eq!(img.cluster_refcount(new_rt + i * 512).unwrap(), 1);
            }
            // Also write across cluster boundaries and flush.
            img.write_at(500, b"CROSS_BOUNDARY_DATA_1234567890")
                .unwrap();
            img.flush().unwrap();
        }
        // Reopen and verify persisted metadata and data.
        let img2 = Qcow2Image::open(&path).unwrap();
        assert!(img2.header().refcount_table_clusters >= 2);
        assert_eq!(img2.cluster_refcount(16400 * 512).unwrap(), 1);
        let mut buf = [0u8; 30];
        img2.read_at(500, &mut buf).unwrap();
        assert_eq!(&buf, b"CROSS_BOUNDARY_DATA_1234567890");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qcow2_shared_cluster_cow_preserves_other_ref() {
        let path = tmp("sharedcow");
        make_image_with_bits(&path, 9, 4096, 4, true);
        // Clear OFLAG_COPIED on L2[0] and set data cluster refcount = 2.
        {
            let mut img = Qcow2Image::open(&path).unwrap();
            let data_off = 5 * 512u64;
            img.set_cluster_refcount(data_off, 2).unwrap();
            let l2_slot = 4 * 512u64;
            img.write_be_u64_at(l2_slot, data_off).unwrap(); // no OFLAG_COPIED
            img.write_at(0, b"NEW!").unwrap();
            let mut buf = [0u8; 4];
            img.read_at(0, &mut buf).unwrap();
            assert_eq!(&buf, b"NEW!");
            // Original cluster still has refcount 1 and original "DATA".
            assert_eq!(img.cluster_refcount(data_off).unwrap(), 1);
            let orig = img.read_cluster(data_off).unwrap();
            assert_eq!(&orig[0..4], b"DATA");
            // New cluster has refcount 1 and OFLAG_COPIED.
            let new_e = l2_entry(&path, 0, 0, 512);
            assert_ne!(new_e & L1E_OFFSET_MASK, data_off);
            assert_ne!(new_e & OFLAG_COPIED, 0);
            assert_eq!(img.cluster_refcount(new_e & L1E_OFFSET_MASK).unwrap(), 1);
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn qcow2_backing_file_reads_zero_override_and_cow() {
        let base_path = tmp("backing_base");
        let overlay_path = tmp("backing_overlay");
        // Create base qcow2 with "BASE_DATA" at offset 0 and "CLUSTER1" at offset 512.
        make_image_with_bits(&base_path, 9, 4096, 4, true);
        {
            let mut base = Qcow2Image::open(&base_path).unwrap();
            base.write_at(0, b"BASE_DATA").unwrap();
            base.write_at(512, b"CLUSTER1").unwrap();
            base.flush().unwrap();
        }

        // Create overlay qcow2 pointing to base_path (relative filename).
        make_image_with_bits(&overlay_path, 9, 4096, 4, false);
        let rel_name = base_path.file_name().unwrap().to_str().unwrap().as_bytes();
        assert!(104 + rel_name.len() <= 512);
        {
            let mut raw = std::fs::read(&overlay_path).unwrap();
            raw[8..16].copy_from_slice(&104u64.to_be_bytes());
            raw[16..20].copy_from_slice(&(rel_name.len() as u32).to_be_bytes());
            raw[104..104 + rel_name.len()].copy_from_slice(rel_name);
            std::fs::write(&overlay_path, raw).unwrap();
        }

        {
            let mut ov = Qcow2Image::open(&overlay_path).unwrap();
            let mut buf = [0u8; 9];
            ov.read_at(0, &mut buf).unwrap();
            assert_eq!(&buf, b"BASE_DATA");

            // Partial write to cluster 1 (offset 512 + 4) must preserve "CLUS" from backing!
            ov.write_at(516, b"ABCD").unwrap();
            let mut c1 = [0u8; 8];
            ov.read_at(512, &mut c1).unwrap();
            assert_eq!(&c1, b"CLUSABCD");

            // OFLAG_ZERO on cluster 0 must return zeros, NOT fall through to base!
            let l1_off = 3 * 512u64;
            let l2_off = ov.alloc_cluster().unwrap();
            ov.write_be_u64_at(l1_off, l2_off | OFLAG_COPIED).unwrap();
            ov.write_be_u64_at(l2_off, OFLAG_ZERO).unwrap();
            ov.read_at(0, &mut buf).unwrap();
            assert_eq!(buf, [0u8; 9]);

            // Base must remain completely untouched.
            let base = Qcow2Image::open_readonly(&base_path).unwrap();
            base.read_at(512, &mut c1).unwrap();
            assert_eq!(&c1, b"CLUSTER1");
        }

        let _ = std::fs::remove_file(overlay_path);
        let _ = std::fs::remove_file(base_path);
    }

    #[test]
    fn qcow2_rejects_truncated_and_malformed_images() {
        // 1. Truncated header (< 72 bytes)
        let p1 = tmp("trunc1");
        std::fs::write(&p1, b"QFI\xfb\x00\x00\x00\x03").unwrap();
        assert!(matches!(
            Qcow2Image::open(&p1),
            Err(BlockError::InvalidMetadata(_))
        ));
        let _ = std::fs::remove_file(p1);

        // 2. Oversized l1_size
        let p2 = tmp("badl1");
        make_image_with_bits(&p2, 9, 4096, 4, false);
        let mut raw = std::fs::read(&p2).unwrap();
        raw[36..40].copy_from_slice(&u32::MAX.to_be_bytes());
        std::fs::write(&p2, raw).unwrap();
        assert!(matches!(
            Qcow2Image::open(&p2),
            Err(BlockError::InvalidMetadata(_))
        ));
        let _ = std::fs::remove_file(p2);

        // 3. Unaligned refcount_table_offset
        let p3 = tmp("badrt");
        make_image_with_bits(&p3, 9, 4096, 4, false);
        let mut raw = std::fs::read(&p3).unwrap();
        raw[48..56].copy_from_slice(&513u64.to_be_bytes());
        std::fs::write(&p3, raw).unwrap();
        assert!(matches!(
            Qcow2Image::open(&p3),
            Err(BlockError::InvalidMetadata(_))
        ));
        let _ = std::fs::remove_file(p3);

        // 4. Sub-byte refcount_order < 3 (e.g. 2)
        let p4 = tmp("subbyte_rc");
        make_image_with_bits(&p4, 9, 4096, 4, false);
        let mut raw = std::fs::read(&p4).unwrap();
        raw[96..100].copy_from_slice(&2u32.to_be_bytes());
        std::fs::write(&p4, raw).unwrap();
        assert!(matches!(
            Qcow2Image::open(&p4),
            Err(BlockError::UnsupportedFeature(_))
        ));
        let _ = std::fs::remove_file(p4);

        // 5. Backing file cycle detection
        let p5a = tmp("cycle_a");
        let p5b = tmp("cycle_b");
        make_image_with_bits(&p5a, 9, 4096, 4, false);
        make_image_with_bits(&p5b, 9, 4096, 4, false);
        let name_b = p5b.file_name().unwrap().to_str().unwrap().as_bytes();
        let name_a = p5a.file_name().unwrap().to_str().unwrap().as_bytes();
        let mut ra = std::fs::read(&p5a).unwrap();
        ra[8..16].copy_from_slice(&104u64.to_be_bytes());
        ra[16..20].copy_from_slice(&(name_b.len() as u32).to_be_bytes());
        ra[104..104 + name_b.len()].copy_from_slice(name_b);
        std::fs::write(&p5a, ra).unwrap();
        let mut rb = std::fs::read(&p5b).unwrap();
        rb[8..16].copy_from_slice(&104u64.to_be_bytes());
        rb[16..20].copy_from_slice(&(name_a.len() as u32).to_be_bytes());
        rb[104..104 + name_a.len()].copy_from_slice(name_a);
        std::fs::write(&p5b, rb).unwrap();
        assert!(matches!(
            Qcow2Image::open(&p5a),
            Err(BlockError::InvalidMetadata(_))
        ));
        let _ = std::fs::remove_file(p5a);
        let _ = std::fs::remove_file(p5b);
    }

    #[test]
    fn qcow2_fuzz_random_header_mutations_never_panic() {
        let base_path = tmp("fuzz_base");
        let fuzz_path = tmp("fuzz_mut");
        make_image_with_bits(&base_path, 9, 4096, 4, true);
        let base = std::fs::read(&base_path).unwrap();
        let _ = std::fs::remove_file(&base_path);

        // Deterministic xorshift64 PRNG (zero external dependencies).
        let mut seed = 0xDEAD_BEEF_CAFE_BABEu64;
        let mut next_u64 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };

        for _ in 0..256 {
            let mut mutated = base.clone();
            let flips = (next_u64() % 4) + 1;
            for _ in 0..flips {
                let idx = (next_u64() as usize) % mutated.len().min(2048);
                mutated[idx] = next_u64() as u8;
            }
            std::fs::write(&fuzz_path, &mutated).unwrap();
            if let Ok(img) = Qcow2Image::open_readonly(&fuzz_path) {
                let mut buf = [0u8; 64];
                let _ = img.read_at(0, &mut buf);
                let _ = img.read_at(512, &mut buf);
            }
        }
        let _ = std::fs::remove_file(&fuzz_path);
    }
}
