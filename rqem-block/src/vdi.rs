//! VirtualBox `.vdi` (Virtual Disk Image v1.1) backend.
//!
//! Supports fixed (`image_type = 2`) and dynamic (`image_type = 1`) images,
//! including copy/allocate-on-write for dynamic blocks.
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use crate::{BlockDevice, BlockError, BlockResult};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub const VDI_SIGNATURE: u32 = 0xBEDA_107F;
const VDI_TYPE_DYNAMIC: u32 = 1;
const VDI_TYPE_FIXED: u32 = 2;
const VDI_BAT_UNALLOCATED: u32 = 0xFFFF_FFFF;
const VDI_BAT_DISCARDED: u32 = 0xFFFF_FFFE;
const MAX_VDI_BLOCKS: usize = 4 * 1024 * 1024; // 16 MiB BAT cap
const MAX_VDI_BLOCK_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct VdiHeader {
    pub version_major: u16,
    pub version_minor: u16,
    pub image_type: u32,
    pub offset_blocks: u64,
    pub offset_data: u64,
    pub disk_size: u64,
    pub block_size: u64,
    pub blocks_in_hdd: u32,
    pub blocks_allocated: u32,
}

pub struct VdiImage {
    file: Mutex<File>,
    pub header: VdiHeader,
    /// Block allocation map (only populated for dynamic images).
    bat: Vec<u32>,
    writable: bool,
}

fn read_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_u64_le(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap())
}

impl VdiImage {
    pub fn open(path: &Path, writable: bool) -> BlockResult<Self> {
        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 0x190 {
            return Err(BlockError::InvalidMetadata(
                "vdi file too small for header".into(),
            ));
        }

        let mut hdr = [0u8; 0x190];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut hdr)?;

        let sig = read_u32_le(&hdr, 0x40);
        if sig != VDI_SIGNATURE {
            return Err(BlockError::InvalidMetadata(format!(
                "bad vdi signature {sig:#010x}"
            )));
        }

        let version_minor = read_u16_le(&hdr, 0x44);
        let version_major = read_u16_le(&hdr, 0x46);
        if version_major != 1 {
            return Err(BlockError::UnsupportedVersion(version_major as u32));
        }

        let image_type = read_u32_le(&hdr, 0x4C);
        if image_type != VDI_TYPE_DYNAMIC && image_type != VDI_TYPE_FIXED {
            return Err(BlockError::UnsupportedFeature(
                "vdi image type (only dynamic and fixed supported)",
            ));
        }

        let offset_blocks = read_u32_le(&hdr, 0x154) as u64;
        let offset_data = read_u32_le(&hdr, 0x158) as u64;
        let disk_size = read_u64_le(&hdr, 0x170);
        let block_size = read_u32_le(&hdr, 0x178) as u64;
        let blocks_in_hdd = read_u32_le(&hdr, 0x180);
        let blocks_allocated = read_u32_le(&hdr, 0x184);

        if block_size == 0 || block_size > MAX_VDI_BLOCK_SIZE || !block_size.is_power_of_two() {
            return Err(BlockError::InvalidMetadata(format!(
                "invalid vdi block size {block_size}"
            )));
        }
        if offset_data > file_len {
            return Err(BlockError::InvalidMetadata(
                "vdi offset_data past EOF".into(),
            ));
        }

        let bat = if image_type == VDI_TYPE_DYNAMIC {
            let count = blocks_in_hdd as usize;
            if count > MAX_VDI_BLOCKS {
                return Err(BlockError::InvalidMetadata(
                    "vdi blocks_in_hdd exceeds safety cap".into(),
                ));
            }
            let bat_bytes = count
                .checked_mul(4)
                .ok_or_else(|| BlockError::InvalidMetadata("vdi bat size overflow".into()))?;
            let bat_end = offset_blocks
                .checked_add(bat_bytes as u64)
                .ok_or_else(|| BlockError::InvalidMetadata("vdi bat offset overflow".into()))?;
            if bat_end > file_len || offset_blocks < 0x190 {
                return Err(BlockError::InvalidMetadata(
                    "vdi BAT out of file bounds".into(),
                ));
            }
            let mut raw = vec![0u8; bat_bytes];
            file.seek(SeekFrom::Start(offset_blocks))?;
            file.read_exact(&mut raw)?;
            raw.as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect()
        } else {
            // Fixed image: ensure file actually contains offset_data + disk_size.
            let end = offset_data
                .checked_add(disk_size)
                .ok_or_else(|| BlockError::InvalidMetadata("vdi fixed size overflow".into()))?;
            if end > file_len {
                return Err(BlockError::InvalidMetadata(
                    "vdi fixed image truncated".into(),
                ));
            }
            Vec::new()
        };

