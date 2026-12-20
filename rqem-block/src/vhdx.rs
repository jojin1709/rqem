//! Microsoft VHDX (`.vhdx`) backend.
//!
//! Parses VHDX region table, metadata table, and 64-bit Block Allocation Table
//! (BAT) for reading fixed and dynamic VHDX images, plus writes to
//! already-allocated payload blocks. Writing to unallocated dynamic blocks
//! returns `BlockError::UnsupportedFeature` until full VHDX log replay & block
//! allocation are implemented.
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use crate::{BlockDevice, BlockError, BlockResult};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub const VHDX_SIGNATURE: &[u8; 8] = b"vhdxfile";
const VHDX_REGION_SIG: &[u8; 4] = b"regi";
const VHDX_METADATA_SIG: &[u8; 8] = b"metadata";

// GUIDs in little-endian Microsoft mixed-endian wire layout.
const GUID_BAT: [u8; 16] = [
    0x66, 0x77, 0xC2, 0x2D, 0x23, 0xF6, 0x00, 0x42, 0x9D, 0x64, 0x11, 0x5E, 0x9B, 0xFD, 0x4A, 0x08,
];
const GUID_METADATA: [u8; 16] = [
    0x06, 0xA2, 0x7C, 0x8B, 0x90, 0x47, 0x9A, 0x4B, 0xB8, 0xFE, 0x57, 0x5F, 0x05, 0x0F, 0x88, 0x6E,
];
const GUID_FILE_PARAMS: [u8; 16] = [
    0x37, 0x67, 0xA1, 0xCA, 0x36, 0xFA, 0x43, 0x4D, 0xB3, 0xB6, 0x33, 0xF0, 0xAA, 0x44, 0xE7, 0x6B,
];
const GUID_VIRTUAL_DISK_SIZE: [u8; 16] = [
    0x24, 0x42, 0xA5, 0x2F, 0x1B, 0xCD, 0x76, 0x48, 0xB2, 0x11, 0x5D, 0xBE, 0xD8, 0x3B, 0xF4, 0xB8,
];

const PAYLOAD_BLOCK_FULLY_PRESENT: u64 = 6;
const MAX_VHDX_BLOCK_SIZE: u64 = 256 * 1024 * 1024;
const MAX_BAT_ENTRIES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct VhdxHeader {
    pub virtual_disk_size: u64,
    pub block_size: u64,
    pub chunk_ratio: u64,
}

pub struct VhdxImage {
    file: Mutex<File>,
    pub header: VhdxHeader,
    /// Full BAT entries (payload + interleaved sector bitmap entries).
    bat: Vec<u64>,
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

impl VhdxImage {
    pub fn open(path: &Path, writable: bool) -> BlockResult<Self> {
        let mut file = OpenOptions::new().read(true).write(writable).open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < 1024 * 1024 {
            return Err(BlockError::InvalidMetadata(
                "vhdx file too small (< 1 MiB)".into(),
            ));
        }

        let mut sig = [0u8; 8];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut sig)?;
        if &sig != VHDX_SIGNATURE {
            return Err(BlockError::InvalidMetadata("bad vhdx signature".into()));
        }

        // Region table sits at 192 KiB (primary) and 256 KiB (backup).
        let mut reg_buf = [0u8; 64 * 1024];
        file.seek(SeekFrom::Start(192 * 1024))?;
        file.read_exact(&mut reg_buf)?;
        if &reg_buf[0..4] != VHDX_REGION_SIG {
            return Err(BlockError::InvalidMetadata(
                "bad vhdx region table signature".into(),
            ));
        }
        let entry_count = read_u32_le(&reg_buf, 8) as usize;
        if entry_count > 2047 {
            return Err(BlockError::InvalidMetadata(
                "vhdx region table entry count too large".into(),
            ));
        }

        let mut bat_off = None;
        let mut bat_len = 0u64;
        let mut meta_off = None;
        let mut meta_len = 0u64;

        for i in 0..entry_count {
            let base = 16 + i * 32;
            let guid = &reg_buf[base..base + 16];
            let foff = read_u64_le(&reg_buf, base + 16);
            let flen = read_u32_le(&reg_buf, base + 24) as u64;
            if guid == GUID_BAT {
                bat_off = Some(foff);
                bat_len = flen;
            } else if guid == GUID_METADATA {
                meta_off = Some(foff);
                meta_len = flen;
            }
        }

        let bat_off =
            bat_off.ok_or_else(|| BlockError::InvalidMetadata("vhdx missing BAT region".into()))?;
        let meta_off = meta_off
            .ok_or_else(|| BlockError::InvalidMetadata("vhdx missing metadata region".into()))?;
        if meta_off.checked_add(meta_len).is_none_or(|e| e > file_len) || meta_len < 64 {
            return Err(BlockError::InvalidMetadata(
                "vhdx metadata region out of bounds".into(),
            ));
        }

        // Read metadata table header + entries (max 64 KiB).
        let mut meta_hdr = [0u8; 64 * 1024];
        let meta_read = (meta_len as usize).min(meta_hdr.len());
        file.seek(SeekFrom::Start(meta_off))?;
        file.read_exact(&mut meta_hdr[..meta_read])?;
        if &meta_hdr[0..8] != VHDX_METADATA_SIG {
            return Err(BlockError::InvalidMetadata(
                "bad vhdx metadata table signature".into(),
            ));
        }
        let meta_count = read_u16_le(&meta_hdr, 10) as usize;
        let mut block_size = None;
        let mut virtual_disk_size = None;

