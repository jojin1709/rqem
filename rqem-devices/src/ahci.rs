//! Intel ICH9 AHCI (SATA 1.3.1) controller (`8086:2922`).
//!
//! Exposes a single-port AHCI ABAR (BAR5) supporting ATA/LBA48 disks and
//! ATAPI CD-ROMs (`IDENTIFY`, `READ/WRITE DMA`, `FLUSH`, `PACKET`), allowing
//! stock Linux/Windows installers and VirtualBox/VMware disks to see `/dev/sda`
//! without VirtIO drivers.
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use rqem_block::BlockDevice;
use rqem_core::{BusCtx, GuestMemory, MmioDevice};

pub const AHCI_IRQ: u8 = 11;
const SECTOR_SIZE: u64 = 512;
const ATAPI_SECTOR_SIZE: u64 = 2048;

const PORT_CMD_ST: u32 = 1 << 0;
const PORT_CMD_FRE: u32 = 1 << 4;
const PORT_CMD_FR: u32 = 1 << 14;
const PORT_CMD_CR: u32 = 1 << 15;

const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;

const PORT_IS_DHRS: u32 = 1 << 0;
const PORT_IS_PSS: u32 = 1 << 1;

pub struct AhciPci {
    backend: Box<dyn BlockDevice>,
    is_cdrom: bool,
    serial: String,
    irq_line: u8,
    // Generic Host Control
    ghc: u32,
    is_global: u32,
    // Port 0 registers
    clb: u64,
    fb: u64,
    px_is: u32,
    px_ie: u32,
    px_cmd: u32,
    px_tfd: u32,
    px_ci: u32,
    px_serr: u32,
}

impl AhciPci {
    pub fn new(backend: Box<dyn BlockDevice>, is_cdrom: bool, serial: &str) -> Self {
        Self {
            backend,
            is_cdrom,
            serial: serial.to_string(),
            irq_line: AHCI_IRQ,
            ghc: GHC_AE,
            is_global: 0,
            clb: 0,
            fb: 0,
            px_is: 0,
            px_ie: 0,
            px_cmd: 0,
            px_tfd: 0x0000_0050, // DRDY | DSC
            px_ci: 0,
            px_serr: 0,
        }
    }

    fn port_sig(&self) -> u32 {
        if self.is_cdrom {
            0xEB14_0101 // SATAPI
        } else {
            0x0000_0101 // SATA disk
        }
    }

    fn update_irq(&self, ctx: &mut BusCtx<'_>) {
        if (self.ghc & GHC_IE) != 0 && (self.px_is & self.px_ie) != 0 {
            ctx.irq.raise(self.irq_line);
        } else {
            ctx.irq.lower(self.irq_line);
        }
    }

    fn write_d2h_fis(&self, mem: &mut GuestMemory, status: u8, error: u8) {
        if self.fb == 0 || (self.px_cmd & PORT_CMD_FRE) == 0 {
            return;
        }
        let mut fis = [0u8; 20];
        fis[0] = 0x34; // Register FIS - Device to Host
        fis[1] = 0x40; // Interrupt bit
        fis[2] = status;
        fis[3] = error;
        let _ = mem.write_bytes(self.fb + 0x40, &fis);
    }

    fn write_pio_setup_fis(&self, mem: &mut GuestMemory, len: u16) {
        if self.fb == 0 || (self.px_cmd & PORT_CMD_FRE) == 0 {
            return;
        }
        let mut fis = [0u8; 20];
        fis[0] = 0x5F; // PIO Setup FIS
        fis[1] = 0x60; // D=1 (D2H), I=1
        fis[2] = 0x50;
        fis[16..18].copy_from_slice(&len.to_le_bytes());
        let _ = mem.write_bytes(self.fb + 0x20, &fis);
    }

