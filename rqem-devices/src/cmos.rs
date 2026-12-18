//! MC146818 RTC/CMOS (`0x70/0x71`) — QEMU `hw/rtc/mc146818rtc.c`.
//!
//! SeaBIOS reads the equipment word, base/extended memory sizes and the
//! CMOS checksum from here during POST, so those registers are populated
//! realistically (extended memory from the actual RAM size). Time registers
//! read as midnight 2026-01-01 BCD — adequate for BIOS POST in v0.1.

use rqem_core::{BusCtx, PioDevice};

pub struct CmosRtc {
    index: u8,
    regs: [u8; 128],
}

impl CmosRtc {
    /// `extended_memory_kb` = RAM above 1 MiB, in KiB (capped at 64 MiB-1K
    /// range encoding used by CMOS registers 0x17/0x18/0x30/0x31).
    pub fn new(extended_memory_kb: u32) -> Self {
        let mut regs = [0u8; 128];
        // Time: 00:00:00 BCD, date 01/01/26 (century reg 0x32).
        regs[0x00] = 0x00; // seconds
        regs[0x02] = 0x00; // minutes
        regs[0x04] = 0x00; // hours
        regs[0x06] = 0x04; // day of week (Wednesday, arbitrary)
        regs[0x07] = 0x01; // day of month
        regs[0x08] = 0x01; // month
        regs[0x09] = 0x26; // year (BCD 26)
        regs[0x0A] = 0x20; // update-in-progress=0, UIP off, 24h? keep simple
        regs[0x0B] = 0x02; // DM=0 (BCD), 24h mode, no interrupts
        regs[0x0D] = 0x80; // valid RAM / battery OK
        regs[0x10] = 0x00; // equipment: no floppy etc. (SeaBIOS tolerates)
        regs[0x12] = 0x00; // hard disk info: none
                           // Base memory: 640 KiB = 0x0280.
        regs[0x14] = 0x80;
        regs[0x15] = 0x02;
        // Extended memory (above 1 MiB), KiB.
        let ext = extended_memory_kb.min(0xFFFF);
        regs[0x17] = (ext & 0xFF) as u8;
        regs[0x18] = ((ext >> 8) & 0xFF) as u8;
        // Extended memory again for >16MiB machines (regs 0x30/0x31).
        regs[0x30] = (ext & 0xFF) as u8;
        regs[0x31] = ((ext >> 8) & 0xFF) as u8;
        regs[0x32] = 0x20; // century
                           // RAM above 16 MiB in 64 KiB blocks (regs 0x34/0x35).
        if extended_memory_kb > 15 * 1024 {
            let above_16m_64k = ((extended_memory_kb - 15 * 1024) / 64).min(0xFFFF);
            regs[0x34] = (above_16m_64k & 0xFF) as u8;
            regs[0x35] = ((above_16m_64k >> 8) & 0xFF) as u8;
        }
        let mut rtc = Self { index: 0, regs };
        rtc.update_checksum();
        rtc
    }

    fn update_checksum(&mut self) {
        let part1: u16 = self.regs[0x10..0x2E].iter().map(|&b| b as u16).sum();
        let part2: u16 = self.regs[0x30..0x3E].iter().map(|&b| b as u16).sum();
        let sum = part1.wrapping_add(part2);
        self.regs[0x2E] = ((sum >> 8) & 0xFF) as u8;
        self.regs[0x2F] = (sum & 0xFF) as u8;
    }
}

impl PioDevice for CmosRtc {
    fn pio_read(&mut self, port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        if port == 0x71 {
            self.regs[(self.index & 0x7F) as usize] as u64
        } else {
            0xFF
        }
    }

    fn pio_write(&mut self, port: u16, _size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let v = value as u8;
        if port == 0x70 {
            self.index = v; // bit7 = NMI enable, stored implicitly
        } else if port == 0x71 {
            let idx = (self.index & 0x7F) as usize;
            // Register D (0x0D) VRT bit7 is read-only; Register A (0x0A) UIP bit7 is read-only.
            self.regs[idx] = match idx {
                0x0D => 0x80,
                0x0A => v & 0x7F,
                _ => v,
            };
            if !(0x2E..=0x2F).contains(&idx) {
                self.update_checksum();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::IrqRouter;

    #[test]
    fn cmos_memory_and_checksum() {
        let mut cmos = CmosRtc::new(127 * 1024); // 128 MiB total RAM
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        let read = |c: &mut CmosRtc, ctx: &mut BusCtx, idx: u8| -> u64 {
            c.pio_write(0x70, 1, idx as u64, ctx);
            c.pio_read(0x71, 1, ctx)
        };
        // 127 MiB above 1 MiB = 0x1FC00 KiB, capped to 0xFFFF in 16-bit regs.
        assert_eq!(read(&mut cmos, &mut ctx, 0x15), 0x02); // 640K high byte
        let hi = read(&mut cmos, &mut ctx, 0x2E);
        let lo = read(&mut cmos, &mut ctx, 0x2F);
        let stored = ((hi as u16) << 8) | lo as u16;
        let part1: u16 = cmos.regs[0x10..0x2E].iter().map(|&b| b as u16).sum();
        let part2: u16 = cmos.regs[0x30..0x3E].iter().map(|&b| b as u16).sum();
        assert_eq!(stored, part1.wrapping_add(part2));
    }
}
