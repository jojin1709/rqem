//! Intel ICH9 AHCI (SATA 1.3.1) controller (`8086:2922`).
//!
//! Exposes an AHCI ABAR (BAR5) with Port 0 = ATA hard disk and optional
//! Port 1 = ATAPI CD-ROM (`IDENTIFY`, `READ/WRITE DMA`, `FLUSH`, `PACKET`),
//! allowing stock Linux/Windows installers and VirtualBox/VMware disks to
//! boot without VirtIO drivers.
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

pub struct AhciPortConfig {
    pub backend: Box<dyn BlockDevice>,
    pub is_cdrom: bool,
    pub serial: String,
}

struct AhciPort {
    index: usize,
    backend: Box<dyn BlockDevice>,
    is_cdrom: bool,
    serial: String,
    clb: u64,
    fb: u64,
    px_is: u32,
    px_ie: u32,
    px_cmd: u32,
    px_tfd: u32,
    px_sctl: u32,
    px_ci: u32,
    px_serr: u32,
}

impl AhciPort {
    fn new(index: usize, cfg: AhciPortConfig) -> Self {
        Self {
            index,
            backend: cfg.backend,
            is_cdrom: cfg.is_cdrom,
            serial: cfg.serial,
            clb: 0,
            fb: 0,
            px_is: 0,
            px_ie: 0,
            px_cmd: 0,
            px_tfd: 0x0000_0050, // BSY=0, DRQ=0, DRDY=1, DSC=1
            px_sctl: 0x0000_0300,
            px_ci: 0,
            px_serr: 0,
        }
    }

    fn reset(&mut self) {
        self.px_is = 0;
        self.px_ie = 0;
        self.px_cmd = 0;
        self.px_ci = 0;
        self.px_serr = 0;
        self.px_sctl = 0x0000_0300;
        self.px_tfd = 0x0000_0050;
    }

    fn ssts(&self) -> u32 {
        if (self.px_sctl & 0x0F) == 1 {
            0x0000_0000 // COMRESET asserted
        } else {
            0x0000_0133 // DET=3, SPD=3, IPM=1
        }
    }