    fn build_identify(&self, packet: bool) -> [u8; 512] {
        let mut id = [0u8; 512];
        fn put_u16(id: &mut [u8; 512], word: usize, val: u16) {
            id[word * 2..word * 2 + 2].copy_from_slice(&val.to_le_bytes());
        }
        fn put_str(id: &mut [u8; 512], word: usize, words: usize, s: &str) {
            let mut bytes = vec![b' '; words * 2];
            for (i, &b) in s.as_bytes().iter().take(words * 2).enumerate() {
                bytes[i] = b;
            }
            for w in 0..words {
                id[(word + w) * 2] = bytes[w * 2 + 1];
                id[(word + w) * 2 + 1] = bytes[w * 2];
            }
        }

        if packet {
            put_u16(&mut id, 0, 0x85C0); // ATAPI CD-ROM, removable
        } else {
            put_u16(&mut id, 0, 0x0040); // Fixed ATA disk
        }
        put_str(&mut id, 10, 10, &self.serial);
        put_str(&mut id, 23, 4, "0.14");
        put_str(&mut id, 27, 20, "RQEM AHCI SATA");
        put_u16(&mut id, 47, 0x8001);
        put_u16(&mut id, 49, 0x0300); // LBA + DMA supported
        put_u16(&mut id, 53, 0x0007);
        let sectors = self.backend.size_bytes() / SECTOR_SIZE;
        let lba28 = sectors.min(0x0FFF_FFFF) as u32;
        put_u16(&mut id, 60, (lba28 & 0xFFFF) as u16);
        put_u16(&mut id, 61, (lba28 >> 16) as u16);
        put_u16(&mut id, 80, 0x01F0); // ATA8-ACS
        put_u16(&mut id, 82, 0x4200);
        put_u16(&mut id, 83, 0x7400); // LBA48 supported (bit 10)
        put_u16(&mut id, 86, 0x3400); // LBA48 enabled
        put_u16(&mut id, 100, (sectors & 0xFFFF) as u16);
        put_u16(&mut id, 101, ((sectors >> 16) & 0xFFFF) as u16);
        put_u16(&mut id, 102, ((sectors >> 32) & 0xFFFF) as u16);
        put_u16(&mut id, 103, ((sectors >> 48) & 0xFFFF) as u16);
        put_u16(&mut id, 106, 0x4000); // 512-byte logical/physical
        id
    }

