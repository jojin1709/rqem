//! PCI bus: i440FX host bridge (CF8/CFC), ECAM window, dynamic BAR
//! allocation/routing, and MMIO dispatch to device BARs.
//!
//! Modelled on QEMU `hw/pci-host/i440fx.c` (CF8/CFC), `hw/pci/pci.c`
//! (config space + BAR sizing semantics: write ~0, read back size mask),
//! and the q35 ECAM root complex. One [`PciBus`] owns all functions;
//! the host bridge, ECAM decode, and the MMIO aperture router are views
//! onto the same bus. `Machine` registers the aperture once
//! (`0x8000_0000..0xE000_0000`); BAR writes reprogram the router map
//! dynamically, exactly like hardware decoding.

use rqem_core::{BusCtx, MmioDevice, PioDevice};
use std::sync::{Arc, Mutex};

pub const PCI_MMIO_APERTURE_BASE: u64 = 0x8000_0000;
pub const PCI_MMIO_APERTURE_SIZE: u64 = 0x6000_0000;
pub const PCI_ECAM_BASE: u64 = 0xE000_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciBar {
    pub size: u64,
    pub io: bool,
    pub is64: bool,
    /// Programmed base address (without type bits).
    pub addr: u64,
}

impl PciBar {
    pub fn mem32(size: u64, addr: u64) -> Self {
        Self {
            size,
            io: false,
            is64: false,
            addr,
        }
    }
    pub fn mem64(size: u64, addr: u64) -> Self {
        Self {
            size,
            io: false,
            is64: true,
            addr,
        }
    }
    pub fn io(size: u64, addr: u64) -> Self {
        Self {
            size,
            io: true,
            is64: false,
            addr,
        }
    }
    fn type_bits(&self) -> u32 {
        if self.io {
            1
        } else if self.is64 {
            4
        } else {
            0
        }
    }
    /// Low dword as read from config space (with sizing mask applied).
    fn low_dword(&self) -> u32 {
        let masked = (self.addr & !(self.size - 1)) as u32;
        masked | self.type_bits()
    }
    fn high_dword(&self) -> u32 {
        ((self.addr & !(self.size - 1)) >> 32) as u32
    }
}

#[derive(Debug, Clone)]
pub struct PciFunction {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub space: [u8; 256],
    pub bars: [Option<PciBar>; 6],
}

impl PciFunction {
    /// Append a standard 64-bit PCI MSI capability (`cap_id = 0x05`, 16 bytes)
    /// into config space, chaining off the existing capability list.
    pub fn add_msi_capability(&mut self, cap_off: u8) {
        let mut p = cap_off as usize;
        if p + 16 > 256 {
            return;
        }
        // Find tail of existing capability list (or set cap pointer at 0x34).
        if self.space[0x06] & 0x10 == 0 || self.space[0x34] == 0 {
            self.space[0x06] |= 0x10;
            self.space[0x34] = cap_off;
        } else {
            let mut cur = self.space[0x34] as usize;
            while cur != 0 && cur + 2 <= 256 && self.space[cur + 1] != 0 {
                cur = self.space[cur + 1] as usize;
            }
            if cur + 2 <= 256 {
                self.space[cur + 1] = cap_off;
            }
        }
        self.space[p] = 0x05; // PCI_CAP_ID_MSI
        self.space[p + 1] = 0x00; // Next = end of list
                                  // Message Control: 64-bit address capable (bit 7 = 0x0080)
        self.space[p + 2..p + 4].copy_from_slice(&0x0080u16.to_le_bytes());
        p += 4;
        self.space[p..p + 12].fill(0);
    }

    pub fn new(
        bus: u8,
        dev: u8,
        func: u8,
        vendor: u16,
        device: u16,
        class: u32,
        revision: u8,
    ) -> Self {
        let mut space = [0u8; 256];
        space[0x00..0x02].copy_from_slice(&vendor.to_le_bytes());
        space[0x02..0x04].copy_from_slice(&device.to_le_bytes());
        space[0x08] = revision;
        space[0x09] = (class & 0xFF) as u8;
        space[0x0A] = ((class >> 8) & 0xFF) as u8;
        space[0x0B] = ((class >> 16) & 0xFF) as u8;
        space[0x0E] = 0x00;
        Self {
            bus,
            dev,
            func,
            space,
            bars: Default::default(),
        }
    }

    fn sync_bar_space(&mut self) {
        for (i, bar) in self.bars.iter().enumerate() {
            let off = 0x10 + i * 4;
            match bar {
                Some(b) => {
                    self.space[off..off + 4].copy_from_slice(&b.low_dword().to_le_bytes());
                    if b.is64 && i + 1 < 6 {
                        self.space[off + 4..off + 8].copy_from_slice(&b.high_dword().to_le_bytes());
                    }
                }
                None => {
                    self.space[off..off + 4].fill(0x00);
                }
            }
        }
    }
}

struct PciEntry {
    func: PciFunction,
    /// Per-BAR MMIO handlers (index = BAR number).
    handlers: [Option<Arc<Mutex<dyn MmioDevice>>>; 6],
}

impl PciEntry {
    fn new(func: PciFunction) -> Self {
        Self {
            func,
            handlers: Default::default(),
        }
    }
}

pub struct PciBus {
    entries: Vec<PciEntry>,
    aperture_next: u64,
}

impl Default for PciBus {
    fn default() -> Self {
        Self::new()
    }
}

impl PciBus {
    pub fn new() -> Self {
        let mut host = PciFunction::new(0, 0, 0, 0x8086, 0x1237, 0x0006_0000, 0x02);
        host.space[0x0E] = 0x80;
        host.sync_bar_space();
        Self {
            entries: vec![PciEntry::new(host)],
            aperture_next: PCI_MMIO_APERTURE_BASE,
        }
    }

    fn alloc_aperture(&mut self, size: u64, align: u64) -> u64 {
        let addr = self.aperture_next.div_ceil(align) * align;
        self.aperture_next = addr + size;
        addr
    }

    fn free_slot(&self) -> Option<u8> {
        (1..=31u8).find(|d| {
            !self
                .entries
                .iter()
                .any(|e| e.func.dev == *d && e.func.bus == 0)
        })
    }

