//! VMware `.vmdk` (monolithicSparse `KDMV`) backend.
//!
//! Supports reading and writing single-file sparse VMDK images (`KDMV` magic),
//! including two-level Grain Directory / Grain Table lookup and on-write grain
//! allocation, plus split multi-extent text-descriptor VMDKs (`SPARSE` / `FLAT`).
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use crate::{BlockDevice, BlockError, BlockResult};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub const VMDK_MAGIC: u32 = 0x564D_444B; // "KDMV" little-endian
const SECTOR_SIZE: u64 = 512;
const MAX_GTE_PER_GT: u32 = 65536;
const MAX_GRAIN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GD_ENTRIES: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct VmdkHeader {
    pub version: u32,
    pub capacity_sectors: u64,
    pub grain_size_sectors: u64,
    pub gd_offset_sectors: u64,
    pub rgd_offset_sectors: u64,
    pub overhead_sectors: u64,
    pub num_gtes_per_gt: u32,
}

pub struct VmdkImage {
    file: Mutex<File>,
    pub header: VmdkHeader,
    /// Primary Grain Directory entries (sector offset to each Grain Table, 0 = absent).
    gd: Vec<u32>,
    writable: bool,
}

fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_u64_le(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

impl VmdkImage {
    pub fn open(path: &Path, writable: bool) -> BlockResult<Self> {
        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < SECTOR_SIZE {
            return Err(BlockError::InvalidMetadata(
                "vmdk file too small for header".into(),
            ));
        }

        let mut hdr = [0u8; 512];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut hdr)?;

        let magic = read_u32_le(&hdr, 0);
        if magic != VMDK_MAGIC {
            return Err(BlockError::InvalidMetadata(format!(
                "bad vmdk magic {magic:#010x}"
            )));
        }

        let version = read_u32_le(&hdr, 4);
        if version != 1 && version != 2 && version != 3 {
            return Err(BlockError::UnsupportedVersion(version));
        }

        let capacity_sectors = read_u64_le(&hdr, 12);
        let grain_size_sectors = read_u64_le(&hdr, 20);
        let num_gtes_per_gt = read_u32_le(&hdr, 44);
        let rgd_offset_sectors = read_u64_le(&hdr, 48);
        let gd_offset_sectors = read_u64_le(&hdr, 56);
        let overhead_sectors = read_u64_le(&hdr, 64);

        let grain_bytes = grain_size_sectors
            .checked_mul(SECTOR_SIZE)
            .ok_or_else(|| BlockError::InvalidMetadata("vmdk grain size overflow".into()))?;
        if grain_bytes == 0 || grain_bytes > MAX_GRAIN_BYTES {
            return Err(BlockError::InvalidMetadata(format!(
                "invalid vmdk grain size {grain_bytes}"
            )));
        }
        if num_gtes_per_gt == 0 || num_gtes_per_gt > MAX_GTE_PER_GT {
            return Err(BlockError::InvalidMetadata(format!(
                "invalid vmdk num_gtes_per_gt {num_gtes_per_gt}"
            )));
        }

        let grains_per_gt = num_gtes_per_gt as u64;
        let total_grains = capacity_sectors.div_ceil(grain_size_sectors);
        let gd_entries = total_grains.div_ceil(grains_per_gt) as usize;
        if gd_entries > MAX_GD_ENTRIES {
            return Err(BlockError::InvalidMetadata(
                "vmdk grain directory exceeds safety cap".into(),
            ));
        }

        let gd_byte_off = gd_offset_sectors
            .checked_mul(SECTOR_SIZE)
            .ok_or_else(|| BlockError::InvalidMetadata("vmdk gd offset overflow".into()))?;
        let gd_bytes = gd_entries
            .checked_mul(4)
            .ok_or_else(|| BlockError::InvalidMetadata("vmdk gd size overflow".into()))?;
        if gd_byte_off
            .checked_add(gd_bytes as u64)
            .is_none_or(|e| e > file_len)
        {
            return Err(BlockError::InvalidMetadata(
                "vmdk grain directory out of file bounds".into(),
            ));
        }

        let mut raw_gd = vec![0u8; gd_bytes];
        file.seek(SeekFrom::Start(gd_byte_off))?;
        file.read_exact(&mut raw_gd)?;
        let gd = raw_gd
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();

        Ok(Self {
            file: Mutex::new(file),
            header: VmdkHeader {
                version,
                capacity_sectors,
                grain_size_sectors,
                gd_offset_sectors,
                rgd_offset_sectors,
                overhead_sectors,
                num_gtes_per_gt,
            },
            gd,
            writable,
        })
    }

    fn read_gte(&self, f: &mut File, gt_sector: u32, gt_idx: usize) -> BlockResult<u32> {
        let off = (gt_sector as u64)
            .checked_mul(SECTOR_SIZE)
            .and_then(|v| v.checked_add((gt_idx as u64) * 4))
            .ok_or_else(|| BlockError::InvalidMetadata("vmdk gte offset overflow".into()))?;
        let file_len = f.metadata()?.len();
        if off.saturating_add(4) > file_len {
            return Err(BlockError::InvalidMetadata(
                "vmdk grain table entry past EOF".into(),
            ));
        }
        let mut b = [0u8; 4];
        f.seek(SeekFrom::Start(off))?;
        f.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn allocate_gt(&mut self, gd_idx: usize) -> BlockResult<u32> {
        let mut f = self.file.lock().unwrap();
        let file_len = f.metadata()?.len();
        let aligned = file_len.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let gt_sector: u32 = (aligned / SECTOR_SIZE)
            .try_into()
            .map_err(|_| BlockError::InvalidMetadata("vmdk exceeded 2 TiB limit".into()))?;
        let gt_bytes = (self.header.num_gtes_per_gt as u64) * 4;
        let padded = gt_bytes.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        f.set_len(aligned + padded)?;

        // Write GT sector into primary GD (and backup GD if present).
        let gde_off = self.header.gd_offset_sectors * SECTOR_SIZE + (gd_idx as u64) * 4;
        f.seek(SeekFrom::Start(gde_off))?;
        f.write_all(&gt_sector.to_le_bytes())?;
        if self.header.rgd_offset_sectors > 0 && self.header.rgd_offset_sectors < (file_len / 512) {
            let rgde_off = self.header.rgd_offset_sectors * SECTOR_SIZE + (gd_idx as u64) * 4;
            f.seek(SeekFrom::Start(rgde_off))?;
            f.write_all(&gt_sector.to_le_bytes())?;
        }
        self.gd[gd_idx] = gt_sector;
        Ok(gt_sector)
    }

    fn allocate_grain(&mut self, gt_sector: u32, gt_idx: usize) -> BlockResult<u32> {
        let mut f = self.file.lock().unwrap();
        let file_len = f.metadata()?.len();
        let aligned = file_len.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let grain_sector: u32 = (aligned / SECTOR_SIZE)
            .try_into()
            .map_err(|_| BlockError::InvalidMetadata("vmdk exceeded 2 TiB limit".into()))?;
        let grain_bytes = self.header.grain_size_sectors * SECTOR_SIZE;
        f.set_len(aligned + grain_bytes)?;

        let gte_off = (gt_sector as u64) * SECTOR_SIZE + (gt_idx as u64) * 4;
        f.seek(SeekFrom::Start(gte_off))?;
        f.write_all(&grain_sector.to_le_bytes())?;
        Ok(grain_sector)
    }
}

impl BlockDevice for VmdkImage {
    fn size_bytes(&self) -> u64 {
        self.header.capacity_sectors.saturating_mul(SECTOR_SIZE)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }

        let grain_bytes = self.header.grain_size_sectors * SECTOR_SIZE;
        let gtes_per_gt = self.header.num_gtes_per_gt as u64;
        let mut f = self.file.lock().unwrap();
        let file_len = f.metadata()?.len();

        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let grain_idx = guest_off / grain_bytes;
            let in_grain = guest_off % grain_bytes;
            let take = ((grain_bytes - in_grain) as usize).min(buf.len() - done);

            let gd_idx = (grain_idx / gtes_per_gt) as usize;
            let gt_idx = (grain_idx % gtes_per_gt) as usize;

            let gt_sector = *self
                .gd
                .get(gd_idx)
                .ok_or_else(|| BlockError::InvalidMetadata("vmdk gd index out of bounds".into()))?;
            if gt_sector == 0 {
                buf[done..done + take].fill(0);
            } else {
                let grain_sector = self.read_gte(&mut f, gt_sector, gt_idx)?;
                if grain_sector == 0 {
                    buf[done..done + take].fill(0);
                } else {
                    let phys = (grain_sector as u64)
                        .checked_mul(SECTOR_SIZE)
                        .and_then(|v| v.checked_add(in_grain))
                        .ok_or_else(|| {
                            BlockError::InvalidMetadata("vmdk phys read overflow".into())
                        })?;
                    if phys.saturating_add(take as u64) > file_len {
                        return Err(BlockError::InvalidMetadata(
                            "vmdk allocated grain past EOF".into(),
                        ));
                    }
                    f.seek(SeekFrom::Start(phys))?;
                    f.read_exact(&mut buf[done..done + take])?;
                }
            }
            done += take;
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> BlockResult<()> {
        if !self.writable {
            return Err(BlockError::ReadOnly);
        }
        self.check_range(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }

        let grain_bytes = self.header.grain_size_sectors * SECTOR_SIZE;
        let gtes_per_gt = self.header.num_gtes_per_gt as u64;
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let grain_idx = guest_off / grain_bytes;
            let in_grain = guest_off % grain_bytes;
            let take = ((grain_bytes - in_grain) as usize).min(buf.len() - done);

            let gd_idx = (grain_idx / gtes_per_gt) as usize;
            let gt_idx = (grain_idx % gtes_per_gt) as usize;

            let mut gt_sector = *self
                .gd
                .get(gd_idx)
                .ok_or_else(|| BlockError::InvalidMetadata("vmdk gd index out of bounds".into()))?;
            if gt_sector == 0 {
                if buf[done..done + take].iter().all(|&b| b == 0) {
                    done += take;
                    continue;
                }
                gt_sector = self.allocate_gt(gd_idx)?;
            }

            let mut grain_sector = {
                let mut f = self.file.lock().unwrap();
                self.read_gte(&mut f, gt_sector, gt_idx)?
            };
            if grain_sector == 0 {
                if buf[done..done + take].iter().all(|&b| b == 0) {
                    done += take;
                    continue;
                }
                grain_sector = self.allocate_grain(gt_sector, gt_idx)?;
            }

            let phys = (grain_sector as u64)
                .checked_mul(SECTOR_SIZE)
                .and_then(|v| v.checked_add(in_grain))
                .ok_or_else(|| BlockError::InvalidMetadata("vmdk phys write overflow".into()))?;
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(phys))?;
            f.write_all(&buf[done..done + take])?;
            done += take;
        }
        Ok(())
    }

    fn flush(&mut self) -> BlockResult<()> {
        let f = self.file.lock().unwrap();
        f.sync_data()?;
        Ok(())
    }
}