        Ok(Self {
            file: Mutex::new(file),
            header: VdiHeader {
                version_major,
                version_minor,
                image_type,
                offset_blocks,
                offset_data,
                disk_size,
                block_size,
                blocks_in_hdd,
                blocks_allocated,
            },
            bat,
            writable,
        })
    }

    fn allocate_block(&mut self, block_idx: usize) -> BlockResult<u32> {
        let new_slot = self.header.blocks_allocated;
        let block_size = self.header.block_size;
        let phys_offset =
            self.header
                .offset_data
                .checked_add((new_slot as u64).checked_mul(block_size).ok_or_else(|| {
                    BlockError::InvalidMetadata("vdi data offset overflow".into())
                })?)
                .ok_or_else(|| BlockError::InvalidMetadata("vdi data offset overflow".into()))?;

        {
            let mut f = self.file.lock().unwrap();
            let file_len = f.metadata()?.len();
            let target_end = phys_offset
                .checked_add(block_size)
                .ok_or_else(|| BlockError::InvalidMetadata("vdi extend overflow".into()))?;
            if target_end > file_len {
                f.set_len(target_end)?;
            } else {
                // Zero existing space if file was pre-extended.
                let zeros = vec![0u8; block_size.min(64 * 1024) as usize];
                let mut written = 0u64;
                f.seek(SeekFrom::Start(phys_offset))?;
                while written < block_size {
                    let chunk = ((block_size - written) as usize).min(zeros.len());
                    f.write_all(&zeros[..chunk])?;
                    written += chunk as u64;
                }
            }

            // Update BAT entry on disk.
            let bat_off = self.header.offset_blocks + (block_idx as u64) * 4;
            f.seek(SeekFrom::Start(bat_off))?;
            f.write_all(&new_slot.to_le_bytes())?;

            // Update blocks_allocated in header.
            let next_alloc = new_slot
                .checked_add(1)
                .ok_or_else(|| BlockError::InvalidMetadata("vdi block counter overflow".into()))?;
            f.seek(SeekFrom::Start(0x184))?;
            f.write_all(&next_alloc.to_le_bytes())?;
            self.header.blocks_allocated = next_alloc;
        }

        self.bat[block_idx] = new_slot;
        Ok(new_slot)
    }
}

impl BlockDevice for VdiImage {
    fn size_bytes(&self) -> u64 {
        self.header.disk_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }

        let mut f = self.file.lock().unwrap();
        if self.header.image_type == VDI_TYPE_FIXED {
            f.seek(SeekFrom::Start(self.header.offset_data + offset))?;
            f.read_exact(buf)?;
            return Ok(());
        }

        let block_size = self.header.block_size;
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let block_idx = (guest_off / block_size) as usize;
            let in_block = guest_off % block_size;
            let take = ((block_size - in_block) as usize).min(buf.len() - done);

            let slot = *self.bat.get(block_idx).ok_or_else(|| {
                BlockError::InvalidMetadata("vdi block index out of BAT bounds".into())
            })?;
            if slot == VDI_BAT_UNALLOCATED || slot == VDI_BAT_DISCARDED {
                buf[done..done + take].fill(0);
            } else {
                let phys = self
                    .header
                    .offset_data
                    .checked_add(
                        (slot as u64)
                            .checked_mul(block_size)
                            .and_then(|v| v.checked_add(in_block))
                            .ok_or_else(|| {
                                BlockError::InvalidMetadata("vdi phys read overflow".into())
                            })?,
                    )
                    .ok_or_else(|| BlockError::InvalidMetadata("vdi phys read overflow".into()))?;
                let file_len = f.metadata()?.len();
                if phys.saturating_add(take as u64) > file_len {
                    return Err(BlockError::InvalidMetadata(
                        "vdi allocated block past EOF".into(),
                    ));
                }
                f.seek(SeekFrom::Start(phys))?;
                f.read_exact(&mut buf[done..done + take])?;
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

        if self.header.image_type == VDI_TYPE_FIXED {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(self.header.offset_data + offset))?;
            f.write_all(buf)?;
            return Ok(());
        }