    /// Add a modern virtio-blk PCI device (vendor 1AF4, device 1042) with
    /// a pre-assigned 64-bit BAR0 in the MMIO aperture and standard
    /// VirtIO 1.0 capabilities (COMMON/NOTIFY/ISR/DEVICE_CFG).
    /// Returns `(device_number, bar0_base)`.
    pub fn add_virtio_blk(
        &mut self,
        backend: Box<dyn rqem_block::BlockDevice>,
        readonly: bool,
        serial: &str,
    ) -> Result<(u8, u64), String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        let bar_size = crate::virtio::VIRTIO_PCI_BAR_SIZE;
        let bar_addr = self.alloc_aperture(bar_size, bar_size);
        let mut func = PciFunction::new(0, dev, 0, 0x1AF4, 0x1042, 0x0001_0000, 0x01);
        func.space[0x06] = 0x10; // PCI_STATUS_CAP_LIST
        func.space[0x2C..0x2E].copy_from_slice(&0x1AF4u16.to_le_bytes());
        // VirtIO 1.0 PCI §4.1.2.1: non-transitional Subsystem Device ID >= 0x40 (OVMF Virtio10Dxe requires > 0x3F).
        func.space[0x2E..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
        func.space[0x3C] = 10; // interrupt line (INTx -> IRQ10)
        func.space[0x3D] = 1; // interrupt pin INTA
        func.space[0x34] = 0x40; // capability pointer
        func.bars[0] = Some(PciBar::mem64(bar_size, bar_addr));
        write_virtio_caps(&mut func.space);
        func.add_msi_capability(0x88);
        func.sync_bar_space();
        let handler: Arc<Mutex<dyn MmioDevice>> = Arc::new(Mutex::new(
            crate::virtio::VirtioBlkPci::new(backend, readonly, serial),
        ));
        let mut entry = PciEntry::new(func);
        entry.handlers[0] = Some(handler);
        self.entries.push(entry);
        Ok((dev, bar_addr))
    }

    /// Add a modern virtio-net PCI device (1AF4:1041) on a 64-bit BAR0.
    /// Returns `(device_number, bar0_base)`.
    pub fn add_virtio_net(
        &mut self,
        handle: rqem_net::SlirpHandle,
        mac: [u8; 6],
    ) -> Result<(u8, u64), String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        let bar_size = crate::virtio::VIRTIO_PCI_BAR_SIZE;
        let bar_addr = self.alloc_aperture(bar_size, bar_size);
        let mut func = PciFunction::new(0, dev, 0, 0x1AF4, 0x1041, 0x0002_0000, 0x01);
        func.space[0x06] = 0x10; // PCI_STATUS_CAP_LIST
        func.space[0x2C..0x2E].copy_from_slice(&0x1AF4u16.to_le_bytes());
        // VirtIO 1.0 PCI §4.1.2.1: non-transitional Subsystem Device ID >= 0x40 (OVMF Virtio10Dxe requires > 0x3F).
        func.space[0x2E..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
        func.space[0x3C] = 11; // interrupt line (INTx -> IRQ11)
        func.space[0x3D] = 1;
        func.space[0x34] = 0x40;
        func.bars[0] = Some(PciBar::mem64(bar_size, bar_addr));
        // Net layout: NOTIFY needs 2 queue slots (0x1000 stride), so ISR
        // and DEVICE_CFG shift up one page vs the blk layout.
        write_virtio_caps_at(&mut func.space, 0x3000, 0x4000);
        func.add_msi_capability(0x88);
        func.sync_bar_space();
        let handler: Arc<Mutex<dyn MmioDevice>> =
            Arc::new(Mutex::new(crate::virtio::VirtioNetPci::new(handle, mac)));
        let mut entry = PciEntry::new(func);
        entry.handlers[0] = Some(handler);
        self.entries.push(entry);
        Ok((dev, bar_addr))
    }