        for i in 0..meta_count {
            let base = 32 + i * 32;
            if base + 32 > meta_read {
                break;
            }
            let guid = &meta_hdr[base..base + 16];
            let item_off = read_u32_le(&meta_hdr, base + 16) as u64;
            let item_len = read_u32_le(&meta_hdr, base + 20) as u64;
            if guid == GUID_FILE_PARAMS && item_len >= 4 {
                let mut p = [0u8; 4];
                file.seek(SeekFrom::Start(meta_off + item_off))?;
                file.read_exact(&mut p)?;
                block_size = Some(u32::from_le_bytes(p) as u64);
            } else if guid == GUID_VIRTUAL_DISK_SIZE && item_len >= 8 {
                let mut p = [0u8; 8];
                file.seek(SeekFrom::Start(meta_off + item_off))?;
                file.read_exact(&mut p)?;
                virtual_disk_size = Some(u64::from_le_bytes(p));
            }
        }

        let block_size = block_size.ok_or_else(|| {
            BlockError::InvalidMetadata("vhdx missing file parameters block size".into())
        })?;
        let virtual_disk_size = virtual_disk_size
            .ok_or_else(|| BlockError::InvalidMetadata("vhdx missing virtual disk size".into()))?;
        if block_size == 0 || block_size > MAX_VHDX_BLOCK_SIZE || !block_size.is_power_of_two() {
            return Err(BlockError::InvalidMetadata(format!(
                "invalid vhdx block size {block_size}"
            )));
        }

        let chunk_ratio = ((1u64 << 23) * 512) / block_size;
        let bat_entries = (bat_len / 8) as usize;
        if bat_entries > MAX_BAT_ENTRIES
            || bat_off.checked_add(bat_len).is_none_or(|e| e > file_len)
        {
            return Err(BlockError::InvalidMetadata(
                "vhdx BAT region out of bounds or too large".into(),
            ));
        }

        let mut raw_bat = vec![0u8; bat_entries * 8];
        file.seek(SeekFrom::Start(bat_off))?;
        file.read_exact(&mut raw_bat)?;
        let bat = raw_bat
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();

        Ok(Self {
            file: Mutex::new(file),
            header: VhdxHeader {
                virtual_disk_size,
                block_size,
                chunk_ratio,
            },
            bat,
            writable,
        })
    }

    fn payload_bat_index(&self, block_idx: u64) -> usize {
        // Every `chunk_ratio` payload blocks are followed by 1 sector-bitmap entry.
        (block_idx + (block_idx / self.header.chunk_ratio)) as usize
    }
}

impl BlockDevice for VhdxImage {
    fn size_bytes(&self) -> u64 {
        self.header.virtual_disk_size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        if buf.is_empty() {
            return Ok(());
        }

        let block_size = self.header.block_size;
        let mut f = self.file.lock().unwrap();
        let file_len = f.metadata()?.len();
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let block_idx = guest_off / block_size;
            let in_block = guest_off % block_size;
            let take = ((block_size - in_block) as usize).min(buf.len() - done);

            let entry = *self
                .bat
                .get(self.payload_bat_index(block_idx))
                .ok_or_else(|| {
                    BlockError::InvalidMetadata("vhdx BAT index out of bounds".into())
                })?;
            let state = entry & 0x7;
            let file_offset_mb = (entry >> 20) << 20;
            if state == PAYLOAD_BLOCK_FULLY_PRESENT {
                let phys = file_offset_mb
                    .checked_add(in_block)
                    .ok_or_else(|| BlockError::InvalidMetadata("vhdx phys read overflow".into()))?;
                if phys.saturating_add(take as u64) > file_len {
                    return Err(BlockError::InvalidMetadata(
                        "vhdx payload block past EOF".into(),
                    ));
                }
                f.seek(SeekFrom::Start(phys))?;
                f.read_exact(&mut buf[done..done + take])?;
            } else {
                buf[done..done + take].fill(0);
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

        let block_size = self.header.block_size;
        let mut f = self.file.lock().unwrap();
        let mut done = 0usize;
        while done < buf.len() {
            let guest_off = offset + done as u64;
            let block_idx = guest_off / block_size;
            let in_block = guest_off % block_size;
            let take = ((block_size - in_block) as usize).min(buf.len() - done);

            let entry = *self
                .bat
                .get(self.payload_bat_index(block_idx))
                .ok_or_else(|| {
                    BlockError::InvalidMetadata("vhdx BAT index out of bounds".into())
                })?;
            let state = entry & 0x7;
            if state != PAYLOAD_BLOCK_FULLY_PRESENT {
                return Err(BlockError::UnsupportedFeature(
                    "write to unallocated VHDX dynamic block (read-only for sparse VHDX)",
                ));
            }
            let phys = ((entry >> 20) << 20)
                .checked_add(in_block)
                .ok_or_else(|| BlockError::InvalidMetadata("vhdx phys write overflow".into()))?;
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