struct VmdkExtent {
    start_byte: u64,
    len_bytes: u64,
    dev: Box<dyn BlockDevice>,
}

/// Multi-extent VMware text-descriptor VMDK (`# Disk DescriptorFile`).
/// Supports `RW <sectors> SPARSE "<file>"` and `RW <sectors> FLAT "<file>" [offset]`.
pub struct VmdkDescriptorImage {
    extents: Vec<VmdkExtent>,
    total_bytes: u64,
}

impl VmdkDescriptorImage {
    pub fn open(path: &Path, writable: bool) -> BlockResult<Self> {
        let text = std::fs::read_to_string(path)?;
        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let mut extents = Vec::new();
        let mut cursor = 0u64;

        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if !line.starts_with("RW ") && !line.starts_with("RDONLY ") {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 {
                continue;
            }
            let ext_rw = parts[0] == "RW" && writable;
            let sectors: u64 = parts[1].parse().map_err(|_| {
                BlockError::InvalidMetadata(format!("invalid vmdk extent sectors: {}", parts[1]))
            })?;
            let kind = parts[2];
            let Some(qstart) = line.find('"') else {
                return Err(BlockError::InvalidMetadata(
                    "vmdk extent missing quoted filename".into(),
                ));
            };
            let rest = &line[qstart + 1..];
            let Some(qend) = rest.find('"') else {
                return Err(BlockError::InvalidMetadata(
                    "vmdk extent unterminated filename quote".into(),
                ));
            };
            let fname = &rest[..qend];
            // Reject absolute paths or parent-directory traversal from untrusted descriptors.
            if fname.is_empty()
                || fname.contains("..")
                || Path::new(fname).is_absolute()
                || fname.contains('/')
                || fname.contains('\\')
            {
                return Err(BlockError::InvalidMetadata(format!(
                    "unsafe vmdk extent filename '{fname}'"
                )));
            }
            let ext_path = base_dir.join(fname);
            let len_bytes = sectors
                .checked_mul(SECTOR_SIZE)
                .ok_or_else(|| BlockError::InvalidMetadata("vmdk extent size overflow".into()))?;
            let dev: Box<dyn BlockDevice> = match kind {
                "SPARSE" => Box::new(VmdkImage::open(&ext_path, ext_rw)?),
                "FLAT" => {
                    if ext_rw {
                        Box::new(crate::RawImage::open(&ext_path)?)
                    } else {
                        Box::new(crate::RawImage::open_readonly(&ext_path)?)
                    }
                }
                _ => {
                    return Err(BlockError::UnsupportedFeature(
                        "vmdk extent type (only SPARSE and FLAT supported)",
                    ));
                }
            };
            extents.push(VmdkExtent {
                start_byte: cursor,
                len_bytes,
                dev,
            });
            cursor = cursor
                .checked_add(len_bytes)
                .ok_or_else(|| BlockError::InvalidMetadata("vmdk total size overflow".into()))?;
        }

        if extents.is_empty() {
            return Err(BlockError::InvalidMetadata(
                "vmdk descriptor contains no extents".into(),
            ));
        }

        Ok(Self {
            extents,
            total_bytes: cursor,
        })
    }
}

