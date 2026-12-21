//! Minimal QEMU `fw_cfg` interface (`0x510` selector, `0x511` data, `0x514` DMA).
//!
//! Exposes `FW_CFG_SIGNATURE` (`"QEMU"`), `FW_CFG_ID` (traditional + DMA),
//! `FW_CFG_RAM_SIZE`, `FW_CFG_NB_CPUS`, and `etc/e820` via `FW_CFG_FILE_DIR`
//! so EDK II (`edk2-x86_64-code.fd`) detects exact guest RAM and CPU count.

use rqem_core::{BusCtx, PioDevice};
use std::collections::HashMap;

const FW_CFG_SIGNATURE: u16 = 0x0000;
const FW_CFG_ID: u16 = 0x0001;
const FW_CFG_UUID: u16 = 0x0002;
const FW_CFG_RAM_SIZE: u16 = 0x0003;
const FW_CFG_NOGRAPHIC: u16 = 0x0004;
const FW_CFG_NB_CPUS: u16 = 0x0005;
const FW_CFG_IRQ0_OVERRIDE: u16 = 0x000E;
const FW_CFG_BOOT_MENU: u16 = 0x000F;
const FW_CFG_MAX_CPUS: u16 = 0x0010;
const FW_CFG_FILE_DIR: u16 = 0x0019;
const FW_CFG_ETC_E820: u16 = 0x0020;
const FW_CFG_ETC_ACPI_RSDP: u16 = 0x0021;
const FW_CFG_ETC_ACPI_TABLES: u16 = 0x0022;
const FW_CFG_ETC_TABLE_LOADER: u16 = 0x0023;

const DMA_CTL_ERROR: u32 = 0x01;
const DMA_CTL_READ: u32 = 0x02;
const DMA_CTL_SKIP: u32 = 0x04;
const DMA_CTL_SELECT: u32 = 0x08;

/// QEMU `fw_cfg` PIO + DMA device covering `0x510..0x51C`.
pub struct FwCfg {
    selector: u16,
    offset: usize,
    dma_addr: u64,
    items: HashMap<u16, Vec<u8>>,
}

impl FwCfg {
    pub fn new(ram_bytes: u64) -> Self {
        Self::new_with_cpus(ram_bytes, 1)
    }

    pub fn new_with_cpus(ram_bytes: u64, cpu_count: u8) -> Self {
        let cpus = cpu_count.clamp(1, 16);
        let mut items = HashMap::new();
        items.insert(FW_CFG_SIGNATURE, b"QEMU".to_vec());
        items.insert(FW_CFG_ID, 3u32.to_le_bytes().to_vec()); // traditional + DMA
        items.insert(FW_CFG_UUID, vec![0u8; 16]);
        items.insert(FW_CFG_RAM_SIZE, ram_bytes.to_le_bytes().to_vec());
        items.insert(FW_CFG_NOGRAPHIC, 0u16.to_le_bytes().to_vec());
        items.insert(FW_CFG_NB_CPUS, (cpus as u16).to_le_bytes().to_vec());
        items.insert(FW_CFG_IRQ0_OVERRIDE, 0u32.to_le_bytes().to_vec());
        items.insert(FW_CFG_BOOT_MENU, 0u16.to_le_bytes().to_vec());
        items.insert(FW_CFG_MAX_CPUS, (cpus as u16).to_le_bytes().to_vec());

        // Build `etc/e820` (20-byte entries: u64 addr, u64 size, u32 type).
        // EDK II PlatformGetLowMemoryCB reads the BaseAddr == 0 RAM entry to
        // determine below-4GiB RAM size, so expose [0, ram_bytes) as one RAM entry.
        let below_4g = ram_bytes.min(0x1_0000_0000);
        let mut e820_bytes = Vec::with_capacity(20);
        e820_bytes.extend_from_slice(&0u64.to_le_bytes());
        e820_bytes.extend_from_slice(&below_4g.to_le_bytes());
        e820_bytes.extend_from_slice(&1u32.to_le_bytes());

        let acpi = rqem_core::acpi::build_fw_cfg_acpi_with_cpus(cpus);
        let files: &[(u16, &str, Vec<u8>)] = &[
            (FW_CFG_ETC_E820, "etc/e820", e820_bytes),
            (FW_CFG_ETC_ACPI_RSDP, "etc/acpi/rsdp", acpi.rsdp),
            (FW_CFG_ETC_ACPI_TABLES, "etc/acpi/tables", acpi.tables),
            (
                FW_CFG_ETC_TABLE_LOADER,
                "etc/table-loader",
                acpi.table_loader,
            ),
        ];

        // Build FW_CFG_FILE_DIR: u32 count (BE) + 64-byte file entries.
        let mut dir = Vec::with_capacity(4 + files.len() * 64);
        dir.extend_from_slice(&(files.len() as u32).to_be_bytes());
        for (sel, fname, data) in files {
            dir.extend_from_slice(&(data.len() as u32).to_be_bytes());
            dir.extend_from_slice(&sel.to_be_bytes());
            dir.extend_from_slice(&0u16.to_be_bytes());
            let mut name = [0u8; 56];
            let src = fname.as_bytes();
            name[..src.len()].copy_from_slice(src);
            dir.extend_from_slice(&name);
            items.insert(*sel, data.clone());
        }
        items.insert(FW_CFG_FILE_DIR, dir);

        Self {
            selector: 0,
            offset: 0,
            dma_addr: 0,
            items,
        }
    }