        let block_size = self.header.block_size;
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let block_idx = (guest_off / block_size) as usize;
            let in_block = guest_off % block_size;
            let take = ((block_size - in_block) as usize).min(buf.len() - done);

            let mut slot = *self.bat.get(block_idx).ok_or_else(|| {
                BlockError::InvalidMetadata("vdi block index out of BAT bounds".into())
            })?;
            if slot == VDI_BAT_UNALLOCATED || slot == VDI_BAT_DISCARDED {
                if buf[done..done + take].iter().all(|&b| b == 0) {
                    done += take;
                    continue;
                }
                slot = self.allocate_block(block_idx)?;
            }

            let phys = self
                .header
                .offset_data
                .checked_add(
                    (slot as u64)
                        .checked_mul(block_size)
                        .and_then(|v| v.checked_add(in_block))
                        .ok_or_else(|| {
                            BlockError::InvalidMetadata("vdi phys write overflow".into())
                        })?,
                )
                .ok_or_else(|| BlockError::InvalidMetadata("vdi phys write overflow".into()))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("rqem_vdi_{name}_{nanos}.vdi"))
    }

    fn make_dynamic_vdi(path: &Path, block_size: u32, blocks: u32) {
        let offset_blocks = 512u32;
        let bat_bytes = blocks * 4;
        let offset_data = (offset_blocks + bat_bytes).div_ceil(512) * 512;
        let disk_size = (block_size as u64) * (blocks as u64);

        let mut img = vec![0u8; offset_data as usize];
        img[..39].copy_from_slice(b"<<< Oracle VM VirtualBox Disk Image >>>");
        img[0x40..0x44].copy_from_slice(&VDI_SIGNATURE.to_le_bytes());
        img[0x44..0x46].copy_from_slice(&1u16.to_le_bytes());
        img[0x46..0x48].copy_from_slice(&1u16.to_le_bytes());
        img[0x4C..0x50].copy_from_slice(&VDI_TYPE_DYNAMIC.to_le_bytes());
        img[0x154..0x158].copy_from_slice(&offset_blocks.to_le_bytes());
        img[0x158..0x15C].copy_from_slice(&offset_data.to_le_bytes());
        img[0x170..0x178].copy_from_slice(&disk_size.to_le_bytes());
        img[0x178..0x17C].copy_from_slice(&block_size.to_le_bytes());
        img[0x180..0x184].copy_from_slice(&blocks.to_le_bytes());
        img[0x184..0x188].copy_from_slice(&0u32.to_le_bytes());

        for i in 0..blocks as usize {
            let off = offset_blocks as usize + i * 4;
            img[off..off + 4].copy_from_slice(&VDI_BAT_UNALLOCATED.to_le_bytes());
        }
        std::fs::write(path, img).unwrap();
    }

    #[test]
    fn vdi_dynamic_read_write_reopen() {
        let path = temp_path("dyn");
        make_dynamic_vdi(&path, 4096, 4);

        {
            let mut vdi = VdiImage::open(&path, true).unwrap();
            assert_eq!(vdi.size_bytes(), 16384);
            let mut buf = [0xAAu8; 16];
            vdi.read_at(0, &mut buf).unwrap();
            assert_eq!(buf, [0u8; 16]);

            // Write across block boundary (block 0 -> block 1).
            let payload: Vec<u8> = (0..100).map(|i| i as u8).collect();
            vdi.write_at(4050, &payload).unwrap();
            vdi.flush().unwrap();
        }

        let vdi = VdiImage::open(&path, false).unwrap();
        assert_eq!(vdi.header.blocks_allocated, 2);
        let mut out = vec![0u8; 100];
        vdi.read_at(4050, &mut out).unwrap();
        assert_eq!(out, (0..100).map(|i| i as u8).collect::<Vec<_>>());

        let _ = std::fs::remove_file(&path);
    }
}