impl BlockDevice for VmdkDescriptorImage {
    fn size_bytes(&self) -> u64 {
        self.total_bytes
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        let mut done = 0usize;
        while done < buf.len() {
            let cur = offset + done as u64;
            let ext = self
                .extents
                .iter()
                .find(|e| cur >= e.start_byte && cur < e.start_byte + e.len_bytes)
                .ok_or_else(|| BlockError::InvalidMetadata("vmdk extent lookup failed".into()))?;
            let within = cur - ext.start_byte;
            let take = ((ext.len_bytes - within) as usize).min(buf.len() - done);
            ext.dev.read_at(within, &mut buf[done..done + take])?;
            done += take;
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        let mut done = 0usize;
        while done < buf.len() {
            let cur = offset + done as u64;
            let ext = self
                .extents
                .iter_mut()
                .find(|e| cur >= e.start_byte && cur < e.start_byte + e.len_bytes)
                .ok_or_else(|| BlockError::InvalidMetadata("vmdk extent lookup failed".into()))?;
            let within = cur - ext.start_byte;
            let take = ((ext.len_bytes - within) as usize).min(buf.len() - done);
            ext.dev.write_at(within, &buf[done..done + take])?;
            done += take;
        }
        Ok(())
    }

    fn flush(&mut self) -> BlockResult<()> {
        for ext in &mut self.extents {
            ext.dev.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("rqem_vmdk_{name}_{nanos}.vmdk"))
    }

    fn make_sparse_vmdk(path: &Path, capacity_sectors: u64, grain_sectors: u64) {
        let num_gtes = 512u32;
        let gd_sector = 1u64;
        let mut img = vec![0u8; 1024]; // sector 0 = header, sector 1 = GD
        img[0..4].copy_from_slice(&VMDK_MAGIC.to_le_bytes());
        img[4..8].copy_from_slice(&1u32.to_le_bytes());
        img[12..20].copy_from_slice(&capacity_sectors.to_le_bytes());
        img[20..28].copy_from_slice(&grain_sectors.to_le_bytes());
        img[44..48].copy_from_slice(&num_gtes.to_le_bytes());
        img[48..56].copy_from_slice(&0u64.to_le_bytes()); // no backup GD
        img[56..64].copy_from_slice(&gd_sector.to_le_bytes());
        img[64..72].copy_from_slice(&2u64.to_le_bytes()); // overhead
        std::fs::write(path, img).unwrap();
    }

    #[test]
    fn vmdk_descriptor_multi_extent_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "rqem_vmdk_desc_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let e1 = dir.join("ext1.vmdk");
        let e2 = dir.join("ext2.vmdk");
        make_sparse_vmdk(&e1, 16, 8); // 8 KiB
        make_sparse_vmdk(&e2, 16, 8); // 8 KiB
        let desc = dir.join("disk.vmdk");
        std::fs::write(
            &desc,
            "# Disk DescriptorFile\nversion=1\n# Extent description\nRW 16 SPARSE \"ext1.vmdk\"\nRW 16 SPARSE \"ext2.vmdk\"\n",
        )
        .unwrap();

        {
            let mut img = VmdkDescriptorImage::open(&desc, true).unwrap();
            assert_eq!(img.size_bytes(), 16384);
            // Cross the 8 KiB boundary between ext1 and ext2.
            let payload: Vec<u8> = (0..128).map(|i| (i * 7) as u8).collect();
            img.write_at(8192 - 64, &payload).unwrap();
            img.flush().unwrap();
        }
        let img = VmdkDescriptorImage::open(&desc, false).unwrap();
        let mut out = vec![0u8; 128];
        img.read_at(8192 - 64, &mut out).unwrap();
        assert_eq!(out, (0..128).map(|i| (i * 7) as u8).collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vmdk_sparse_read_write_reopen() {
        let path = temp_path("sparse");
        make_sparse_vmdk(&path, 64, 8); // 32 KiB disk, 4 KiB grains

        {
            let mut vmdk = VmdkImage::open(&path, true).unwrap();
            assert_eq!(vmdk.size_bytes(), 32768);
            let mut zero = [0xFFu8; 32];
            vmdk.read_at(0, &mut zero).unwrap();
            assert_eq!(zero, [0u8; 32]);

            let data: Vec<u8> = (0..150).map(|i| (i * 5) as u8).collect();
            vmdk.write_at(4020, &data).unwrap();
            vmdk.flush().unwrap();
        }

        let vmdk = VmdkImage::open(&path, false).unwrap();
        let mut out = vec![0u8; 150];
        vmdk.read_at(4020, &mut out).unwrap();
        assert_eq!(out, (0..150).map(|i| (i * 5) as u8).collect::<Vec<_>>());

        let _ = std::fs::remove_file(&path);
    }
}
