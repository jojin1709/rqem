//! Raw disk image: the file *is* the disk (QEMU `raw-posix`).

use crate::{BlockDevice, BlockError, BlockResult};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub struct RawImage {
    file: Mutex<File>,
    size: u64,
    readonly: bool,
}

impl RawImage {
    pub fn open(path: &Path) -> BlockResult<Self> {
        Self::open_inner(path, false)
    }

    pub fn open_readonly(path: &Path) -> BlockResult<Self> {
        Self::open_inner(path, true)
    }

    fn open_inner(path: &Path, readonly: bool) -> BlockResult<Self> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        if !readonly {
            opts.write(true);
        }
        let file = opts.open(path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            file: Mutex::new(file),
            size,
            readonly,
        })
    }
}

impl BlockDevice for RawImage {
    fn size_bytes(&self) -> u64 {
        self.size
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
        self.check_range(offset, buf.len())?;
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset))?;
        f.read_exact(buf)?;
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> BlockResult<()> {
        if self.readonly {
            return Err(BlockError::ReadOnly);
        }
        self.check_range(offset, buf.len())?;
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(buf)?;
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

    #[test]
    fn raw_roundtrip() {
        let path = std::env::temp_dir().join(format!("rqem-raw-{}.img", std::process::id()));
        std::fs::write(&path, vec![0u8; 8192]).unwrap();
        let mut img = RawImage::open(&path).unwrap();
        assert_eq!(img.size_bytes(), 8192);
        img.write_at(512, &[1, 2, 3, 4]).unwrap();
        let mut buf = [0u8; 4];
        img.read_at(512, &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);
        assert!(img.read_at(8190, &mut buf).is_err());
        img.flush().unwrap();

        let mut ro = RawImage::open_readonly(&path).unwrap();
        assert!(matches!(ro.write_at(0, &[9]), Err(BlockError::ReadOnly)));
        ro.read_at(512, &mut buf).unwrap();
        assert_eq!(buf, [1, 2, 3, 4]);
        let _ = std::fs::remove_file(path);
    }
}
