//! `rqem-block` — disk images for RQEM.
//!
//! Formats (modelled on `qemu-master/block/qcow2.c` + `qcow2.h`, and
//! `qemu-master/block/raw-format.c`):
//! - `raw`: whole file is the disk.
//! - `qcow2`: v2/v3 copy-on-write with refcount table growth & backing files.
//! - `vdi`: VirtualBox v1.1 fixed and dynamic images (read/write).
//! - `vmdk`: VMware monolithicSparse (`KDMV`) images (read/write).
//! - `vhd`: Microsoft fixed and dynamic VHD images (read/write).
//! - `vhdx`: Microsoft VHDX images (read + write to allocated blocks).

mod qcow2;
mod raw;
mod vdi;
mod vhd;
mod vhdx;
mod vmdk;

pub use qcow2::{Qcow2Header, Qcow2Image};
pub use raw::RawImage;
pub use vdi::{VdiHeader, VdiImage};
pub use vhd::{VhdHeader, VhdImage};
pub use vhdx::{VhdxHeader, VhdxImage};
pub use vmdk::{VmdkHeader, VmdkImage};

use std::fmt;
use std::io;
use std::path::Path;

#[derive(Debug)]
pub enum BlockError {
    Io(io::Error),
    BadMagic { found: u32 },
    UnsupportedVersion(u32),
    UnsupportedFeature(&'static str),
    CompressedCluster { guest_offset: u64 },
    WriteToUnallocated { guest_offset: u64 },
    OutOfRange { offset: u64, len: usize, size: u64 },
    ReadOnly,
    InvalidMetadata(String),
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockError::Io(e) => write!(f, "io error: {e}"),
            BlockError::BadMagic { found } => {
                write!(f, "bad qcow2 magic {found:#010x} (expected 0x514649fb)")
            }
            BlockError::UnsupportedVersion(v) => write!(f, "unsupported qcow2 version {v}"),
            BlockError::UnsupportedFeature(what) => {
                write!(f, "unsupported qcow2 feature: {what}")
            }
            BlockError::CompressedCluster { guest_offset } => write!(
                f,
                "qcow2 compressed cluster at guest offset {guest_offset:#x} not supported in v0.1"
            ),
            BlockError::WriteToUnallocated { guest_offset } => write!(
                f,
                "write to unallocated qcow2 cluster at {guest_offset:#x} not supported in v0.1 \
                 (allocation-on-write requires refcount management)"
            ),
            BlockError::OutOfRange { offset, len, size } => write!(
                f,
                "block access out of range: offset={offset:#x} len={len} image_size={size:#x}"
            ),
            BlockError::ReadOnly => write!(f, "image opened read-only"),
            BlockError::InvalidMetadata(msg) => write!(f, "invalid qcow2 metadata: {msg}"),
        }
    }
}

impl std::error::Error for BlockError {}

impl From<io::Error> for BlockError {
    fn from(e: io::Error) -> Self {
        BlockError::Io(e)
    }
}

pub type BlockResult<T> = Result<T, BlockError>;

/// Uniform random-access interface used by virtio-blk (and later AHCI/NVMe).
pub trait BlockDevice: Send {
    /// Virtual disk size in bytes.
    fn size_bytes(&self) -> u64;
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> BlockResult<()>;
    /// Flush host writes to stable storage (virtio-blk FLUSH request).
    fn flush(&mut self) -> BlockResult<()> {
        Ok(())
    }

    fn check_range(&self, offset: u64, len: usize) -> BlockResult<()> {
        let size = self.size_bytes();
        let end = offset.checked_add(len as u64);
        match end {
            Some(e) if e <= size => Ok(()),
            _ => Err(BlockError::OutOfRange { offset, len, size }),
        }
    }
}

/// Open a disk image, sniffing the format from the first 4 bytes
/// (`QFI\xfb` = qcow2, anything else = raw). Mirrors QEMU's
/// `bdrv_find_format` probe order for the formats we support.
pub fn open_image(path: &Path) -> BlockResult<Box<dyn BlockDevice>> {
    open_image_mode(path, false)
}

/// Open read-only (CD-ROM media): writes fail with [`BlockError::ReadOnly`].
pub fn open_image_readonly(path: &Path) -> BlockResult<Box<dyn BlockDevice>> {
    open_image_mode(path, true)
}

fn open_image_mode(path: &Path, readonly: bool) -> BlockResult<Box<dyn BlockDevice>> {
    open_image_with_depth(path, readonly, 0)
}

pub(crate) fn open_image_with_depth(
    path: &Path,
    readonly: bool,
    depth: usize,
) -> BlockResult<Box<dyn BlockDevice>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let file_len = f.metadata()?.len();
    let mut head = [0u8; 0x48];
    let n = f.read(&mut head)?;

    // 1. QEMU qcow2 ("QFI\xfb")
    if n >= 4 && &head[..4] == b"QFI\xfb" {
        drop(f);
        return Ok(Box::new(Qcow2Image::open_with_depth(
            path, !readonly, depth,
        )?));
    }

    // 2. VMware monolithicSparse VMDK ("KDMV")
    if n >= 4 && &head[..4] == b"KDMV" {
        drop(f);
        return Ok(Box::new(VmdkImage::open(path, !readonly)?));
    }

    // 3. VMware text descriptor VMDK (multi-extent) — reject cleanly instead of raw corruption.
    if n >= 21 && &head[..21] == b"# Disk DescriptorFile" {
        return Err(BlockError::UnsupportedFeature(
            "split/text-descriptor VMDK (convert to monolithicSparse or qcow2)",
        ));
    }

    // 4. Microsoft VHDX ("vhdxfile")
    if n >= 8 && &head[..8] == vhdx::VHDX_SIGNATURE {
        drop(f);
        return Ok(Box::new(VhdxImage::open(path, !readonly)?));
    }

    // 5. VirtualBox VDI (0xBEDA_107F signature at offset 0x40)
    if n >= 0x44
        && u32::from_le_bytes([head[0x40], head[0x41], head[0x42], head[0x43]])
            == vdi::VDI_SIGNATURE
    {
        drop(f);
        return Ok(Box::new(VdiImage::open(path, !readonly)?));
    }

    // 6. Microsoft VHD ("conectix" footer in last 512 bytes)
    if file_len >= 512 {
        let mut footer = [0u8; 8];
        if f.seek(SeekFrom::Start(file_len - 512)).is_ok()
            && f.read_exact(&mut footer).is_ok()
            && &footer == vhd::VHD_COOKIE
        {
            drop(f);
            return Ok(Box::new(VhdImage::open(path, !readonly)?));
        }
    }

    drop(f);
    if readonly {
        Ok(Box::new(RawImage::open_readonly(path)?))
    } else {
        Ok(Box::new(RawImage::open(path)?))
    }
}
