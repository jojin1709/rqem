//! [`Machine`] — the assembled guest: RAM + MMIO/PIO routing + IRQ router.
//!
//! This is the composition root the backends (`rqem-accel` WHPX, `rqem-tcg`
//! interpreter) execute against. Address-space dispatch rules mirror QEMU:
//! guest RAM wins first, then registered MMIO regions; PIO goes to the
//! registered port region, reads of unclaimed ports return all-ones.

use crate::bus::{BusCtx, MmioDevice, PioDevice};
use crate::error::CoreResult;
use crate::irq::IrqRouter;
use crate::memory::GuestMemory;

pub struct Machine {
    pub memory: GuestMemory,
    pub irq: IrqRouter,
    pio_regions: Vec<(u16, u16, Box<dyn PioDevice>)>,
    mmio_regions: Vec<(u64, u64, Box<dyn MmioDevice>)>,
    /// `(gpa, offset_into_ram, len)` of the legacy BIOS alias above 4 GiB?
    /// Actually the i440FX top-of-4 GiB alias (`0xFFFC0000` for 256 KiB).
    /// Recorded when a BIOS is loaded so the WHPX backend can map it.
    pub bios_alias: Option<(u64, u64, u64)>,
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
