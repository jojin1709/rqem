//! Error type for [`crate::memory`] and bus accesses.
//!
//! Deliberately dependency-free (no `thiserror`): the core crates stay
//! zero-dependency so `cargo check --workspace` is fast on a stock Windows
//! toolchain with no MSYS2/glib/pixman.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    /// Access runs past the end of guest RAM.
    OutOfBounds { addr: u64, len: usize, size: u64 },
    /// Access size is not 1, 2, 4 or 8 bytes.
    InvalidAccessSize(u8),
    /// Firmware image does not fit below the 1 MiB legacy boundary.
    FirmwareTooLarge { len: usize },
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CoreError::OutOfBounds { addr, len, size } => write!(
                f,
                "guest memory access out of bounds: addr={addr:#x} len={len} ram_size={size:#x}"
            ),
            CoreError::InvalidAccessSize(s) => {
                write!(f, "invalid access size {s} (expected 1, 2, 4 or 8)")
            }
            CoreError::FirmwareTooLarge { len } => {
                write!(f, "firmware image of {len} bytes does not fit below 1 MiB")
            }
        }
    }
}

impl std::error::Error for CoreError {}

pub type CoreResult<T> = Result<T, CoreError>;
