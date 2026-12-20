//! [`Machine`] — the assembled guest: RAM + MMIO/PIO routing + IRQ router.
//!
//! This is the composition root the backends (`rqem-accel` WHPX, `rqem-tcg`
//! interpreter) execute against. Address-space dispatch rules mirror QEMU:
//! guest RAM wins first, then registered MMIO regions; PIO goes to the
//! registered port region, reads of unclaimed ports return all-ones.

use crate::bus::{BusCtx, MmioDevice, PioDevice};
use crate::error::{CoreError, CoreResult};
use crate::irq::IrqRouter;
use crate::memory::GuestMemory;

/// Read-only flash ROM region mapped at the top of the 4 GiB address space
/// (e.g. `edk2-x86_64-code.fd` at `0x1_0000_0000 - len`).
pub struct FlashRegion {
    pub base_gpa: u64,
    pub data: GuestMemory,
}

pub struct Machine {
    pub memory: GuestMemory,
    pub irq: IrqRouter,
    pio_regions: Vec<(u16, u16, Box<dyn PioDevice>)>,
    mmio_regions: Vec<(u64, u64, Box<dyn MmioDevice>)>,
    /// `(gpa, offset_into_ram, len)` of the legacy BIOS alias above 4 GiB?
    /// Actually the i440FX top-of-4 GiB alias (`0xFFFC0000` for 256 KiB).
    /// Recorded when a BIOS is loaded so the WHPX backend can map it.
    pub bios_alias: Option<(u64, u64, u64)>,
    /// UEFI firmware flash (`CODE`) mapped directly below 4 GiB.
    pub uefi_flash: Option<FlashRegion>,
    /// Optional writable UEFI NVRAM (`VARS`) mapped directly below `uefi_flash`.
    pub uefi_vars: Option<FlashRegion>,
    /// Optional directly mapped linear framebuffer (e.g., VGA `BAR0` at `0x8000_0000`)
    /// so guest GOP writes execute natively without per-pixel MMIO VM exits.
    pub vga_fb: Option<FlashRegion>,
    /// Guest-physical holes carved out of RAM (e.g. legacy VGA window
    /// `0xA0000..0xC0000`): accesses route to MMIO regions instead of RAM.
    /// The WHPX backend also unmaps these pages so accesses exit.
    memory_holes: Vec<(u64, u64)>,
}

impl Machine {
    pub fn new(ram_bytes: usize) -> Self {
        Self {
            memory: GuestMemory::new(ram_bytes),
            irq: IrqRouter::default(),
            pio_regions: Vec::new(),
            mmio_regions: Vec::new(),
            bios_alias: None,
            uefi_flash: None,
            uefi_vars: None,
            vga_fb: None,
            memory_holes: Vec::new(),
        }
    }

    pub fn ram_size(&self) -> u64 {
        self.memory.size()
    }

    /// Carve a hole out of guest RAM: accesses in `base..base+len` go to
    /// MMIO regions, not RAM. Ranges should be page-aligned (WHPX unmaps
    /// whole pages).
    pub fn add_memory_hole(&mut self, base: u64, len: u64) {
        self.memory_holes.push((base, len));
    }

    pub fn memory_holes(&self) -> &[(u64, u64)] {
        &self.memory_holes
    }

    fn in_hole(&self, gpa: u64, size: u8) -> bool {
        let end = gpa.saturating_add(size as u64);
        self.memory_holes
            .iter()
            .any(|(base, len)| gpa < base.saturating_add(*len) && end > *base)
    }

    /// Register a PIO device covering `base..base+len`.
    pub fn register_pio(&mut self, base: u16, len: u16, dev: Box<dyn PioDevice>) {
        self.pio_regions.push((base, len, dev));
    }

    /// Register an MMIO device covering `base..base+len` (GPA space).
    pub fn register_mmio(&mut self, base: u64, len: u64, dev: Box<dyn MmioDevice>) {
        self.mmio_regions.push((base, len, dev));
    }

    pub fn read_ram(&self, addr: u64, buf: &mut [u8]) -> CoreResult<()> {
        self.memory.read_bytes(addr, buf)
    }

    pub fn write_ram(&mut self, addr: u64, buf: &[u8]) -> CoreResult<()> {
        self.memory.write_bytes(addr, buf)
    }

    /// Load a legacy BIOS image ending at 1 MiB and record its alias mapping
    /// at the top of the 4 GiB space (i440FX firmware window).
    pub fn load_legacy_bios(&mut self, image: &[u8]) -> CoreResult<u64> {
        let gpa = self.memory.load_legacy_bios(image)?;
        if !image.is_empty() && image.len() as u64 <= 0x400_0000 {
            let alias_gpa = 0x1_0000_0000u64 - image.len() as u64;
            self.bios_alias = Some((alias_gpa, gpa, image.len() as u64));
        }
        Ok(gpa)
    }

