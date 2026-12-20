//! Microsoft Virtual Hard Disk (`.vhd`) backend.
//!
//! Supports fixed (`disk_type = 2`) and dynamic (`disk_type = 3`) VHD images,
//! including on-write block allocation with sector bitmap maintenance and
//! trailing footer preservation.
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use crate::{BlockDevice, BlockError, BlockResult};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub const VHD_COOKIE: &[u8; 8] = b"conectix";
const VHD_DYNAMIC_COOKIE: &[u8; 8] = b"cxsparse";
const VHD_TYPE_FIXED: u32 = 2;
const VHD_TYPE_DYNAMIC: u32 = 3;
const VHD_FOOTER_LEN: u64 = 512;
const VHD_BAT_UNUSED: u32 = 0xFFFF_FFFF;
const SECTOR_SIZE: u64 = 512;
const MAX_VHD_ENTRIES: usize = 4 * 1024 * 1024;
const MAX_VHD_BLOCK_SIZE: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct VhdHeader {
    pub disk_type: u32,
    pub current_size: u64,
    pub data_offset: u64,
    pub block_size: u64,
    pub table_offset: u64,
}

pub struct VhdImage {
    file: Mutex<File>,
    pub header: VhdHeader,
    footer: [u8; 512],
    bat: Vec<u32>,
    bitmap_bytes: u64,
    writable: bool,
}