    fn run_dma(&mut self, ctx: &mut BusCtx<'_>) {
        let addr = self.dma_addr;
        self.dma_addr = 0;
        let mut desc = [0u8; 16];
        if ctx.mem.read_bytes(addr, &mut desc).is_err() {
            return;
        }
        let control = u32::from_be_bytes(desc[0..4].try_into().unwrap());
        let len = u32::from_be_bytes(desc[4..8].try_into().unwrap()) as usize;
        let dst = u64::from_be_bytes(desc[8..16].try_into().unwrap());

        if control & DMA_CTL_SELECT != 0 {
            self.selector = (control >> 16) as u16;
            self.offset = 0;
        }
        if control & DMA_CTL_READ != 0 {
            if let Some(data) = self.items.get(&self.selector) {
                let avail = data.len().saturating_sub(self.offset);
                let n = len.min(avail);
                if n > 0
                    && ctx
                        .mem
                        .write_bytes(dst, &data[self.offset..self.offset + n])
                        .is_err()
                {
                    let _ = ctx.mem.write_bytes(addr, &DMA_CTL_ERROR.to_be_bytes());
                    return;
                }
                if len > n {
                    // Zero-fill remainder if guest requested more than item length.
                    let zeros = vec![0u8; (len - n).min(4096)];
                    let mut pos = n;
                    while pos < len {
                        let chunk = (len - pos).min(zeros.len());
                        if ctx
                            .mem
                            .write_bytes(dst + pos as u64, &zeros[..chunk])
                            .is_err()
                        {
                            let _ = ctx.mem.write_bytes(addr, &DMA_CTL_ERROR.to_be_bytes());
                            return;
                        }
                        pos += chunk;
                    }
                }
                self.offset = self.offset.saturating_add(len);
            } else {
                let zeros = vec![0u8; len.min(4096)];
                let mut pos = 0;
                while pos < len {
                    let chunk = (len - pos).min(zeros.len());
                    if ctx
                        .mem
                        .write_bytes(dst + pos as u64, &zeros[..chunk])
                        .is_err()
                    {
                        let _ = ctx.mem.write_bytes(addr, &DMA_CTL_ERROR.to_be_bytes());
                        return;
                    }
                    pos += chunk;
                }
                self.offset = self.offset.saturating_add(len);
            }
        } else if control & DMA_CTL_SKIP != 0 {
            self.offset = self.offset.saturating_add(len);
        }
        let _ = ctx.mem.write_bytes(addr, &0u32.to_be_bytes());
    }
}

impl PioDevice for FwCfg {
    fn pio_read(&mut self, port: u16, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        match port {
            0x511 => {
                let Some(data) = self.items.get(&self.selector) else {
                    return 0;
                };
                let count = (size as usize).min(4);
                let mut val = 0u64;
                for i in 0..count {
                    let b = data.get(self.offset).copied().unwrap_or(0);
                    self.offset = self.offset.saturating_add(1);
                    val |= (b as u64) << (i * 8);
                }
                val
            }
            0x514 => 0x5149_4F20u64.to_be() as u32 as u64, // "QEMU" DMA signature ("QIO ")
            0x518 => 0x554D_4551u64,                       // BE "QEMU" low dword
            _ => 0,
        }
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u64, ctx: &mut BusCtx<'_>) {
        match port {
            0x510 => {
                self.selector = value as u16;
                self.offset = 0;
            }
            0x514 => {
                if size == 4 {
                    self.dma_addr = (self.dma_addr & 0xFFFF_FFFF)
                        | (((value as u32).swap_bytes() as u64) << 32);
                } else if size == 8 {
                    self.dma_addr = value.swap_bytes();
                    self.run_dma(ctx);
                }
            }
            0x518 if size == 4 => {
                self.dma_addr =
                    (self.dma_addr & !0xFFFF_FFFF) | ((value as u32).swap_bytes() as u64);
                self.run_dma(ctx);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::{GuestMemory, IrqRouter};

    #[test]
    fn fw_cfg_signature_and_dma_e820() {
        let mut fw = FwCfg::new(256 * 1024 * 1024);
        let mut irq = IrqRouter::default();
        let mut mem = GuestMemory::new(64 * 1024);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };

        fw.pio_write(0x510, 2, FW_CFG_SIGNATURE as u64, &mut ctx);
        let mut sig = [0u8; 4];
        for b in &mut sig {
            *b = fw.pio_read(0x511, 1, &mut ctx) as u8;
        }
        assert_eq!(&sig, b"QEMU");

        // DMA read of etc/e820 (selector 0x20): 20 bytes -> [0, 256 MiB) RAM.
        let desc_gpa = 0x1000u64;
        let dst_gpa = 0x2000u64;
        let ctl = ((FW_CFG_ETC_E820 as u32) << 16) | DMA_CTL_SELECT | DMA_CTL_READ;
        ctx.mem.write_bytes(desc_gpa, &ctl.to_be_bytes()).unwrap();
        ctx.mem
            .write_bytes(desc_gpa + 4, &20u32.to_be_bytes())
            .unwrap();
        ctx.mem
            .write_bytes(desc_gpa + 8, &dst_gpa.to_be_bytes())
            .unwrap();
        fw.pio_write(
            0x514,
            4,
            ((desc_gpa >> 32) as u32).swap_bytes() as u64,
            &mut ctx,
        );
        fw.pio_write(0x518, 4, ((desc_gpa as u32).swap_bytes()) as u64, &mut ctx);

        let mut ctl_after = [0u8; 4];
        ctx.mem.read_bytes(desc_gpa, &mut ctl_after).unwrap();
        assert_eq!(u32::from_be_bytes(ctl_after), 0);
        assert_eq!(ctx.mem.read_uint(dst_gpa, 8).unwrap(), 0);
        assert_eq!(
            ctx.mem.read_uint(dst_gpa + 8, 8).unwrap(),
            256 * 1024 * 1024
        );
        assert_eq!(ctx.mem.read_uint(dst_gpa + 16, 4).unwrap(), 1);
    }
}