    fn prdt_transfer(
        &self,
        mem: &mut GuestMemory,
        ctba: u64,
        prdtl: u16,
        data: &[u8],
        write_to_guest: bool,
        out_buf: &mut Vec<u8>,
    ) -> u32 {
        let mut cursor = 0usize;
        let cap = (prdtl as usize).min(128);
        for idx in 0..cap {
            let entry_gpa = ctba + 0x80 + (idx as u64) * 16;
            let mut raw = [0u8; 16];
            if mem.read_bytes(entry_gpa, &mut raw).is_err() {
                break;
            }
            let dba = u64::from_le_bytes(raw[0..8].try_into().unwrap());
            let dbc = (u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) & 0x003F_FFFF)
                .saturating_add(1) as usize;
            if write_to_guest {
                if cursor >= data.len() {
                    break;
                }
                let take = dbc.min(data.len() - cursor);
                if mem.write_bytes(dba, &data[cursor..cursor + take]).is_err() {
                    break;
                }
                cursor += take;
            } else {
                let mut tmp = vec![0u8; dbc];
                if mem.read_bytes(dba, &mut tmp).is_err() {
                    break;
                }
                out_buf.extend_from_slice(&tmp);
                cursor += dbc;
            }
        }
        cursor as u32
    }

    fn execute_slot(&mut self, slot: u32, mem: &mut GuestMemory) {
        if self.clb == 0 {
            return;
        }
        let hdr_gpa = self.clb + (slot as u64) * 32;
        let mut hdr = [0u8; 32];
        if mem.read_bytes(hdr_gpa, &mut hdr).is_err() {
            return;
        }
        let flags = u16::from_le_bytes([hdr[0], hdr[1]]);
        let prdtl = u16::from_le_bytes([hdr[2], hdr[3]]);
        let ctba = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

        let mut cfis = [0u8; 64];
        if mem.read_bytes(ctba, &mut cfis).is_err() {
            return;
        }
        if cfis[0] != 0x27 {
            // Only Register H2D FIS carries ATA commands.
            self.write_d2h_fis(mem, 0x50, 0);
            return;
        }
        let cmd = cfis[2];
        let is_atapi = (flags & (1 << 5)) != 0;

        let mut prdbc = 0u32;
        let mut is_pio = false;
        let mut ok = true;

        if is_atapi || cmd == 0xA0 {
            let mut acmd = [0u8; 16];
            if mem.read_bytes(ctba + 0x40, &mut acmd).is_ok() {
                match acmd[0] {
                    0x00 | 0x1E | 0x35 => {} // TEST UNIT READY / PREVENT ALLOW / SYNC
                    0x12 => {
                        // INQUIRY
                        let mut inq = [0u8; 36];
                        inq[0] = 0x05; // CD/DVD
                        inq[1] = 0x80; // Removable
                        inq[2] = 0x05;
                        inq[3] = 0x02;
                        inq[4] = 31;
                        inq[8..16].copy_from_slice(b"RQEM    ");
                        inq[16..32].copy_from_slice(b"RQEM SATA CDROM ");
                        inq[32..36].copy_from_slice(b"0.14");
                        let alloc = (acmd[4] as usize).min(inq.len()).max(36);
                        let mut tmp = Vec::new();
                        prdbc = self.prdt_transfer(
                            mem,
                            ctba,
                            prdtl,
                            &inq[..alloc.min(inq.len())],
                            true,
                            &mut tmp,
                        );
                        is_pio = true;
                    }
                    0x25 => {
                        // READ CAPACITY(10)
                        let blocks =
                            (self.backend.size_bytes() / ATAPI_SECTOR_SIZE).saturating_sub(1);
                        let last_lba = blocks.min(u32::MAX as u64) as u32;
                        let mut cap = [0u8; 8];
                        cap[0..4].copy_from_slice(&last_lba.to_be_bytes());
                        cap[4..8].copy_from_slice(&(ATAPI_SECTOR_SIZE as u32).to_be_bytes());
                        let mut tmp = Vec::new();
                        prdbc = self.prdt_transfer(mem, ctba, prdtl, &cap, true, &mut tmp);
                        is_pio = true;
                    }
                    0x28 | 0xA8 => {
                        let lba = u32::from_be_bytes([acmd[2], acmd[3], acmd[4], acmd[5]]) as u64;
                        let count = if acmd[0] == 0x28 {
                            u16::from_be_bytes([acmd[7], acmd[8]]) as u64
                        } else {
                            u32::from_be_bytes([acmd[6], acmd[7], acmd[8], acmd[9]]) as u64
                        };
                        let bytes = (count * ATAPI_SECTOR_SIZE).min(16 * 1024 * 1024) as usize;
                        let mut data = vec![0u8; bytes];
                        if self
                            .backend
                            .read_at(lba * ATAPI_SECTOR_SIZE, &mut data)
                            .is_ok()
                        {
                            let mut tmp = Vec::new();
                            prdbc = self.prdt_transfer(mem, ctba, prdtl, &data, true, &mut tmp);
                        } else {
                            ok = false;
                        }
                    }
                    _ => {}
                }
            }
        } else {
            let lba28 = (cfis[4] as u64)
                | ((cfis[5] as u64) << 8)
                | ((cfis[6] as u64) << 16)
                | (((cfis[7] & 0x0F) as u64) << 24);
            let lba48 = (cfis[4] as u64)
                | ((cfis[5] as u64) << 8)
                | ((cfis[6] as u64) << 16)
                | ((cfis[8] as u64) << 24)
                | ((cfis[9] as u64) << 32)
                | ((cfis[10] as u64) << 40);
            let cnt8 = if cfis[12] == 0 {
                256u64
            } else {
                cfis[12] as u64
            };
            let cnt16_raw = u16::from_le_bytes([cfis[12], cfis[13]]) as u64;
            let cnt16 = if cnt16_raw == 0 { 65536 } else { cnt16_raw };

            match cmd {
                0xEC | 0xA1 => {
                    let id = self.build_identify(cmd == 0xA1);
                    let mut tmp = Vec::new();
                    prdbc = self.prdt_transfer(mem, ctba, prdtl, &id, true, &mut tmp);
                    is_pio = true;
                }
                0x20 | 0xC8 | 0x24 | 0x25 => {
                    let (lba, count) = if matches!(cmd, 0x24 | 0x25) {
                        (lba48, cnt16)
                    } else {
                        (lba28, cnt8)
                    };
                    let bytes = (count * SECTOR_SIZE).min(16 * 1024 * 1024) as usize;
                    let mut data = vec![0u8; bytes];
                    if self.backend.read_at(lba * SECTOR_SIZE, &mut data).is_ok() {
                        let mut tmp = Vec::new();
                        prdbc = self.prdt_transfer(mem, ctba, prdtl, &data, true, &mut tmp);
                    } else {
                        ok = false;
                    }
                }
                0x30 | 0xCA | 0x34 | 0x35 => {
                    let (lba, count) = if matches!(cmd, 0x34 | 0x35) {
                        (lba48, cnt16)
                    } else {
                        (lba28, cnt8)
                    };
                    let bytes = (count * SECTOR_SIZE).min(16 * 1024 * 1024) as usize;
                    let mut in_data = Vec::new();
                    prdbc = self.prdt_transfer(mem, ctba, prdtl, &[], false, &mut in_data);
                    in_data.truncate(bytes);
                    if self.backend.write_at(lba * SECTOR_SIZE, &in_data).is_err() {
                        ok = false;
                    }
                }
                0xE7 | 0xEA => {
                    let _ = self.backend.flush();
                }
                0xEF | 0xE5 | 0x00 | 0x91 => {} // SET FEATURES / CHECK POWER / NOP
                _ => {}
            }
        }

        let _ = mem.write_bytes(hdr_gpa + 4, &prdbc.to_le_bytes());
        if is_pio {
            self.write_pio_setup_fis(mem, prdbc as u16);
            self.px_is |= PORT_IS_PSS;
        }
        let status = if ok { 0x50 } else { 0x51 };
        let err = if ok { 0x00 } else { 0x04 };
        self.px_tfd = status as u32 | ((err as u32) << 8);
        self.write_d2h_fis(mem, status, err);
        self.px_is |= PORT_IS_DHRS;
        self.is_global |= 1;
    }
}