    /// Tick every BAR handler (RX fills, audio DMA). Called via the
    /// aperture router from `Machine::tick_devices`.
    pub fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        for e in self.entries.iter() {
            for h in e.handlers.iter().flatten() {
                h.lock().unwrap().tick(ctx);
            }
        }
    }

    /// Add an Intel ICH9 AHCI (SATA 1.3.1) controller (`8086:2922`):
    /// BAR5 = ABAR MMIO registers (`0x1000` bytes). Returns `(device_number, abar)`.
    pub fn add_ahci(
        &mut self,
        backend: Box<dyn rqem_block::BlockDevice>,
        is_cdrom: bool,
        serial: &str,
    ) -> Result<(u8, u64), String> {
        self.add_ahci_ports(
            vec![crate::ahci::AhciPortConfig {
                backend,
                is_cdrom,
                serial: serial.to_string(),
            }],
            false,
        )
    }

    pub fn add_ahci_ports(
        &mut self,
        ports: Vec<crate::ahci::AhciPortConfig>,
        debug: bool,
    ) -> Result<(u8, u64), String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        let abar = self.alloc_aperture(0x1000, 0x1000);
        // Class 01h (Mass Storage), Subclass 06h (SATA), ProgIF 01h (AHCI 1.0)
        let mut func = PciFunction::new(0, dev, 0, 0x8086, 0x2922, 0x0001_0601, 0x02);
        func.space[0x3C] = crate::ahci::AHCI_IRQ;
        func.space[0x3D] = 1;
        func.bars[5] = Some(PciBar::mem32(0x1000, abar));
        func.sync_bar_space();
        let mut entry = PciEntry::new(func);
        entry.handlers[5] = Some(Arc::new(Mutex::new(crate::ahci::AhciPci::new_ports(
            ports, debug,
        ))));
        self.entries.push(entry);
        Ok((dev, abar))
    }

    /// Add an Intel PIIX3 UHCI USB 1.1 controller (`8086:7020`, BAR4 IO `0xD000..0xD020`).
    pub fn add_uhci(&mut self) -> Result<u8, String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        // Class 0Ch (Serial Bus), Subclass 03h (USB), ProgIF 00h (UHCI)
        let mut func = PciFunction::new(0, dev, 0, 0x8086, 0x7020, 0x000C_0300, 0x01);
        func.space[0x3C] = crate::usb::UHCI_IRQ;
        func.space[0x3D] = 4; // INTD#
        func.bars[4] = Some(PciBar::io(0x20, crate::usb::UHCI_IO_BAR_ADDR as u64));
        func.sync_bar_space();
        self.entries.push(PciEntry::new(func));
        Ok(dev)
    }

    /// Add a modern virtio-9p shared-folder PCI device (`1AF4:1049`).
    pub fn add_virtio_9p(
        &mut self,
        root: std::path::PathBuf,
        mount_tag: &str,
    ) -> Result<(u8, u64), String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        let bar_size = crate::virtio::VIRTIO_PCI_BAR_SIZE;
        let bar_addr = self.alloc_aperture(bar_size, bar_size);
        let mut func = PciFunction::new(0, dev, 0, 0x1AF4, 0x1049, 0x0002_8000, 0x01);
        func.space[0x06] = 0x10;
        func.space[0x2C..0x2E].copy_from_slice(&0x1AF4u16.to_le_bytes());
        func.space[0x2E..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
        func.space[0x3C] = 10;
        func.space[0x3D] = 1;
        func.space[0x34] = 0x40;
        func.bars[0] = Some(PciBar::mem64(bar_size, bar_addr));
        write_virtio_caps(&mut func.space);
        func.add_msi_capability(0x88);
        func.sync_bar_space();
        let handler: Arc<Mutex<dyn MmioDevice>> = Arc::new(Mutex::new(
            crate::virtio_ext::Virtio9pPci::new(root, mount_tag),
        ));
        let mut entry = PciEntry::new(func);
        entry.handlers[0] = Some(handler);
        self.entries.push(entry);
        Ok((dev, bar_addr))
    }

    /// Add a modern virtio-serial guest-agent PCI device (`1AF4:1043`).
    pub fn add_virtio_serial(
        &mut self,
        channel: Arc<Mutex<crate::virtio_ext::VirtioSerialChannel>>,
    ) -> Result<(u8, u64), String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        let bar_size = crate::virtio::VIRTIO_PCI_BAR_SIZE;
        let bar_addr = self.alloc_aperture(bar_size, bar_size);
        let mut func = PciFunction::new(0, dev, 0, 0x1AF4, 0x1043, 0x0007_8000, 0x01);
        func.space[0x06] = 0x10;
        func.space[0x2C..0x2E].copy_from_slice(&0x1AF4u16.to_le_bytes());
        func.space[0x2E..0x30].copy_from_slice(&0x1100u16.to_le_bytes());
        func.space[0x3C] = 11;
        func.space[0x3D] = 1;
        func.space[0x34] = 0x40;
        func.bars[0] = Some(PciBar::mem64(bar_size, bar_addr));
        write_virtio_caps(&mut func.space);
        func.add_msi_capability(0x88);
        func.sync_bar_space();
        let handler: Arc<Mutex<dyn MmioDevice>> =
            Arc::new(Mutex::new(crate::virtio_ext::VirtioSerialPci::new(channel)));
        let mut entry = PciEntry::new(func);
        entry.handlers[0] = Some(handler);
        self.entries.push(entry);
        Ok((dev, bar_addr))
    }

    /// Add an Intel ICH AC97 audio controller (8086:2415): BAR0 = IO mixer
    /// (pre-assigned 0xE000), BAR1 = MMIO bus-master registers.
    /// Returns `(device_number, bm_bar)`.
    pub fn add_ac97(
        &mut self,
        state: Arc<Mutex<crate::ac97::Ac97State>>,
    ) -> Result<(u8, u64), String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        let bm_bar = self.alloc_aperture(0x1000, 0x1000);
        let mut func = PciFunction::new(0, dev, 0, 0x8086, 0x2415, 0x0004_0100, 0x00);
        func.space[0x3C] = crate::ac97::AC97_IRQ;
        func.space[0x3D] = 1;
        func.bars[0] = Some(PciBar::io(0x100, crate::ac97::AC97_IO_BAR_ADDR as u64));
        func.bars[1] = Some(PciBar::mem32(0x1000, bm_bar));
        func.sync_bar_space();
        let mut entry = PciEntry::new(func);
        entry.handlers[1] = Some(Arc::new(Mutex::new(crate::ac97::Ac97BmBar { state })));
        self.entries.push(entry);
        Ok((dev, bm_bar))
    }

    /// Add minimal PIIX3 ISA bridge (`00:01.0`, 8086:7000) and PIIX4 Power
    /// Management (`00:01.3`, 8086:7113) with `PMBA = 0x601` (`0x600` IO base)
    /// and `PMREGMISC = 0x01` (`PMIOSE`). Required by EDK II `AcpiTimerLib`.
    pub fn add_piix4_pm(&mut self) {
        let mut isa = PciFunction::new(0, 1, 0, 0x8086, 0x7000, 0x0006_0100, 0x00);
        isa.space[0x0E] = 0x80; // multifunction
        isa.sync_bar_space();
        self.entries.push(PciEntry::new(isa));

        let mut pm = PciFunction::new(0, 1, 3, 0x8086, 0x7113, 0x0006_8000, 0x03);
        pm.space[0x40..0x44].copy_from_slice(&0x0000_0601u32.to_le_bytes()); // PMBA = 0x600 | IO
        pm.space[0x80] = 0x01; // PMREGMISC: PMIOSE
        pm.sync_bar_space();
        self.entries.push(PciEntry::new(pm));
    }

    /// Add a QEMU-standard VGA device (1234:1111): BAR0 = 16 MiB linear
    /// framebuffer, BAR1 = IO (nominal), BAR2 = MMIO dispi registers.
    /// Returns `(device_number, fb_bar, reg_bar)`.
    pub fn add_vga(&mut self, state: crate::vga::SharedVgaState) -> Result<(u8, u64, u64), String> {
        let dev = self.free_slot().ok_or("no free PCI device slot")?;
        let fb_size = crate::vga::VGA_FB_SIZE as u64;
        let fb_bar = self.alloc_aperture(fb_size, fb_size);
        let reg_bar = self.alloc_aperture(0x1000, 0x1000);
        let mut func = PciFunction::new(0, dev, 0, 0x1234, 0x1111, 0x0003_0000, 0x00);
        func.bars[0] = Some(PciBar::mem32(fb_size, fb_bar));
        func.bars[1] = None;
        func.bars[2] = Some(PciBar::mem32(0x1000, reg_bar));
        func.sync_bar_space();
        let mut entry = PciEntry::new(func);
        entry.handlers[0] = Some(Arc::new(Mutex::new(crate::vga::VgaFbBar {
            state: Arc::clone(&state),
        })));
        entry.handlers[2] = Some(Arc::new(Mutex::new(crate::vga::VgaRegBar { state })));
        self.entries.push(entry);
        Ok((dev, fb_bar, reg_bar))
    }

    fn find(&self, bus: u8, dev: u8, func: u8) -> Option<&PciEntry> {
        self.entries
            .iter()
            .find(|e| e.func.bus == bus && e.func.dev == dev && e.func.func == func)
    }
    fn find_mut(&mut self, bus: u8, dev: u8, func: u8) -> Option<&mut PciEntry> {
        self.entries
            .iter_mut()
            .find(|e| e.func.bus == bus && e.func.dev == dev && e.func.func == func)
    }

    pub fn config_read(&self, bus: u8, dev: u8, func: u8, off: usize, size: u8) -> u64 {
        let Some(e) = self.find(bus, dev, func) else {
            return match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            };
        };
        let dword = self.config_dword(e, off & !3);
        let shift = ((off & 3) as u32) * 8;
        ((dword >> shift) as u64) & lane_mask(size) as u64
    }

    fn config_dword(&self, e: &PciEntry, aligned_off: usize) -> u32 {
        if aligned_off >= 256 {
            return 0; // PCIe extended config space: nothing implemented
        }
        // BAR region?
        if (0x10..0x28).contains(&aligned_off) {
            let idx = (aligned_off - 0x10) / 4;
            // 64-bit BAR second dword reads the high half.
            if idx > 0 {
                if let Some(prev) = &e.func.bars[idx - 1] {
                    if prev.is64 {
                        return prev.high_dword();
                    }
                }
            }
            return match &e.func.bars[idx] {
                Some(b) => b.low_dword(),
                None => 0x0000_0000,
            };
        }
        u32::from_le_bytes([
            e.func.space[aligned_off],
            e.func.space[aligned_off + 1],
            e.func.space[aligned_off + 2],
            e.func.space[aligned_off + 3],
        ])
    }

    pub fn config_write(&mut self, bus: u8, dev: u8, func: u8, off: usize, size: u8, val: u64) {
        if off >= 256 {
            return;
        }
        // BAR writes are intercepted for sizing/routing.
        if (0x10..0x28).contains(&(off & !3)) {
            self.config_write_bar(bus, dev, func, off, size, val);
            return;
        }
        let Some(e) = self.find_mut(bus, dev, func) else {
            return;
        };
        let shift = ((off & 3) as u32) * 8;
        let mask = lane_mask(size) << shift;
        let aligned = off & !3;
        let cur = u32::from_le_bytes([
            e.func.space[aligned],
            e.func.space[aligned + 1],
            e.func.space[aligned + 2],
            e.func.space[aligned + 3],
        ]);
        let new = (cur & !mask) | (((val as u32) << shift) & mask);
        e.func.space[aligned..aligned + 4].copy_from_slice(&new.to_le_bytes());
    }

    fn config_write_bar(&mut self, bus: u8, dev: u8, func: u8, off: usize, size: u8, val: u64) {
        let aligned = off & !3;
        let idx = (aligned - 0x10) / 4;
        let shift = ((off & 3) as u32) * 8;
        let Some(e) = self.find_mut(bus, dev, func) else {
            return;
        };
        // Is this the high dword of a 64-bit BAR?
        let is_high = idx > 0 && matches!(&e.func.bars[idx - 1], Some(b) if b.is64);
        if is_high {
            if let Some(bar) = &mut e.func.bars[idx - 1] {
                let mask = lane_mask(size) << shift;
                let cur = (bar.addr >> 32) as u32;
                let new = (cur & !mask) | (((val as u32) << shift) & mask);
                bar.addr = (bar.addr & 0xFFFF_FFFF) | ((new as u64) << 32);
                bar.addr &= !(bar.size - 1);
            }
        } else if let Some(bar) = &mut e.func.bars[idx] {
            let mask = lane_mask(size) << shift;
            let cur = bar.low_dword();
            let new = (cur & !mask) | (((val as u32) << shift) & mask);
            // Strip type bits, then mask to the programmed region size.
            let addr32 = (new & !0xF) as u64;
            let base = (bar.addr & 0xFFFF_FFFF_0000_0000) | addr32;
            bar.addr = base & !(bar.size - 1) & !(if bar.io { 0x3u64 } else { 0xFu64 });
        }
        // No BAR: writes ignored (reads return all-ones).
        let e2 = e;
        e2.func.sync_bar_space();
    }

    /// Dispatch an MMIO access to the device BAR containing `gpa`.
    /// Handler receives the BAR-relative offset.
    pub fn mmio_dispatch(
        &mut self,
        gpa: u64,
        size: u8,
        write: Option<u64>,
        ctx: &mut BusCtx<'_>,
    ) -> Option<u64> {
        for e in self.entries.iter() {
            for (slot, bar) in e.func.bars.iter().enumerate() {
                let Some(bar) = bar else { continue };
                let Some(handler) = &e.handlers[slot] else {
                    continue;
                };
                if bar.addr != 0
                    && bar.size >= size as u64
                    && gpa >= bar.addr
                    && gpa + size as u64 <= bar.addr + bar.size
                {
                    let off = gpa - bar.addr;
                    let mut h = handler.lock().unwrap();
                    return Some(match write {
                        Some(v) => {
                            h.mmio_write(off, size, v, ctx);
                            0
                        }
                        None => h.mmio_read(off, size, ctx),
                    });
                }
            }
        }
        None
    }
}

