//! QEMU debug console (`-debugcon`, default port `0x402`).
//!
//! The shipped SeaBIOS (`pc-bios/bios-256k.bin`) is built with
//! `CONFIG_DEBUG_PORT=0x402`, so SeaBIOS log output lands here, not on
//! COM1. Wiring this device to stdout is what makes the v0.1 milestone
//! ("BIOS output appears") observable at all.

use rqem_core::{BusCtx, PioDevice};
use std::io::Write;

pub struct DebugCon {
    output: Box<dyn Write + Send>,
}

impl DebugCon {
    pub fn new(output: Box<dyn Write + Send>) -> Self {
        Self { output }
    }
}

impl PioDevice for DebugCon {
    fn pio_read(&mut self, _port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        0xE9
    }

    fn pio_write(&mut self, _port: u16, _size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let _ = self.output.write_all(&[value as u8]);
        let _ = self.output.flush();
    }
}