impl MmioDevice for AhciPci {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let word: u32 = match off & !3 {
            // Generic Host Control
            0x00 => 0xC020_1F00, // CAP: 64-bit, 1 port (NCS=31, NP=0)
            0x04 => self.ghc,
            0x08 => self.is_global,
            0x0C => 1,           // PI: port 0 implemented
            0x10 => 0x0001_0300, // VS: AHCI 1.3
            0x24 => 0x0000_0001, // CAP2
            // Port 0 (0x100..0x180)
            0x100 => self.clb as u32,
            0x104 => (self.clb >> 32) as u32,
            0x108 => self.fb as u32,
            0x10C => (self.fb >> 32) as u32,
            0x110 => self.px_is,
            0x114 => self.px_ie,
            0x118 => self.px_cmd,
            0x120 => self.px_tfd,
            0x124 => self.port_sig(),
            0x128 => 0x0000_0133, // SSTS: device present + Gen3 comm
            0x12C => 0x0000_0300, // SCTL
            0x130 => self.px_serr,
            0x134 => 0,
            0x138 => self.px_ci,
            _ => 0,
        };
        let shift = ((off & 3) as u32) * 8;
        let mask = match size {
            1 => 0xFF,
            2 => 0xFFFF,
            _ => 0xFFFF_FFFF,
        };
        ((word >> shift) & mask) as u64
    }

    fn mmio_write(&mut self, off: u64, _size: u8, val: u64, ctx: &mut BusCtx<'_>) {
        let v = val as u32;
        match off & !3 {
            0x04 => {
                if v & GHC_HR != 0 {
                    self.ghc = GHC_AE;
                    self.is_global = 0;
                    self.px_is = 0;
                    self.px_ie = 0;
                    self.px_cmd = 0;
                    self.px_ci = 0;
                    self.px_tfd = 0x50;
                } else {
                    self.ghc = (v & GHC_IE) | GHC_AE;
                }
                self.update_irq(ctx);
            }
            0x08 => {
                self.is_global &= !v;
                self.update_irq(ctx);
            }
            0x100 => self.clb = (self.clb & !0xFFFF_FFFF) | (v as u64),
            0x104 => self.clb = (self.clb & 0xFFFF_FFFF) | ((v as u64) << 32),
            0x108 => self.fb = (self.fb & !0xFFFF_FFFF) | (v as u64),
            0x10C => self.fb = (self.fb & 0xFFFF_FFFF) | ((v as u64) << 32),
            0x110 => {
                self.px_is &= !v;
                if self.px_is == 0 {
                    self.is_global &= !1;
                }
                self.update_irq(ctx);
            }
            0x114 => {
                self.px_ie = v;
                self.update_irq(ctx);
            }
            0x118 => {
                let mut cmd = v & !(PORT_CMD_CR | PORT_CMD_FR);
                if cmd & PORT_CMD_ST != 0 {
                    cmd |= PORT_CMD_CR;
                }
                if cmd & PORT_CMD_FRE != 0 {
                    cmd |= PORT_CMD_FR;
                }
                self.px_cmd = cmd;
            }
            0x130 => self.px_serr &= !v,
            0x138 => {
                let issued = v;
                for slot in 0..32u32 {
                    if issued & (1 << slot) != 0 {
                        self.execute_slot(slot, ctx.mem);
                    }
                }
                self.px_ci = 0;
                self.update_irq(ctx);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_block::RawImage;
    use rqem_core::IrqRouter;

    #[test]
    fn ahci_identify_and_read_dma_ext() {
        let path = std::env::temp_dir().join("rqem_ahci_test.raw");
        let mut disk = vec![0u8; 4096];
        disk[0..8].copy_from_slice(b"AHCI_OK!");
        std::fs::write(&path, disk).unwrap();
        let backend = Box::new(RawImage::open(&path).unwrap());
        let mut ahci = AhciPci::new(backend, false, "AHCI-TEST");

        let mut mem = GuestMemory::new(256 * 1024);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };

        // Enable AHCI + interrupts, set CLB=0x10000, FB=0x12000, enable FRE+ST.
        ahci.mmio_write(0x04, 4, (GHC_AE | GHC_IE) as u64, &mut ctx);
        ahci.mmio_write(0x100, 4, 0x10000, &mut ctx);
        ahci.mmio_write(0x108, 4, 0x12000, &mut ctx);
        ahci.mmio_write(0x114, 4, PORT_IS_DHRS as u64, &mut ctx);
        ahci.mmio_write(0x118, 4, (PORT_CMD_ST | PORT_CMD_FRE) as u64, &mut ctx);

        // Build Command Header 0: CFL=5, PRDTL=1, CTBA=0x14000.
        let mut hdr = [0u8; 32];
        hdr[0..2].copy_from_slice(&5u16.to_le_bytes());
        hdr[2..4].copy_from_slice(&1u16.to_le_bytes());
        hdr[8..16].copy_from_slice(&0x14000u64.to_le_bytes());
        ctx.mem.write_bytes(0x10000, &hdr).unwrap();

        // Command FIS: READ DMA EXT (0x25) at LBA 0, count 1.
        let mut cfis = [0u8; 64];
        cfis[0] = 0x27;
        cfis[2] = 0x25;
        cfis[12] = 1;
        ctx.mem.write_bytes(0x14000, &cfis).unwrap();

        // PRDT[0]: DBA=0x20000, DBC=511 (512 bytes).
        let mut prdt = [0u8; 16];
        prdt[0..8].copy_from_slice(&0x20000u64.to_le_bytes());
        prdt[12..16].copy_from_slice(&511u32.to_le_bytes());
        ctx.mem.write_bytes(0x14080, &prdt).unwrap();

        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        let mut out = [0u8; 8];
        ctx.mem.read_bytes(0x20000, &mut out).unwrap();
        assert_eq!(&out, b"AHCI_OK!");
        assert_ne!(ahci.mmio_read(0x110, 4, &mut ctx) & PORT_IS_DHRS as u64, 0);

        let _ = std::fs::remove_file(path);
    }
}