fn lane_mask(size: u8) -> u32 {
    match size {
        1 => 0xFF,
        2 => 0xFFFF,
        _ => 0xFFFF_FFFF,
    }
}

fn write_virtio_caps(space: &mut [u8; 256]) {
    write_virtio_caps_at(space, 0x2000, 0x3000);
}

fn write_virtio_caps_at(space: &mut [u8; 256], isr_off: u32, dev_off: u32) {
    // VirtIO 1.0 PCI capability chain (spec §4.1.4):
    // 0x40 COMMON(16B) -> 0x50 NOTIFY(20B) -> 0x64 ISR(16B) -> 0x74 DEVICE(16B) -> 0.
    // Layout: [0]=0x09, [1]=next, [2]=cap_len, [3]=cfg_type, [4]=bar,
    //         [5]=id, [6..8]=pad, [8..12]=offset, [12..16]=length, ([16..20]=notify_mult).
    let cap = |space: &mut [u8; 256],
               off: usize,
               next: u8,
               ty: u8,
               bar_off: u32,
               len: u32,
               mult: Option<u32>| {
        let cap_len: u8 = if mult.is_some() { 20 } else { 16 };
        space[off] = 0x09;
        space[off + 1] = next;
        space[off + 2] = cap_len;
        space[off + 3] = ty;
        space[off + 4] = 0; // BAR index 0
        space[off + 5] = 0;
        space[off + 6] = 0;
        space[off + 7] = 0;
        space[off + 8..off + 12].copy_from_slice(&bar_off.to_le_bytes());
        space[off + 12..off + 16].copy_from_slice(&len.to_le_bytes());
        if let Some(m) = mult {
            space[off + 16..off + 20].copy_from_slice(&m.to_le_bytes());
        }
    };
    cap(space, 0x40, 0x50, 1, 0x0000, 0x1000, None); // COMMON_CFG
    cap(
        space,
        0x50,
        0x64,
        2,
        0x1000,
        0x2000,
        Some(crate::virtio::VIRTIO_PCI_NOTIFY_MULTIPLIER),
    ); // NOTIFY_CFG
    cap(space, 0x64, 0x74, 3, isr_off, 0x1000, None); // ISR_CFG
    cap(space, 0x74, 0x00, 4, dev_off, 0x1000, None); // DEVICE_CFG
}