    /// Load a UEFI firmware flash image (`edk2-x86_64-code.fd`) at the top
    /// of the 4 GiB address space (`0x1_0000_0000 - len`).
    ///
    /// Image must be non-empty, page-aligned (4 KiB), and at most 16 MiB.
    pub fn load_uefi_code(&mut self, image: &[u8]) -> CoreResult<u64> {
        const MAX_UEFI_FLASH: usize = 16 * 1024 * 1024;
        if image.is_empty() || image.len() > MAX_UEFI_FLASH || !image.len().is_multiple_of(4096) {
            return Err(CoreError::FirmwareTooLarge { len: image.len() });
        }
        let mut data = GuestMemory::new(image.len());
        data.write_bytes(0, image)?;
        let base_gpa = 0x1_0000_0000u64 - image.len() as u64;
        self.uefi_flash = Some(FlashRegion { base_gpa, data });
        Ok(base_gpa)
    }

    /// Load a writable UEFI NVRAM (`VARS`) image directly below `uefi_flash`.
    /// Must be called after [`Self::load_uefi_code`].
    pub fn load_uefi_vars(&mut self, image: &[u8]) -> CoreResult<u64> {
        const MAX_UEFI_VARS: usize = 16 * 1024 * 1024;
        if image.is_empty() || image.len() > MAX_UEFI_VARS || !image.len().is_multiple_of(4096) {
            return Err(CoreError::FirmwareTooLarge { len: image.len() });
        }
        let code_base = self
            .uefi_flash
            .as_ref()
            .map(|f| f.base_gpa)
            .unwrap_or(0x1_0000_0000);
        let base_gpa = code_base
            .checked_sub(image.len() as u64)
            .ok_or(CoreError::FirmwareTooLarge { len: image.len() })?;
        let mut data = GuestMemory::new(image.len());
        data.write_bytes(0, image)?;
        self.uefi_vars = Some(FlashRegion { base_gpa, data });
        Ok(base_gpa)
    }

    /// Map a page-aligned direct linear framebuffer at `base_gpa` (Read|Write in WHPX).
    pub fn enable_vga_fb(&mut self, base_gpa: u64, size: usize) -> CoreResult<()> {
        if size == 0 || !size.is_multiple_of(4096) || !base_gpa.is_multiple_of(4096) {
            return Err(CoreError::FirmwareTooLarge { len: size });
        }
        self.vga_fb = Some(FlashRegion {
            base_gpa,
            data: GuestMemory::new(size),
        });
        Ok(())
    }

    /// PIO read. Unclaimed ports read as all-ones (real bus behaviour).
    pub fn pio_read(&mut self, port: u16, size: u8) -> u64 {
        let end = port as u32 + size as u32;
        let irq = &mut self.irq;
        let mem = &mut self.memory;
        let regions = &mut self.pio_regions;
        for (base, len, dev) in regions.iter_mut() {
            if port >= *base && end <= (*base as u32 + *len as u32) {
                let mut ctx = BusCtx { irq, mem };
                return dev.pio_read(port, size, &mut ctx);
            }
        }
        match size {
            1 => 0xFF,
            2 => 0xFFFF,
            _ => 0xFFFF_FFFF,
        }
    }

    /// PIO write. Unclaimed ports are ignored.
    pub fn pio_write(&mut self, port: u16, size: u8, value: u64) {
        let end = port as u32 + size as u32;
        let irq = &mut self.irq;
        let mem = &mut self.memory;
        let regions = &mut self.pio_regions;
        for (base, len, dev) in regions.iter_mut() {
            if port >= *base && end <= (*base as u32 + *len as u32) {
                let mut ctx = BusCtx { irq, mem };
                dev.pio_write(port, size, value, &mut ctx);
                return;
            }
        }
    }

    /// MMIO read: RAM first (unless GPA is in a carved hole), then regions.
    /// Returns 0 for unclaimed GPA.
    pub fn mmio_read(&mut self, gpa: u64, size: u8) -> u64 {
        if !self.in_hole(gpa, size) && self.memory.contains(gpa, size as usize) {
            return self.memory.read_uint(gpa, size).unwrap_or(0);
        }
        let Some(end) = gpa.checked_add(size as u64) else {
            return 0;
        };
        if let Some(flash) = &self.uefi_flash {
            if gpa >= flash.base_gpa && end <= flash.base_gpa + flash.data.size() {
                return flash
                    .data
                    .read_uint(gpa - flash.base_gpa, size)
                    .unwrap_or(0);
            }
        }
        if let Some(vars) = &self.uefi_vars {
            if gpa >= vars.base_gpa && end <= vars.base_gpa + vars.data.size() {
                return vars.data.read_uint(gpa - vars.base_gpa, size).unwrap_or(0);
            }
        }
        if let Some(fb) = &self.vga_fb {
            if gpa >= fb.base_gpa && end <= fb.base_gpa + fb.data.size() {
                return fb.data.read_uint(gpa - fb.base_gpa, size).unwrap_or(0);
            }
        }
        let irq = &mut self.irq;
        let mem = &mut self.memory;
        let regions = &mut self.mmio_regions;
        for (base, len, dev) in regions.iter_mut() {
            if gpa >= *base && end <= *base + *len {
                let mut ctx = BusCtx { irq, mem };
                return dev.mmio_read(gpa, size, &mut ctx);
            }
        }
        0
    }