fn read_u32_be(b: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn read_u64_be(b: &[u8], off: usize) -> u64 {
    u64::from_be_bytes(b[off..off + 8].try_into().unwrap())
}

impl VhdImage {
    pub fn open(path: &Path, writable: bool) -> BlockResult<Self> {
        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < VHD_FOOTER_LEN {
            return Err(BlockError::InvalidMetadata(
                "vhd file too small for footer".into(),
            ));
        }

        let mut footer = [0u8; 512];
        file.seek(SeekFrom::Start(file_len - VHD_FOOTER_LEN))?;
        file.read_exact(&mut footer)?;
        if &footer[0..8] != VHD_COOKIE {
            return Err(BlockError::InvalidMetadata("bad vhd footer cookie".into()));
        }

        let data_offset = read_u64_be(&footer, 16);
        let current_size = read_u64_be(&footer, 48);
        let disk_type = read_u32_be(&footer, 60);

        match disk_type {
            VHD_TYPE_FIXED => {
                if current_size > file_len - VHD_FOOTER_LEN {
                    return Err(BlockError::InvalidMetadata(
                        "vhd fixed image truncated".into(),
                    ));
                }
                Ok(Self {
                    file: Mutex::new(file),
                    header: VhdHeader {
                        disk_type,
                        current_size,
                        data_offset,
                        block_size: 0,
                        table_offset: 0,
                    },
                    footer,
                    bat: Vec::new(),
                    bitmap_bytes: 0,
                    writable,
                })
            }
            VHD_TYPE_DYNAMIC => {
                if data_offset
                    .checked_add(1024)
                    .is_none_or(|e| e > file_len - VHD_FOOTER_LEN)
                {
                    return Err(BlockError::InvalidMetadata(
                        "vhd dynamic header out of bounds".into(),
                    ));
                }
                let mut dyn_hdr = [0u8; 1024];
                file.seek(SeekFrom::Start(data_offset))?;
                file.read_exact(&mut dyn_hdr)?;
                if &dyn_hdr[0..8] != VHD_DYNAMIC_COOKIE {
                    return Err(BlockError::InvalidMetadata(
                        "bad vhd dynamic header cookie".into(),
                    ));
                }
                let table_offset = read_u64_be(&dyn_hdr, 16);
                let max_entries = read_u32_be(&dyn_hdr, 28) as usize;
                let block_size = read_u32_be(&dyn_hdr, 32) as u64;

                if max_entries > MAX_VHD_ENTRIES {
                    return Err(BlockError::InvalidMetadata(
                        "vhd max_table_entries exceeds safety cap".into(),
                    ));
                }
                if block_size == 0
                    || block_size > MAX_VHD_BLOCK_SIZE
                    || !block_size.is_power_of_two()
                    || block_size < SECTOR_SIZE
                {
                    return Err(BlockError::InvalidMetadata(format!(
                        "invalid vhd block size {block_size}"
                    )));
                }
                let bat_bytes = max_entries
                    .checked_mul(4)
                    .ok_or_else(|| BlockError::InvalidMetadata("vhd bat size overflow".into()))?;
                if table_offset
                    .checked_add(bat_bytes as u64)
                    .is_none_or(|e| e > file_len - VHD_FOOTER_LEN)
                {
                    return Err(BlockError::InvalidMetadata(
                        "vhd BAT out of file bounds".into(),
                    ));
                }
                let mut raw_bat = vec![0u8; bat_bytes];
                file.seek(SeekFrom::Start(table_offset))?;
                file.read_exact(&mut raw_bat)?;
                let bat = raw_bat
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_be_bytes(*c))
                    .collect();

                let sectors_per_block = block_size / SECTOR_SIZE;
                let raw_bm = sectors_per_block.div_ceil(8);
                let bitmap_bytes = raw_bm.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;

                Ok(Self {
                    file: Mutex::new(file),
                    header: VhdHeader {
                        disk_type,
                        current_size,
                        data_offset,
                        block_size,
                        table_offset,
                    },
                    footer,
                    bat,
                    bitmap_bytes,
                    writable,
                })
            }
            _ => Err(BlockError::UnsupportedFeature(
                "vhd disk type (only fixed and dynamic supported)",
            )),
        }
    }

    fn allocate_block(&mut self, block_idx: usize) -> BlockResult<u32> {
        let mut f = self.file.lock().unwrap();
        let file_len = f.metadata()?.len();
        let block_start = file_len
            .checked_sub(VHD_FOOTER_LEN)
            .ok_or_else(|| BlockError::InvalidMetadata("vhd file missing footer".into()))?;
        let aligned_start = block_start.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let sector_num: u32 = (aligned_start / SECTOR_SIZE)
            .try_into()
            .map_err(|_| BlockError::InvalidMetadata("vhd exceeded 2 TiB sector limit".into()))?;

        let total_new = self
            .bitmap_bytes
            .checked_add(self.header.block_size)
            .ok_or_else(|| BlockError::InvalidMetadata("vhd block alloc overflow".into()))?;
        let new_footer_off = aligned_start
            .checked_add(total_new)
            .ok_or_else(|| BlockError::InvalidMetadata("vhd block alloc overflow".into()))?;

        // Write zeroed bitmap + block, then trailing footer copy.
        f.set_len(new_footer_off + VHD_FOOTER_LEN)?;
        // Mark all sectors in bitmap as present (0xFF) for simplicity and correctness.
        let bm = vec![0xFFu8; self.bitmap_bytes as usize];
        f.seek(SeekFrom::Start(aligned_start))?;
        f.write_all(&bm)?;
        f.seek(SeekFrom::Start(new_footer_off))?;
        f.write_all(&self.footer)?;

        // Update BAT entry on disk.
        let bat_off = self.header.table_offset + (block_idx as u64) * 4;
        f.seek(SeekFrom::Start(bat_off))?;
        f.write_all(&sector_num.to_be_bytes())?;

        self.bat[block_idx] = sector_num;
        Ok(sector_num)
    }
}

impl BlockDevice for VhdImage {
    fn size_bytes(&self) -> u64 {
        self.header.current_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }

        let mut f = self.file.lock().unwrap();
        if self.header.disk_type == VHD_TYPE_FIXED {
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)?;
            return Ok(());
        }

        let block_size = self.header.block_size;
        let file_len = f.metadata()?.len();
        let data_limit = file_len.saturating_sub(VHD_FOOTER_LEN);
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let block_idx = (guest_off / block_size) as usize;
            let in_block = guest_off % block_size;
            let take = ((block_size - in_block) as usize).min(buf.len() - done);

            let sec = *self.bat.get(block_idx).ok_or_else(|| {
                BlockError::InvalidMetadata("vhd block index out of BAT bounds".into())
            })?;
            if sec == VHD_BAT_UNUSED {
                buf[done..done + take].fill(0);
            } else {
                let phys = (sec as u64)
                    .checked_mul(SECTOR_SIZE)
                    .and_then(|v| v.checked_add(self.bitmap_bytes))
                    .and_then(|v| v.checked_add(in_block))
                    .ok_or_else(|| BlockError::InvalidMetadata("vhd phys read overflow".into()))?;
                if phys.saturating_add(take as u64) > data_limit {
                    return Err(BlockError::InvalidMetadata(
                        "vhd allocated block past EOF".into(),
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

        if self.header.disk_type == VHD_TYPE_FIXED {
            let mut f = self.file.lock().unwrap();
            f.seek(SeekFrom::Start(offset))?;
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

            let mut sec = *self.bat.get(block_idx).ok_or_else(|| {
                BlockError::InvalidMetadata("vhd block index out of BAT bounds".into())
            })?;
            if sec == VHD_BAT_UNUSED {
                if buf[done..done + take].iter().all(|&b| b == 0) {
                    done += take;
                    continue;
                }
                sec = self.allocate_block(block_idx)?;
            }

            let phys = (sec as u64)
                .checked_mul(SECTOR_SIZE)
                .and_then(|v| v.checked_add(self.bitmap_bytes))
                .and_then(|v| v.checked_add(in_block))
                .ok_or_else(|| BlockError::InvalidMetadata("vhd phys write overflow".into()))?;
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
        std::env::temp_dir().join(format!("rqem_vhd_{name}_{nanos}.vhd"))
    }

    fn make_dynamic_vhd(path: &Path, block_size: u32, blocks: u32) {
        let disk_size = (block_size as u64) * (blocks as u64);
        let mut footer = [0u8; 512];
        footer[0..8].copy_from_slice(VHD_COOKIE);
        footer[16..24].copy_from_slice(&512u64.to_be_bytes());
        footer[48..56].copy_from_slice(&disk_size.to_be_bytes());
        footer[60..64].copy_from_slice(&VHD_TYPE_DYNAMIC.to_be_bytes());

        let mut dyn_hdr = [0u8; 1024];
        dyn_hdr[0..8].copy_from_slice(VHD_DYNAMIC_COOKIE);
        dyn_hdr[16..24].copy_from_slice(&1536u64.to_be_bytes());
        dyn_hdr[28..32].copy_from_slice(&blocks.to_be_bytes());
        dyn_hdr[32..36].copy_from_slice(&block_size.to_be_bytes());

        let mut img = Vec::new();
        img.extend_from_slice(&footer); // header copy
        img.extend_from_slice(&dyn_hdr);
        for _ in 0..blocks {
            img.extend_from_slice(&VHD_BAT_UNUSED.to_be_bytes());
        }
        // Align to 512 before footer.
        while img.len() % 512 != 0 {
            img.push(0);
        }
        img.extend_from_slice(&footer);
        std::fs::write(path, img).unwrap();
    }

    #[test]
    fn vhd_dynamic_read_write_reopen() {
        let path = temp_path("dyn");
        make_dynamic_vhd(&path, 4096, 4);

        {
            let mut vhd = VhdImage::open(&path, true).unwrap();
            assert_eq!(vhd.size_bytes(), 16384);
            let mut zero = [0xEEu8; 32];
            vhd.read_at(0, &mut zero).unwrap();
            assert_eq!(zero, [0u8; 32]);

            let data: Vec<u8> = (0..120).map(|i| (i * 3) as u8).collect();
            vhd.write_at(4040, &data).unwrap();
            vhd.flush().unwrap();
        }

        let vhd = VhdImage::open(&path, false).unwrap();
        let mut out = vec![0u8; 120];
        vhd.read_at(4040, &mut out).unwrap();
        assert_eq!(out, (0..120).map(|i| (i * 3) as u8).collect::<Vec<_>>());

        let _ = std::fs::remove_file(&path);
    }
}