/// Minimal ACPI Power Management I/O block (`0x600..0x640`) for EDK II:
/// exposes the 24-bit 3.579545 MHz PM timer at `0x608` (`PM1a_TMR`).
pub struct AcpiPmIo {
    epoch: std::time::Instant,
    pm1_sts: u16,
    pm1_en: u16,
    pm1_cnt: u16,
}

impl Default for AcpiPmIo {
    fn default() -> Self {
        Self {
            epoch: std::time::Instant::now(),
            pm1_sts: 0,
            pm1_en: 0,
            pm1_cnt: 0x0001, // SCI_EN = 1 (ACPI mode enabled)
        }
    }
}

impl PioDevice for AcpiPmIo {
    fn pio_read(&mut self, port: u16, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        match port {
            0x600 => {
                if size == 4 {
                    (self.pm1_sts as u64) | ((self.pm1_en as u64) << 16)
                } else {
                    self.pm1_sts as u64
                }
            }
            0x602 => self.pm1_en as u64,
            0x604 => self.pm1_cnt as u64,
            0x608 => {
                // 3.579545 MHz 24-bit ACPI PM timer
                let ticks = (self.epoch.elapsed().as_secs_f64() * 3_579_545.0) as u64;
                ticks & 0x00FF_FFFF
            }
            _ => 0,
        }
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        match port {
            0x600 => {
                self.pm1_sts &= !(value as u16); // W1C
                if size == 4 {
                    self.pm1_en = (value >> 16) as u16;
                }
            }
            0x602 => self.pm1_en = value as u16,
            0x604 => self.pm1_cnt = value as u16,
            _ => {}
        }
    }
}

/// MMIO aperture router: one Machine region covering the whole PCI MMIO
/// aperture, dispatching by current BAR programming.
pub struct PciMmioRouter {
    pub bus: Arc<Mutex<PciBus>>,
}

impl PciMmioRouter {
    pub fn new(bus: Arc<Mutex<PciBus>>) -> Self {
        Self { bus }
    }
}

impl MmioDevice for PciMmioRouter {
    fn mmio_read(&mut self, gpa: u64, size: u8, ctx: &mut BusCtx<'_>) -> u64 {
        let mut bus = self.bus.lock().unwrap();
        bus.mmio_dispatch(gpa, size, None, ctx).unwrap_or(0)
    }
    fn mmio_write(&mut self, gpa: u64, size: u8, value: u64, ctx: &mut BusCtx<'_>) {
        let mut bus = self.bus.lock().unwrap();
        let _ = bus.mmio_dispatch(gpa, size, Some(value), ctx);
    }
    fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        let mut bus = self.bus.lock().unwrap();
        bus.tick(ctx);
    }
}

/// i440FX host bridge: CF8 address latch + CFC data window over a bus.
pub struct PciHostBridge {
    config_address: u32,
    pub bus: Arc<Mutex<PciBus>>,
}

impl PciHostBridge {
    pub fn new() -> Self {
        Self::with_bus(Arc::new(Mutex::new(PciBus::new())))
    }
    pub fn with_bus(bus: Arc<Mutex<PciBus>>) -> Self {
        Self {
            config_address: 0,
            bus,
        }
    }
}

impl Default for PciHostBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl PioDevice for PciHostBridge {
    fn pio_read(&mut self, port: u16, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let bus = self.bus.lock().unwrap();
        match port {
            0xCF8 => {
                let shift = (port & 3) * 8;
                ((self.config_address >> shift) & lane_mask(size)) as u64
            }
            0xCFC..=0xCFF => {
                let a = self.config_address;
                let (b, d, f) = decode_addr(a);
                let dword = bus.config_read(b, d, f, (a & !3) as usize & 0xFF, 4);
                let shift = (port & 3) * 8;
                (dword >> shift) & lane_mask(size) as u64
            }
            _ => 0xFFFF_FFFF,
        }
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        match port {
            0xCF8 => {
                let shift = (port & 3) * 8;
                let m = lane_mask(size) << shift;
                self.config_address = (self.config_address & !m) | (((value as u32) << shift) & m);
            }
            0xCFC..=0xCFF => {
                let a = self.config_address;
                let (b, d, f) = decode_addr(a);
                // Effective config offset: address register's offset with
                // the data-port lane (port & 3) applied.
                let off = ((a & !3) | ((port & 3) as u32)) as usize & 0xFF;
                let mut bus = self.bus.lock().unwrap();
                bus.config_write(b, d, f, off, size, value);
            }
            _ => {}
        }
    }
}