    /// MMIO write: RAM first, then regions. Returns `false` if unclaimed
    /// (the WHPX emulator reports unhandled accesses back to the loop).
    pub fn mmio_write(&mut self, gpa: u64, size: u8, value: u64) -> bool {
        if !self.in_hole(gpa, size) && self.memory.contains(gpa, size as usize) {
            return self.memory.write_uint(gpa, size, value).is_ok();
        }
        let Some(end) = gpa.checked_add(size as u64) else {
            return false;
        };
        if let Some(flash) = &self.uefi_flash {
            if gpa >= flash.base_gpa && end <= flash.base_gpa + flash.data.size() {
                // Read-only UEFI CODE flash: ignore writes cleanly (CFI probe).
                return true;
            }
        }
        if let Some(vars) = &mut self.uefi_vars {
            if gpa >= vars.base_gpa && end <= vars.base_gpa + vars.data.size() {
                return vars
                    .data
                    .write_uint(gpa - vars.base_gpa, size, value)
                    .is_ok();
            }
        }
        if let Some(fb) = &mut self.vga_fb {
            if gpa >= fb.base_gpa && end <= fb.base_gpa + fb.data.size() {
                return fb.data.write_uint(gpa - fb.base_gpa, size, value).is_ok();
            }
        }
        let irq = &mut self.irq;
        let mem = &mut self.memory;
        let regions = &mut self.mmio_regions;
        for (base, len, dev) in regions.iter_mut() {
            if gpa >= *base && end <= *base + *len {
                let mut ctx = BusCtx { irq, mem };
                dev.mmio_write(gpa, size, value, &mut ctx);
                return true;
            }
        }
        false
    }

    /// Whether `gpa` is claimed by RAM or a registered MMIO region.
    pub fn is_mapped(&self, gpa: u64, size: u8) -> bool {
        if !self.in_hole(gpa, size) && self.memory.contains(gpa, size as usize) {
            return true;
        }
        let Some(end) = gpa.checked_add(size as u64) else {
            return false;
        };
        if let Some(flash) = &self.uefi_flash {
            if gpa >= flash.base_gpa && end <= flash.base_gpa + flash.data.size() {
                return true;
            }
        }
        if let Some(vars) = &self.uefi_vars {
            if gpa >= vars.base_gpa && end <= vars.base_gpa + vars.data.size() {
                return true;
            }
        }
        if let Some(fb) = &self.vga_fb {
            if gpa >= fb.base_gpa && end <= fb.base_gpa + fb.data.size() {
                return true;
            }
        }
        self.mmio_regions
            .iter()
            .any(|(base, len, _)| gpa >= *base && end <= base + len)
    }

    /// Drive device timers (PIT etc.). Called by the backend loop between
    /// exits — devices raise IRQs through the router here.
    pub fn tick_devices(&mut self) {
        let irq = &mut self.irq;
        let mem = &mut self.memory;
        let pio = &mut self.pio_regions;
        for (_, _, dev) in pio.iter_mut() {
            let mut ctx = BusCtx { irq, mem };
            dev.tick(&mut ctx);
        }
        let irq = &mut self.irq;
        let mem = &mut self.memory;
        let mmio = &mut self.mmio_regions;
        for (_, _, dev) in mmio.iter_mut() {
            let mut ctx = BusCtx { irq, mem };
            dev.tick(&mut ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_uefi_code_places_at_top_of_4gib_and_maps_mmio() {
        let mut m = Machine::new(2 * 1024 * 1024);
        assert!(m.load_uefi_code(&[]).is_err(), "empty image rejected");
        assert!(
            m.load_uefi_code(&[0u8; 4097]).is_err(),
            "non-page-aligned image rejected"
        );
        let mut img = vec![0x90u8; 64 * 1024];
        img[0..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        let base = m.load_uefi_code(&img).unwrap();
        assert_eq!(base, 0xFFFF_0000);
        assert!(m.is_mapped(base, 4));
        assert_eq!(m.mmio_read(base, 4), 0x1234_5678);
        // Read-only flash ignores writes cleanly without faulting.
        assert!(m.mmio_write(base, 4, 0xDEAD_BEEF));
        assert_eq!(m.mmio_read(base, 4), 0x1234_5678);
    }

    #[test]
    fn load_uefi_vars_maps_below_code_and_is_writable() {
        let mut m = Machine::new(2 * 1024 * 1024);
        let code = vec![0x90u8; 64 * 1024];
        let code_base = m.load_uefi_code(&code).unwrap();
        let vars = vec![0xFFu8; 16 * 1024];
        let vars_base = m.load_uefi_vars(&vars).unwrap();
        assert_eq!(vars_base, code_base - 16 * 1024);
        assert!(m.is_mapped(vars_base, 4));
        assert!(m.mmio_write(vars_base, 4, 0xCAFE_BABE));
        assert_eq!(m.mmio_read(vars_base, 4), 0xCAFE_BABE);
    }
}