    fn port_sig(&self) -> u32 {
        if self.is_cdrom {
            0xEB14_0101 // SATAPI
        } else {
            0x0000_0101 // SATA disk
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
        put_str(
            &mut id,
            27,
            20,
            if packet {
                "RQEM AHCI CDROM"
            } else {
                "RQEM AHCI HARDDISK"
            },
        );
        put_u16(&mut id, 47, 0x8001);
        put_u16(&mut id, 49, 0x0300); // LBA + DMA supported
        put_u16(&mut id, 53, 0x0007);
        let sectors = self.backend.size_bytes() / SECTOR_SIZE;
        let lba28 = sectors.min(0x0FFF_FFFF) as u32;
        put_u16(&mut id, 60, (lba28 & 0xFFFF) as u16);
        put_u16(&mut id, 61, (lba28 >> 16) as u16);
        put_u16(&mut id, 76, 0x000E); // SATA Gen1/Gen2/Gen3
        put_u16(&mut id, 80, 0x01F0); // ATA8-ACS
        put_u16(&mut id, 82, 0x4200);
        put_u16(&mut id, 83, 0x7400); // LBA48 supported (bit 10)
        put_u16(&mut id, 84, 0x4000);
        put_u16(&mut id, 86, 0x3400); // LBA48 enabled
        put_u16(&mut id, 87, 0x4000);
        put_u16(&mut id, 100, (sectors & 0xFFFF) as u16);
        put_u16(&mut id, 101, ((sectors >> 16) & 0xFFFF) as u16);
        put_u16(&mut id, 102, ((sectors >> 32) & 0xFFFF) as u16);
        put_u16(&mut id, 103, ((sectors >> 48) & 0xFFFF) as u16);
        put_u16(&mut id, 106, 0x4000); // 512-byte logical/physical
        put_u16(&mut id, 117, 256); // words per logical sector (256 * 2 = 512)
        put_u16(&mut id, 118, 0);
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
        for idx in 0..prdtl.min(1024) as u64 {
            let entry_gpa = ctba + 0x80 + idx * 16;
            let mut ent = [0u8; 16];
            if mem.read_bytes(entry_gpa, &mut ent).is_err() {
                break;
            }
            let dba = u64::from_le_bytes(ent[0..8].try_into().unwrap());
            let dbc = (u32::from_le_bytes(ent[12..16].try_into().unwrap()) & 0x003F_FFFF) + 1;
            let len = dbc as usize;
            if write_to_guest {
                if cursor >= data.len() {
                    break;
                }
                let take = len.min(data.len() - cursor);
                if mem.write_bytes(dba, &data[cursor..cursor + take]).is_err() {
                    break;
                }
                cursor += take;
            } else {
                let mut tmp = vec![0u8; len.min(1024 * 1024)];
                if mem.read_bytes(dba, &mut tmp).is_err() {
                    break;
                }
                out_buf.extend_from_slice(&tmp);
                cursor += tmp.len();
            }
        }
        cursor as u32
    }

    fn execute_slot(&mut self, slot: u32, mem: &mut GuestMemory, debug: bool) -> bool {
        if self.clb == 0 {
            return false;
        }
        let hdr_gpa = self.clb + (slot as u64) * 32;
        let mut hdr = [0u8; 32];
        if mem.read_bytes(hdr_gpa, &mut hdr).is_err() {
            return false;
        }
        let opts = u16::from_le_bytes([hdr[0], hdr[1]]);
        let prdtl = u16::from_le_bytes([hdr[2], hdr[3]]);
        let ctba = u64::from_le_bytes(hdr[8..16].try_into().unwrap());

        let mut cfis = [0u8; 64];
        if mem.read_bytes(ctba, &mut cfis).is_err() {
            return false;
        }
        if cfis[0] != 0x27 {
            return false;
        }
        let cmd = cfis[2];
        let atapi_flag = (opts & (1 << 5)) != 0;

        if debug {
            eprintln!(
                "[rqem-ahci] port={} slot={} cmd={:#04x} atapi={} prdtl={}",
                self.index, slot, cmd, atapi_flag, prdtl
            );
        }

        let mut prdbc: u32 = 0;
        let mut is_pio = false;
        let mut ok = true;

        if atapi_flag || cmd == 0xA0 {
            if !self.is_cdrom {
                // ATA disk rejects PACKET command with ABRT
                ok = false;
            } else {
                let mut acmd = [0u8; 16];
                let _ = mem.read_bytes(ctba + 0x40, &mut acmd);
                match acmd[0] {
                    0x00 | 0x1B => {} // TEST UNIT READY / START STOP UNIT
                    0x12 => {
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
                0xEC => {
                    if self.is_cdrom {
                        // ATAPI device rejects IDENTIFY DEVICE (0xEC) with ABRT
                        ok = false;
                    } else {
                        let id = self.build_identify(false);
                        let mut tmp = Vec::new();
                        prdbc = self.prdt_transfer(mem, ctba, prdtl, &id, true, &mut tmp);
                        is_pio = true;
                    }
                }
                0xA1 => {
                    if !self.is_cdrom {
                        // ATA hard disk MUST reject IDENTIFY PACKET DEVICE (0xA1) with ABRT
                        ok = false;
                    } else {
                        let id = self.build_identify(true);
                        let mut tmp = Vec::new();
                        prdbc = self.prdt_transfer(mem, ctba, prdtl, &id, true, &mut tmp);
                        is_pio = true;
                    }
                }
                0x20 | 0xC8 | 0x24 | 0x25 => {
                    let (lba, count) = if matches!(cmd, 0x24 | 0x25) {
                        (lba48, cnt16)
                    } else {
                        (lba28, cnt8)
                    };
                    if matches!(cmd, 0x20 | 0x24) {
                        is_pio = true;
                    }
                    let bytes = (count * SECTOR_SIZE).min(32 * 1024 * 1024) as usize;
                    let mut data = vec![0u8; bytes];
                    if self.backend.read_at(lba * SECTOR_SIZE, &mut data).is_ok() {
                        let mut tmp = Vec::new();
                        prdbc = self.prdt_transfer(mem, ctba, prdtl, &data, true, &mut tmp);
                    } else {
                        ok = false;
                    }
                    if debug {
                        eprintln!(
                            "[rqem-ahci] port={} READ cmd={:#04x} lba={} count={} prdtl={} prdbc={} ok={}",
                            self.index, cmd, lba, count, prdtl, prdbc, ok
                        );
                    }
                }
                0x30 | 0xCA | 0x34 | 0x35 => {
                    let (lba, count) = if matches!(cmd, 0x34 | 0x35) {
                        (lba48, cnt16)
                    } else {
                        (lba28, cnt8)
                    };
                    if matches!(cmd, 0x30 | 0x34) {
                        is_pio = true;
                    }
                    let bytes = (count * SECTOR_SIZE).min(32 * 1024 * 1024) as usize;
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
                _ => {
                    ok = false;
                }
            }
        }

        let _ = mem.write_bytes(hdr_gpa + 4, &prdbc.to_le_bytes());
        if ok && is_pio {
            self.write_pio_setup_fis(mem, prdbc as u16);
            self.px_is |= PORT_IS_PSS;
        }
        let status = if ok { 0x50 } else { 0x51 };
        let err = if ok { 0x00 } else { 0x04 };
        self.px_tfd = status as u32 | ((err as u32) << 8);
        self.write_d2h_fis(mem, status, err);
        self.px_is |= PORT_IS_DHRS;
        true
    }
}

pub struct AhciPci {
    ports: Vec<AhciPort>,
    irq_line: u8,
    ghc: u32,
    is_global: u32,
    debug: bool,
}

impl AhciPci {
    pub fn new(backend: Box<dyn BlockDevice>, is_cdrom: bool, serial: &str) -> Self {
        Self::new_ports(
            vec![AhciPortConfig {
                backend,
                is_cdrom,
                serial: serial.to_string(),
            }],
            false,
        )
    }

    pub fn new_ports(configs: Vec<AhciPortConfig>, debug: bool) -> Self {
        let ports = configs
            .into_iter()
            .enumerate()
            .map(|(i, c)| AhciPort::new(i, c))
            .collect();
        Self {
            ports,
            irq_line: AHCI_IRQ,
            ghc: GHC_AE,
            is_global: 0,
            debug,
        }
    }

    fn update_irq(&self, ctx: &mut BusCtx<'_>) {
        let pending =
            (self.ghc & GHC_IE) != 0 && self.ports.iter().any(|p| (p.px_is & p.px_ie) != 0);
        if pending {
            ctx.irq.raise(self.irq_line);
        } else {
            ctx.irq.lower(self.irq_line);
        }
    }
}

impl MmioDevice for AhciPci {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let aligned = off & !3;
        let np = self.ports.len().saturating_sub(1) as u32 & 0x1F;
        let pi = if self.ports.is_empty() {
            0
        } else {
            (1u32 << self.ports.len().min(32)) - 1
        };

        let word: u32 = if aligned < 0x100 {
            match aligned {
                0x00 => 0x8020_1F00 | np, // CAP: 64-bit, SAM, NCS=31, NP=ports-1 (no NCQ)
                0x04 => self.ghc,
                0x08 => {
                    let dyn_is = self.ports.iter().enumerate().fold(0u32, |acc, (i, p)| {
                        if (p.px_is & p.px_ie) != 0 {
                            acc | (1u32 << i)
                        } else {
                            acc
                        }
                    });
                    self.is_global | dyn_is
                }
                0x0C => pi,          // PI: exact implemented ports
                0x10 => 0x0001_0300, // VS: AHCI 1.3
                0x24 => 0x0000_0001, // CAP2
                _ => 0,
            }
        } else {
            let port_idx = ((aligned - 0x100) / 0x80) as usize;
            let port_off = (aligned - 0x100) % 0x80;
            if let Some(p) = self.ports.get(port_idx) {
                match port_off {
                    0x00 => p.clb as u32,
                    0x04 => (p.clb >> 32) as u32,
                    0x08 => p.fb as u32,
                    0x0C => (p.fb >> 32) as u32,
                    0x10 => p.px_is,
                    0x14 => p.px_ie,
                    0x18 => p.px_cmd,
                    0x20 => p.px_tfd,
                    0x24 => p.port_sig(),
                    0x28 => p.ssts(),
                    0x2C => p.px_sctl,
                    0x30 => p.px_serr,
                    0x34 => 0,
                    0x38 => p.px_ci,
                    _ => 0,
                }
            } else {
                0
            }
        };
        let shift = ((off & 3) as u32) * 8;
        let mask = match size {
            1 => 0xFF,
            2 => 0xFFFF,
            _ => 0xFFFF_FFFF,
        };
        let res = ((word >> shift) & mask) as u64;
        if self.debug {
            eprintln!("[rqem-ahci] read off={off:#x} size={size} -> {res:#x}");
        }
        res
    }

    fn mmio_write(&mut self, off: u64, size: u8, val: u64, ctx: &mut BusCtx<'_>) {
        let v = val as u32;
        let aligned = off & !3;
        if self.debug {
            eprintln!("[rqem-ahci] write off={off:#x} size={size} val={val:#x}");
        }
        if aligned < 0x100 {
            match aligned {
                0x04 => {
                    if v & GHC_HR != 0 {
                        self.ghc = GHC_AE;
                        self.is_global = 0;
                        for p in &mut self.ports {
                            p.reset();
                        }
                    } else {
                        self.ghc = (v & GHC_IE) | GHC_AE;
                    }
                    self.update_irq(ctx);
                }
                0x08 => {
                    self.is_global &= !v;
                    self.update_irq(ctx);
                }
                _ => {}
            }
            return;
        }

        let port_idx = ((aligned - 0x100) / 0x80) as usize;
        let port_off = (aligned - 0x100) % 0x80;
        let debug = self.debug;
        if let Some(p) = self.ports.get_mut(port_idx) {
            match port_off {
                0x00 => p.clb = (p.clb & !0xFFFF_FFFF) | (v as u64),
                0x04 => p.clb = (p.clb & 0xFFFF_FFFF) | ((v as u64) << 32),
                0x08 => p.fb = (p.fb & !0xFFFF_FFFF) | (v as u64),
                0x0C => p.fb = (p.fb & 0xFFFF_FFFF) | ((v as u64) << 32),
                0x10 => {
                    p.px_is &= !v;
                    if p.px_is == 0 {
                        self.is_global &= !(1u32 << port_idx);
                    }
                    self.update_irq(ctx);
                }
                0x14 => {
                    p.px_ie = v;
                    self.update_irq(ctx);
                }
                0x18 => {
                    let mut cmd = v & !(PORT_CMD_CR | PORT_CMD_FR);
                    if cmd & PORT_CMD_ST != 0 {
                        cmd |= PORT_CMD_CR;
                    }
                    if cmd & PORT_CMD_FRE != 0 {
                        cmd |= PORT_CMD_FR;
                    }
                    p.px_cmd = cmd;
                }
                0x2C => {
                    let prev_det = p.px_sctl & 0x0F;
                    p.px_sctl = v;
                    if prev_det == 1 && (v & 0x0F) == 0 {
                        // COMRESET deasserted -> device ready
                        p.px_tfd = 0x0000_0050;
                        p.px_serr = 0;
                    }
                }
                0x30 => p.px_serr &= !v,
                0x38 => {
                    let mut any_done = false;
                    for slot in 0..32u32 {
                        if (v & (1 << slot)) != 0 && p.execute_slot(slot, ctx.mem, debug) {
                            any_done = true;
                        }
                    }
                    p.px_ci = 0;
                    if any_done {
                        self.is_global |= 1u32 << port_idx;
                    }
                    self.update_irq(ctx);
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_block::BlockResult;
    use rqem_core::IrqRouter;

    struct MemDisk(Vec<u8>);
    impl BlockDevice for MemDisk {
        fn size_bytes(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> BlockResult<()> {
            let s = offset as usize;
            buf.copy_from_slice(&self.0[s..s + buf.len()]);
            Ok(())
        }
        fn write_at(&mut self, offset: u64, buf: &[u8]) -> BlockResult<()> {
            let s = offset as usize;
            self.0[s..s + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&mut self) -> BlockResult<()> {
            Ok(())
        }
    }

    #[test]
    fn ahci_identify_and_read_dma_ext() {
        let mut disk = vec![0u8; 4096];
        disk[512..524].copy_from_slice(b"AHCI_SECTOR1");
        let mut ahci = AhciPci::new(Box::new(MemDisk(disk)), false, "TEST-AHCI");
        let mut ram = GuestMemory::new(0x20_000);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            mem: &mut ram,
            irq: &mut irq,
        };

        assert_eq!(ahci.mmio_read(0x00, 4, &mut ctx) & 0x1F, 0); // CAP.NP = 0 (1 port)
        assert_eq!(ahci.mmio_read(0x0C, 4, &mut ctx), 1); // PI = 0x1
        assert_eq!(ahci.mmio_read(0x124, 4, &mut ctx), 0x0000_0101); // ATA signature

        ahci.mmio_write(0x100, 4, 0x1000, &mut ctx);
        ahci.mmio_write(0x108, 4, 0x2000, &mut ctx);
        ahci.mmio_write(0x118, 4, (PORT_CMD_ST | PORT_CMD_FRE) as u64, &mut ctx);

        // Slot 0: IDENTIFY PACKET DEVICE (0xA1) on ATA disk MUST fail (status=0x51, err=0x04)
        ctx.mem.write_uint(0x1000, 4, 1 << 16).unwrap();
        ctx.mem.write_uint(0x1008, 8, 0x3000).unwrap();
        ctx.mem.write_uint(0x3000, 4, 0x00A1_8027).unwrap();
        ctx.mem.write_uint(0x3080, 8, 0x4000).unwrap();
        ctx.mem.write_uint(0x308C, 4, 511).unwrap();
        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        assert_eq!(ahci.mmio_read(0x120, 4, &mut ctx) & 0xFF, 0x51);

        // Slot 0: IDENTIFY DEVICE (0xEC) succeeds
        ctx.mem.write_uint(0x3000, 4, 0x00EC_8027).unwrap();
        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        assert_eq!(ahci.mmio_read(0x120, 4, &mut ctx) & 0xFF, 0x50);
        let mut id = [0u8; 512];
        ctx.mem.read_bytes(0x4000, &mut id).unwrap();
        assert_eq!(u16::from_le_bytes([id[0], id[1]]), 0x0040);

        // Slot 0: READ DMA EXT (0x25) LBA 1
        ctx.mem.write_uint(0x3000, 4, 0x0025_8027).unwrap();
        ctx.mem.write_uint(0x3004, 4, 1).unwrap();
        ctx.mem.write_uint(0x300C, 4, 1).unwrap();
        ctx.mem.write_uint(0x3080, 8, 0x5000).unwrap();
        ctx.mem.write_uint(0x308C, 4, 511).unwrap();
        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        let mut sec = [0u8; 12];
        ctx.mem.read_bytes(0x5000, &mut sec).unwrap();
        assert_eq!(&sec, b"AHCI_SECTOR1");
    }

    #[test]
    fn ahci_reads_first_64mib_multi_prd_matching_raw_backing() {
        const TOTAL_BYTES: usize = 64 * 1024 * 1024;
        const CHUNK_BYTES: usize = 1024 * 1024; // 1 MiB per command across 256 x 4 KiB PRDs
        let mut raw = vec![0u8; TOTAL_BYTES];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = ((i >> 12) ^ (i & 0xFF)) as u8;
        }
        let expected = raw.clone();

        let mut ahci = AhciPci::new(Box::new(MemDisk(raw)), false, "TEST-64M");
        let mut ram = GuestMemory::new(2 * 1024 * 1024);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            mem: &mut ram,
            irq: &mut irq,
        };

        ahci.mmio_write(0x100, 4, 0x1000, &mut ctx);
        ahci.mmio_write(0x108, 4, 0x2000, &mut ctx);
        ahci.mmio_write(0x118, 4, (PORT_CMD_ST | PORT_CMD_FRE) as u64, &mut ctx);

        // 256 PRDs x 4 KiB = 1 MiB scatter-gather into 0x10_0000..0x20_0000
        let prdtl = 256u64;
        for p in 0..prdtl {
            ctx.mem
                .write_uint(0x3080 + p * 16, 8, 0x10_0000 + p * 4096)
                .unwrap();
            ctx.mem.write_uint(0x3088 + p * 16, 8, 4095 << 32).unwrap();
        }

        let mut got = vec![0u8; TOTAL_BYTES];
        for mb in 0..(TOTAL_BYTES / CHUNK_BYTES) {
            let lba = (mb * CHUNK_BYTES / 512) as u64;
            let sectors = (CHUNK_BYTES / 512) as u64;
            ctx.mem.write_uint(0x1000, 4, (prdtl << 16) | 5).unwrap();
            ctx.mem.write_uint(0x1008, 8, 0x3000).unwrap();
            ctx.mem.write_uint(0x3000, 4, 0x0025_8027).unwrap();
            ctx.mem.write_uint(0x3004, 4, lba & 0x00FF_FFFF).unwrap();
            ctx.mem
                .write_uint(0x3008, 4, (lba >> 24) & 0x00FF_FFFF)
                .unwrap();
            ctx.mem.write_uint(0x300C, 4, sectors).unwrap();
            ahci.mmio_write(0x138, 4, 1, &mut ctx);
            assert_eq!(ahci.mmio_read(0x120, 4, &mut ctx) & 0xFF, 0x50);

            let off = mb * CHUNK_BYTES;
            ctx.mem
                .read_bytes(0x10_0000, &mut got[off..off + CHUNK_BYTES])
                .unwrap();
        }
        assert_eq!(got, expected);
    }

    #[test]
    fn ahci_seabios_lba48_edge_cases_and_prdbc() {
        // 37 MiB backing disk so we can test 65536 sectors (32 MiB) + unaligned + last-sector boundary.
        const TOTAL_BYTES: usize = 37 * 1024 * 1024;
        let mut raw = vec![0u8; TOTAL_BYTES];
        for (i, b) in raw.iter_mut().enumerate() {
            *b = ((i >> 9) ^ (i.wrapping_mul(31))) as u8;
        }
        let expected = raw.clone();

        let mut ahci = AhciPci::new(Box::new(MemDisk(raw)), false, "TEST-LBA48");
        // 33 MiB guest RAM for 32 MiB scatter-gather + tables
        let mut ram = GuestMemory::new(34 * 1024 * 1024);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            mem: &mut ram,
            irq: &mut irq,
        };

        ahci.mmio_write(0x100, 4, 0x1000, &mut ctx);
        ahci.mmio_write(0x108, 4, 0x2000, &mut ctx);
        ahci.mmio_write(0x118, 4, (PORT_CMD_ST | PORT_CMD_FRE) as u64, &mut ctx);

        // 1) count = 0 (= 65536 sectors = 32 MiB) using 8 x 4 MiB PRDs (DBC = 0x3FFFFF)
        let prdtl = 8u64;
        for p in 0..prdtl {
            ctx.mem
                .write_uint(0x3080 + p * 16, 8, 0x10_0000 + p * 0x40_0000)
                .unwrap();
            ctx.mem
                .write_uint(0x3088 + p * 16, 8, 0x003F_FFFFu64 << 32)
                .unwrap();
        }
        ctx.mem.write_uint(0x1000, 4, (prdtl << 16) | 5).unwrap();
        ctx.mem.write_uint(0x1004, 4, 0).unwrap();
        ctx.mem.write_uint(0x1008, 8, 0x3000).unwrap();
        ctx.mem.write_uint(0x3000, 4, 0x0025_8027).unwrap();
        ctx.mem.write_uint(0x3004, 4, 0).unwrap(); // LBA 0
        ctx.mem.write_uint(0x3008, 4, 0).unwrap();
        ctx.mem.write_uint(0x300C, 4, 0).unwrap(); // count = 0 -> 65536 sectors
        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        assert_eq!(ahci.mmio_read(0x120, 4, &mut ctx) & 0xFF, 0x50);
        let prdbc_32m = ctx.mem.read_uint(0x1004, 4).unwrap();
        assert_eq!(prdbc_32m, 32 * 1024 * 1024);
        let mut buf_32m = vec![0u8; 32 * 1024 * 1024];
        ctx.mem.read_bytes(0x10_0000, &mut buf_32m).unwrap();
        assert_eq!(buf_32m, expected[..32 * 1024 * 1024]);

        // 2) Single 4 MiB PRD (DBC = 0x3FFFFF) at unaligned LBA crossing into last MiB
        let start_lba = 65535u64;
        let sectors = 8192u64; // 4 MiB
        ctx.mem.write_uint(0x1000, 4, (1 << 16) | 5).unwrap();
        ctx.mem.write_uint(0x1004, 4, 0).unwrap();
        ctx.mem.write_uint(0x3000, 4, 0x0025_8027).unwrap();
        ctx.mem.write_uint(0x3004, 4, start_lba).unwrap();
        ctx.mem.write_uint(0x300C, 4, sectors).unwrap();
        ctx.mem.write_uint(0x3080, 8, 0x10_0000).unwrap();
        ctx.mem.write_uint(0x3088, 8, 0x003F_FFFFu64 << 32).unwrap();
        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        assert_eq!(ctx.mem.read_uint(0x1004, 4).unwrap(), 4 * 1024 * 1024);
        let mut buf_4m = vec![0u8; 4 * 1024 * 1024];
        ctx.mem.read_bytes(0x10_0000, &mut buf_4m).unwrap();
        let off = (start_lba * 512) as usize;
        assert_eq!(buf_4m, expected[off..off + 4 * 1024 * 1024]);

        // 3) PRD smaller than sector count: 2 sectors (1024 B) requested, 512 B PRD -> PRDBC == 512
        ctx.mem.write_uint(0x1000, 4, (1 << 16) | 5).unwrap();
        ctx.mem.write_uint(0x1004, 4, 0).unwrap();
        ctx.mem.write_uint(0x3004, 4, 1).unwrap();
        ctx.mem.write_uint(0x300C, 4, 2).unwrap();
        ctx.mem.write_uint(0x3088, 8, 511u64 << 32).unwrap();
        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        assert_eq!(ctx.mem.read_uint(0x1004, 4).unwrap(), 512);

        // 4) PRD larger than sector count: 1 sector (512 B) requested, 4096 B PRD -> PRDBC == 512
        ctx.mem.write_uint(0x1004, 4, 0).unwrap();
        ctx.mem.write_uint(0x300C, 4, 1).unwrap();
        ctx.mem.write_uint(0x3088, 8, 4095u64 << 32).unwrap();
        ahci.mmio_write(0x138, 4, 1, &mut ctx);
        assert_eq!(ctx.mem.read_uint(0x1004, 4).unwrap(), 512);
    }
}