fn decode_addr(a: u32) -> (u8, u8, u8) {
    (
        ((a >> 16) & 0xFF) as u8,
        ((a >> 11) & 0x1F) as u8,
        ((a >> 8) & 7) as u8,
    )
}

/// PCIe ECAM root complex window over the same bus (q35-style).
pub struct PcieRootComplex {
    pub ecam_base: u64,
    pub bus: Arc<Mutex<PciBus>>,
}

impl PcieRootComplex {
    pub fn new(ecam_base: u64) -> Self {
        Self::with_bus(ecam_base, Arc::new(Mutex::new(PciBus::new())))
    }
    pub fn with_bus(ecam_base: u64, bus: Arc<Mutex<PciBus>>) -> Self {
        Self { ecam_base, bus }
    }

    fn decode(gpa: u64, ecam_base: u64) -> Option<(u8, u8, u8, usize)> {
        let rel = gpa.checked_sub(ecam_base)?;
        if rel >= 0x1000_0000 {
            return None;
        }
        let bus = ((rel >> 20) & 0xFF) as u8;
        let dev = ((rel >> 15) & 0x1F) as u8;
        let func = ((rel >> 12) & 7) as u8;
        let off = (rel & 0xFFF) as usize;
        Some((bus, dev, func, off))
    }
}

impl MmioDevice for PcieRootComplex {
    fn mmio_read(&mut self, gpa: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let Some((bus, dev, func, off)) = Self::decode(gpa, self.ecam_base) else {
            return 0;
        };
        self.bus
            .lock()
            .unwrap()
            .config_read(bus, dev, func, off, size)
    }

    fn mmio_write(&mut self, gpa: u64, size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let Some((bus, dev, func, off)) = Self::decode(gpa, self.ecam_base) else {
            return;
        };
        self.bus
            .lock()
            .unwrap()
            .config_write(bus, dev, func, off, size, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::{GuestMemory, IrqRouter};

    #[test]
    fn pci_msi_capability_is_chained_on_virtio() {
        let mut bus = PciBus::new();
        let tmp = std::env::temp_dir().join("rqem_pci_msi_test.raw");
        std::fs::write(&tmp, vec![0u8; 4096]).unwrap();
        let backend = Box::new(rqem_block::RawImage::open(&tmp).unwrap());
        let (dev, _) = bus.add_virtio_blk(backend, false, "MSI-TEST").unwrap();
        // Walk capability list from 0x34 until we find 0x05 (MSI).
        let mut cap = bus.config_read(0, dev, 0, 0x34, 1) as usize;
        let mut found_msi = false;
        for _ in 0..16 {
            if cap == 0 {
                break;
            }
            let id = bus.config_read(0, dev, 0, cap, 1);
            if id == 0x05 {
                found_msi = true;
                assert_eq!(bus.config_read(0, dev, 0, cap + 2, 2), 0x0080);
                break;
            }
            cap = bus.config_read(0, dev, 0, cap + 1, 1) as usize;
        }
        let _ = std::fs::remove_file(tmp);
        assert!(found_msi, "VirtIO-Blk must expose PCI MSI capability 0x05");
    }

    #[test]
    fn cf8_host_bridge_id() {
        let mut pci = PciHostBridge::new();
        let mut irq = IrqRouter::default();
        let mut mem = GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        pci.pio_write(0xCF8, 4, 0x0, &mut ctx);
        let vendor = pci.pio_read(0xCFC, 2, &mut ctx);
        let device = pci.pio_read(0xCFE, 2, &mut ctx);
        assert_eq!(vendor, 0x8086);
        assert_eq!(device, 0x1237);
        pci.pio_write(0xCF8, 4, (5u64) << 11, &mut ctx);
        assert_eq!(pci.pio_read(0xCFC, 4, &mut ctx), 0xFFFF_FFFF);
    }

    #[test]
    fn virtio_bar_sizing_probe() {
        let mut bus = PciBus::new();
        // Temp raw backing file with known content.
        let path = std::env::temp_dir().join(format!("rqem-pci-{}.img", std::process::id()));
        let mut data = vec![0u8; 8192];
        data[0..5].copy_from_slice(b"HELLO");
        std::fs::write(&path, &data).unwrap();
        let backend = rqem_block::RawImage::open(&path).unwrap();
        let (dev, bar) = bus
            .add_virtio_blk(Box::new(backend), false, "RQEM-HDD-0001")
            .unwrap();
        assert_eq!(dev, 1);
        assert_eq!(bar, PCI_MMIO_APERTURE_BASE);
        // Vendor/device/revision/subsystem via config (VirtIO 1.0 §4.1.2.1).
        assert_eq!(bus.config_read(0, dev, 0, 0x00, 2), 0x1AF4);
        assert_eq!(bus.config_read(0, dev, 0, 0x02, 2), 0x1042);
        assert!(bus.config_read(0, dev, 0, 0x08, 1) >= 0x01);
        assert_ne!(bus.config_read(0, dev, 0, 0x06, 2) & 0x10, 0);
        assert_eq!(bus.config_read(0, dev, 0, 0x2C, 2), 0x1AF4);
        assert!(
            bus.config_read(0, dev, 0, 0x2E, 2) >= 0x40,
            "VirtIO 1.0 non-transitional Subsystem Device ID must be >= 0x40 (OVMF Virtio10Dxe)"
        );
        // BAR0 pre-assigned low dword.
        assert_eq!(
            bus.config_read(0, dev, 0, 0x10, 4),
            ((bar as u32) | 4) as u64
        );
        // Sizing probe: write all-ones, read back size mask | type(64-bit=4).
        bus.config_write(0, dev, 0, 0x10, 4, 0xFFFF_FFFF);
        bus.config_write(0, dev, 0, 0x14, 4, 0xFFFF_FFFF);
        assert_eq!(bus.config_read(0, dev, 0, 0x10, 4), 0xFFFF_0004);
        assert_eq!(bus.config_read(0, dev, 0, 0x14, 4), 0xFFFF_FFFF);
        // Restore original BAR.
        bus.config_write(0, dev, 0, 0x10, 4, (bar & 0xFFFF_FFFF) | 4);
        bus.config_write(0, dev, 0, 0x14, 4, bar >> 32);
        assert_eq!(
            bus.config_read(0, dev, 0, 0x10, 4),
            ((bar as u32) | 4) as u64
        );
        // Capability pointer + VirtIO 1.0 chain (0x40 COMMON -> 0x50 NOTIFY -> 0x64 ISR -> 0x74 DEVICE).
        assert_eq!(bus.config_read(0, dev, 0, 0x34, 1), 0x40);
        assert_eq!(bus.config_read(0, dev, 0, 0x40, 1), 0x09);
        assert_eq!(bus.config_read(0, dev, 0, 0x41, 1), 0x50); // next -> NOTIFY
        assert_eq!(bus.config_read(0, dev, 0, 0x42, 1), 16); // cap_len
        assert_eq!(bus.config_read(0, dev, 0, 0x43, 1), 1); // COMMON_CFG
        assert_eq!(bus.config_read(0, dev, 0, 0x51, 1), 0x64); // next -> ISR
        assert_eq!(bus.config_read(0, dev, 0, 0x52, 1), 20); // cap_len
        assert_eq!(bus.config_read(0, dev, 0, 0x53, 1), 2); // NOTIFY_CFG
        let _ = std::fs::remove_file(path);
    }

    /// Minimal qcow2 (cluster 64K): header, refcount table/block,
    /// L1(2 entries), L2, one data cluster with "DATA" at guest 0.
    fn make_qcow2(path: &std::path::Path) {
        let cs = 65536usize;
        let mut img = vec![0u8; cs * 6];
        let p32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_be_bytes());
        let p64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_be_bytes());
        p32(&mut img, 0, 0x5146_49FB);
        p32(&mut img, 4, 3);
        p32(&mut img, 20, 16);
        p64(&mut img, 24, 0x2100_0000);
        p32(&mut img, 36, 2);
        p64(&mut img, 40, (3 * cs) as u64);
        p64(&mut img, 48, cs as u64);
        p32(&mut img, 56, 1);
        p32(&mut img, 96, 4);
        p32(&mut img, 100, 104);
        p64(&mut img, cs, (2 * cs) as u64 | (1u64 << 63));
        for i in 0..6usize {
            img[2 * cs + i * 2..2 * cs + i * 2 + 2].copy_from_slice(&1u16.to_be_bytes());
        }
        p64(&mut img, 3 * cs, (4 * cs) as u64 | (1u64 << 63));
        p64(&mut img, 4 * cs, (5 * cs) as u64 | (1u64 << 63));
        img[5 * cs..5 * cs + 4].copy_from_slice(b"DATA");
        std::fs::write(path, img).unwrap();
    }

    #[test]
    fn virtio_blk_pci_end_to_end() {
        use crate::virtio::*;
        use rqem_block::BlockDevice as _;
        let path =
            std::env::temp_dir().join(format!("rqem-virtiopci-{}.qcow2", std::process::id()));
        make_qcow2(&path);
        let backend = rqem_block::Qcow2Image::open(&path).unwrap();
        let mut bus = PciBus::new();
        let (dev, bar) = bus
            .add_virtio_blk(Box::new(backend), false, "RQEM-HDD-0001")
            .unwrap();
        assert_eq!(dev, 1);

        let mut mem = GuestMemory::new(1024 * 1024);
        let mut irq = IrqRouter::default();
        irq.set_mask(10, false);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };

        let rd32 = |bus: &mut PciBus, ctx: &mut BusCtx, off: u64| -> u64 {
            bus.mmio_dispatch(bar + off, 4, None, ctx).unwrap()
        };
        let wr = |bus: &mut PciBus, ctx: &mut BusCtx, off: u64, size: u8, v: u64| {
            bus.mmio_dispatch(bar + off, size, Some(v), ctx).unwrap();
        };

        // Feature negotiation: VERSION_1 is feature bit 32 (select=1).
        wr(&mut bus, &mut ctx, 0x00, 4, 1);
        assert_eq!(rd32(&mut bus, &mut ctx, 0x04) & 1, 1, "VERSION_1");
        wr(&mut bus, &mut ctx, 0x00, 4, 0);
        assert_ne!(rd32(&mut bus, &mut ctx, 0x04) & (1 << 1), 0, "SEG_MAX");
        // DEVICE_CFG capacity = virtual_size/512.
        let cap = bus.mmio_dispatch(bar + 0x3000, 8, None, &mut ctx).unwrap();
        assert_eq!(cap, 0x2100_0000 / 512);
        assert_eq!(
            bus.mmio_dispatch(bar + 0x3000 + 20, 4, None, &mut ctx)
                .unwrap(),
            512,
            "blk_size"
        );
        // Accept features: SEG_MAX|BLK_SIZE (low) + VERSION_1 (high=1).
        wr(&mut bus, &mut ctx, 0x0C, 4, (1 << 1) | (1 << 6));
        wr(&mut bus, &mut ctx, 0x08, 4, 1);
        wr(&mut bus, &mut ctx, 0x0C, 4, 1);

        // Program queue 0: desc@0x1000 avail@0x1100 used@0x1200, size 128.
        wr(&mut bus, &mut ctx, 0x16, 2, 0); // queue_select=0
        wr(&mut bus, &mut ctx, 0x18, 2, 128); // queue_size
        wr(&mut bus, &mut ctx, 0x20, 8, 0x1000);
        wr(&mut bus, &mut ctx, 0x28, 8, 0x1100);
        wr(&mut bus, &mut ctx, 0x30, 8, 0x1200);
        wr(&mut bus, &mut ctx, 0x1C, 2, 1); // queue_enable

        // Helper: build one request chain at descriptor index base.
        let put_desc =
            |mem: &mut GuestMemory, idx: u64, addr: u64, len: u32, flags: u16, next: u16| {
                let b = 0x1000 + idx * 16;
                mem.write_uint(b, 8, addr).unwrap();
                mem.write_uint(b + 8, 4, len as u64).unwrap();
                mem.write_uint(b + 12, 2, flags as u64).unwrap();
                mem.write_uint(b + 14, 2, next as u64).unwrap();
            };
        let put_req = |mem: &mut GuestMemory,
                       base: u64,
                       ty: u32,
                       sector: u64,
                       data_addr: u64,
                       data_len: u32,
                       data_flags: u16,
                       status_addr: u64| {
            put_desc(
                mem,
                base,
                0x2000 + base * 0x100,
                16,
                VIRTQ_DESC_F_NEXT,
                base as u16 + 1,
            );
            put_desc(
                mem,
                base + 1,
                data_addr,
                data_len,
                data_flags | VIRTQ_DESC_F_NEXT,
                base as u16 + 2,
            );
            put_desc(mem, base + 2, status_addr, 1, 0, 0);
            let h = 0x2000 + base * 0x100;
            mem.write_uint(h, 4, ty as u64).unwrap();
            mem.write_uint(h + 8, 8, sector).unwrap();
        };

        // READ sector 0 -> desc 0/1/2, avail idx=1.
        put_req(
            ctx.mem,
            0,
            VIRTIO_BLK_T_IN,
            0,
            0x3000,
            16,
            VIRTQ_DESC_F_WRITE,
            0x4000,
        );
        ctx.mem.write_uint(0x1102, 2, 1).unwrap();
        ctx.mem.write_uint(0x1104, 2, 0).unwrap();
        wr(&mut bus, &mut ctx, 0x1000, 2, 0); // NOTIFY queue 0
        let mut buf = [0u8; 4];
        ctx.mem.read_bytes(0x3000, &mut buf).unwrap();
        assert_eq!(&buf, b"DATA");
        assert_eq!(ctx.mem.read_uint(0x4000, 1).unwrap(), 0, "status OK");
        assert_eq!(ctx.mem.read_uint(0x1202, 2).unwrap(), 1, "used.idx");
        // INTx raised on IRQ10 -> CPU acknowledges -> ISR read clears & deasserts INTx -> EOI.
        assert_eq!(ctx.irq.acknowledge(), Some((10, 0x72))); // slave PIC base 0x70 + line 2
        assert_eq!(
            bus.mmio_dispatch(bar + 0x2000, 1, None, &mut ctx).unwrap(),
            1
        );
        assert_eq!(
            bus.mmio_dispatch(bar + 0x2000, 1, None, &mut ctx).unwrap(),
            0
        );
        ctx.irq.eoi_generic();

        // WRITE sector 128 (guest offset 64 KiB, unallocated -> COW alloc)
        // chain desc 3/4/5, avail idx=2 ring[1]=3.
        put_req(ctx.mem, 3, VIRTIO_BLK_T_OUT, 128, 0x3100, 5, 0, 0x4100);
        ctx.mem.write_bytes(0x3100, b"COW42").unwrap();
        ctx.mem.write_uint(0x1102, 2, 2).unwrap();
        ctx.mem.write_uint(0x1104 + 2, 2, 3).unwrap();
        wr(&mut bus, &mut ctx, 0x1000, 2, 0);
        assert_eq!(ctx.mem.read_uint(0x4100, 1).unwrap(), 0, "write status OK");
        assert_eq!(ctx.mem.read_uint(0x1202, 2).unwrap(), 2, "used.idx=2");

        // READ back sector 128 -> chain desc 6/7/8, avail idx=3 ring[2]=6.
        put_req(
            ctx.mem,
            6,
            VIRTIO_BLK_T_IN,
            128,
            0x3200,
            5,
            VIRTQ_DESC_F_WRITE,
            0x4200,
        );
        ctx.mem.write_uint(0x1102, 2, 3).unwrap();
        ctx.mem.write_uint(0x1104 + 4, 2, 6).unwrap();
        wr(&mut bus, &mut ctx, 0x1000, 2, 0);
        let mut buf = [0u8; 5];
        ctx.mem.read_bytes(0x3200, &mut buf).unwrap();
        assert_eq!(&buf, b"COW42", "qcow2 COW roundtrip through virtio");
        assert_eq!(ctx.mem.read_uint(0x4200, 1).unwrap(), 0);

        // GET_ID -> serial string.
        put_req(
            ctx.mem,
            9,
            VIRTIO_BLK_T_GET_ID,
            0,
            0x3300,
            20,
            VIRTQ_DESC_F_WRITE,
            0x4300,
        );
        ctx.mem.write_uint(0x1102, 2, 4).unwrap();
        ctx.mem.write_uint(0x1104 + 6, 2, 9).unwrap();
        wr(&mut bus, &mut ctx, 0x1000, 2, 0);
        let mut ser = [0u8; 13];
        ctx.mem.read_bytes(0x3300, &mut ser).unwrap();
        assert_eq!(&ser, b"RQEM-HDD-0001");
        assert_eq!(ctx.mem.read_uint(0x4300, 1).unwrap(), 0);

        // The COW-written cluster landed in the qcow2 file itself.
        drop(bus);
        let img = rqem_block::Qcow2Image::open(&path).unwrap();
        let mut b5 = [0u8; 5];
        img.read_at(65536, &mut b5).unwrap();
        assert_eq!(&b5, b"COW42");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn pci_class_revision_and_virtio_cap_list_status() {
        let mut bus = PciBus::new();
        // Host bridge 00:00.0: class 0x06_00_00, revision 0x02, Command 0x0000.
        assert_eq!(bus.config_read(0, 0, 0, 0x04, 2), 0x0000);
        assert_eq!(bus.config_read(0, 0, 0, 0x08, 1), 0x02);
        assert_eq!(bus.config_read(0, 0, 0, 0x09, 1), 0x00);
        assert_eq!(bus.config_read(0, 0, 0, 0x0A, 1), 0x00);
        assert_eq!(bus.config_read(0, 0, 0, 0x0B, 1), 0x06);

        let (_slirp, handle) = rqem_net::Slirp::new(rqem_net::DEFAULT_GUEST_MAC);
        let (dev, _) = bus
            .add_virtio_net(handle, rqem_net::DEFAULT_GUEST_MAC)
            .unwrap();
        // Status bit 4 (PCI_STATUS_CAP_LIST) must be set so Linux walks 0x34.
        assert_ne!(bus.config_read(0, dev, 0, 0x06, 2) & 0x10, 0);
        assert_eq!(bus.config_read(0, dev, 0, 0x34, 1), 0x40);
        assert_eq!(bus.config_read(0, dev, 0, 0x0B, 1), 0x02); // Network controller
        assert_eq!(bus.config_read(0, dev, 0, 0x40, 1), 0x09); // PCI_CAP_ID_VNDR
    }
}
