//! Interrupt routing — the part of QEMU's `hw/intc/i8259.c` + `ioapic`
//! cross-connect that both the 8259 port handlers and the hypervisor backend
//! need: a pending/in-service/mask bitmap over IRQ lines 0..16 plus the
//! vector offsets programmed by ICW2.
//!
//! There is deliberately no single global lock (QEMU's BQL): the router is
//! owned by `Machine` and only touched by the vCPU thread or by device tick
//! callbacks running on that same thread.

use std::collections::VecDeque;

pub const IOAPIC_NUM_PINS: usize = 24;
const MAX_MSI_QUEUE: usize = 64;

/// Intel 82093AA IOAPIC state integrated with [`IrqRouter`].
#[derive(Debug, Clone)]
pub struct IoApicState {
    pub id: u8,
    pub index: u8,
    rte_lo: [u32; IOAPIC_NUM_PINS],
    rte_hi: [u32; IOAPIC_NUM_PINS],
    /// Current electrical pin level (true = high, false = low).
    pin_high: u32,
    /// Edge-triggered pending latch (or level-triggered active request).
    irr: u32,
    /// Edge-triggered transitions observed while masked; replayed on unmask.
    missed_edge: u32,
}

impl Default for IoApicState {
    fn default() -> Self {
        Self::new()
    }
}

impl IoApicState {
    pub fn new() -> Self {
        Self {
            id: 0,
            index: 0,
            rte_lo: [1 << 16; IOAPIC_NUM_PINS], // all masked at reset
            rte_hi: [0; IOAPIC_NUM_PINS],
            pin_high: 0,
            irr: 0,
            missed_edge: 0,
        }
    }

    pub fn read_reg(&self, reg: u8) -> u32 {
        match reg {
            0x00 => (self.id as u32 & 0x0F) << 24,
            0x01 => ((IOAPIC_NUM_PINS as u32 - 1) << 16) | 0x20, // 0x0017_0020
            0x02 => (self.id as u32 & 0x0F) << 24,
            0x10..=0x3F => {
                let i = ((reg - 0x10) / 2) as usize;
                if i >= IOAPIC_NUM_PINS {
                    return 0;
                }
                if (reg - 0x10).is_multiple_of(2) {
                    self.rte_lo[i]
                } else {
                    self.rte_hi[i]
                }
            }
            _ => 0,
        }
    }

    pub fn write_reg(&mut self, reg: u8, value: u32) {
        match reg {
            0x00 => {
                self.id = ((value >> 24) & 0x0F) as u8;
            }
            0x10..=0x3F => {
                let i = ((reg - 0x10) / 2) as usize;
                if i >= IOAPIC_NUM_PINS {
                    return;
                }
                if (reg - 0x10).is_multiple_of(2) {
                    // Bits 12 (Delivery Status) and 14 (Remote IRR) are read-only.
                    let ro_mask = (1 << 12) | (1 << 14);
                    let mut new_lo = (value & !ro_mask) | (self.rte_lo[i] & ro_mask);
                    // Switching to edge-triggered clears Remote IRR.
                    if new_lo & (1 << 15) == 0 {
                        new_lo &= !(1 << 14);
                    }
                    self.rte_lo[i] = new_lo;
                    // If unmasked and level-triggered and pin is currently active, latch IRR.
                    // If unmasked and edge-triggered with a missed edge while masked, replay IRR.
                    let masked = new_lo & (1 << 16) != 0;
                    let level_trig = new_lo & (1 << 15) != 0;
                    if !masked && level_trig && self.is_pin_active(i) {
                        self.irr |= 1u32 << i;
                    } else if !masked && !level_trig && (self.missed_edge & (1u32 << i)) != 0 {
                        self.missed_edge &= !(1u32 << i);
                        self.irr |= 1u32 << i;
                    }
                } else {
                    self.rte_hi[i] = value & 0xFF00_0000;
                }
            }
            _ => {}
        }
    }

    fn is_pin_active(&self, gsi: usize) -> bool {
        let high = (self.pin_high & (1u32 << gsi)) != 0;
        let active_low = (self.rte_lo[gsi] & (1 << 13)) != 0;
        if active_low {
            !high
        } else {
            high
        }
    }

    pub fn is_masked(&self, gsi: usize) -> bool {
        gsi >= IOAPIC_NUM_PINS || (self.rte_lo[gsi] & (1 << 16)) != 0
    }

    pub fn set_pin_level(&mut self, gsi: u8, high: bool) {
        let i = gsi as usize;
        if i >= IOAPIC_NUM_PINS {
            return;
        }
        let prev_active = self.is_pin_active(i);
        if high {
            self.pin_high |= 1u32 << i;
        } else {
            self.pin_high &= !(1u32 << i);
        }
        let now_active = self.is_pin_active(i);
        let level_trig = (self.rte_lo[i] & (1 << 15)) != 0;
        if level_trig {
            if now_active {
                self.irr |= 1u32 << i;
            } else {
                self.irr &= !(1u32 << i);
            }
        } else if !prev_active && now_active {
            // Rising/active edge latches IRR (or records missed_edge if masked).
            if self.is_masked(i) {
                self.missed_edge |= 1u32 << i;
            } else {
                self.irr |= 1u32 << i;
            }
        }
    }

    fn is_deliverable(&self, gsi: usize) -> bool {
        if gsi >= IOAPIC_NUM_PINS {
            return false;
        }
        let lo = self.rte_lo[gsi];
        let masked = lo & (1 << 16) != 0;
        let remote_irr = lo & (1 << 14) != 0;
        let level_trig = lo & (1 << 15) != 0;
        let delivery_mode = (lo >> 8) & 0x7;
        let dest = (self.rte_hi[gsi] >> 24) as u8;
        // Single-vCPU LAPIC ID 0 (or broadcast 0xFF); Fixed (0) or LowestPriority (1).
        let dest_ok = dest == 0 || dest == 0xFF;
        let mode_ok = delivery_mode == 0 || delivery_mode == 1;
        let vector_ok = (lo & 0xFF) >= 0x10;
        let pending = (self.irr & (1u32 << gsi)) != 0 || (level_trig && self.is_pin_active(gsi));
        !masked && !remote_irr && dest_ok && mode_ok && vector_ok && pending
    }

    pub fn has_pending(&self) -> bool {
        (0..IOAPIC_NUM_PINS).any(|gsi| self.is_deliverable(gsi))
    }

    pub fn acknowledge(&mut self) -> Option<(u8, u8)> {
        let gsi = (0..IOAPIC_NUM_PINS).find(|&i| self.is_deliverable(i))?;
        let lo = self.rte_lo[gsi];
        let vector = (lo & 0xFF) as u8;
        let level_trig = lo & (1 << 15) != 0;
        self.irr &= !(1u32 << gsi);
        if level_trig {
            self.rte_lo[gsi] |= 1 << 14; // Remote IRR
        }
        Some((gsi as u8, vector))
    }

    pub fn eoi_vector(&mut self, vector: u8) {
        for gsi in 0..IOAPIC_NUM_PINS {
            let lo = self.rte_lo[gsi];
            if (lo & 0xFF) as u8 == vector && (lo & (1 << 14)) != 0 {
                self.rte_lo[gsi] &= !(1 << 14);
                if (lo & (1 << 15)) != 0 && self.is_pin_active(gsi) {
                    self.irr |= 1u32 << gsi;
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct IrqRouter {
    pending: u16,
    in_service: u16,
    /// 1 = masked off. Reset state of an 8259 is "all masked".
    mask: u16,
    master_offset: u8,
    slave_offset: u8,
    last_acked: u8,
    pub ioapic: IoApicState,
    msi_pending: VecDeque<u8>,
}

impl Default for IrqRouter {
    fn default() -> Self {
        Self {
            pending: 0,
            in_service: 0,
            mask: 0xFFFF,
            master_offset: 0x08,
            slave_offset: 0x70,
            last_acked: 15,
            ioapic: IoApicState::new(),
            msi_pending: VecDeque::new(),
        }
    }
}

impl IrqRouter {
    fn isa_irq_to_gsi(irq: u8) -> u8 {
        if irq == 0 {
            2 // MADT Interrupt Source Override: IRQ0 -> GSI 2
        } else {
            irq
        }
    }

    pub fn raise(&mut self, irq: u8) {
        if irq < 16 {
            self.pending |= 1u16 << irq;
            let gsi = Self::isa_irq_to_gsi(irq);
            self.ioapic.set_pin_level(gsi, true);
        }
    }

    pub fn lower(&mut self, irq: u8) {
        if irq < 16 {
            self.pending &= !(1u16 << irq);
            let gsi = Self::isa_irq_to_gsi(irq);
            self.ioapic.set_pin_level(gsi, false);
        }
    }

    /// Drive a raw IOAPIC GSI (`0..24`) directly without touching the 8259 PIC.
    pub fn raise_gsi(&mut self, gsi: u8) {
        self.ioapic.set_pin_level(gsi, true);
    }

    pub fn lower_gsi(&mut self, gsi: u8) {
        self.ioapic.set_pin_level(gsi, false);
    }

    /// Queue an edge-triggered MSI/MSI-X interrupt vector (`0x10..=0xFF`).
    /// Drops invalid vectors (`< 0x10`) or vectors beyond the bounded queue cap.
    pub fn raise_msi(&mut self, vector: u8) {
        if vector >= 0x10 && self.msi_pending.len() < MAX_MSI_QUEUE {
            self.msi_pending.push_back(vector);
        }
    }

    pub fn set_mask(&mut self, irq: u8, masked: bool) {
        if irq < 16 {
            if masked {
                self.mask |= 1u16 << irq;
            } else {
                self.mask &= !(1u16 << irq);
            }
        }
    }

    /// Write a whole IMR byte (OCW1) for lines `base..base+8`.
    pub fn set_mask_byte(&mut self, base: u8, value: u8) {
        for i in 0..8u8 {
            self.set_mask(base + i, value & (1u8 << i) != 0);
        }
    }

    pub fn mask_byte(&self, base: u8) -> u8 {
        let mut v = 0u8;
        for i in 0..8u8 {
            if self.mask & (1u16 << (base + i)) != 0 {
                v |= 1u8 << i;
            }
        }
        v
    }

    pub fn irr_byte(&self, base: u8) -> u8 {
        ((self.pending >> base) & 0xFF) as u8
    }

    pub fn isr_byte(&self, base: u8) -> u8 {
        ((self.in_service >> base) & 0xFF) as u8
    }

    pub fn set_master_offset(&mut self, offset: u8) {
        self.master_offset = offset;
    }

    pub fn set_slave_offset(&mut self, offset: u8) {
        self.slave_offset = offset;
    }

    pub fn vector_of(&self, irq: u8) -> u8 {
        if irq < 8 {
            self.master_offset.wrapping_add(irq)
        } else {
            self.slave_offset.wrapping_add(irq - 8)
        }
    }

    pub fn irq_of_vector(&self, vector: u8) -> Option<u8> {
        (0..16u8).find(|&irq| self.vector_of(irq) == vector)
    }

    fn pic_deliverable_mask(&self) -> u16 {
        let mut suppressed = 0u16;
        for irq in 0..16u8 {
            let gsi = Self::isa_irq_to_gsi(irq) as usize;
            if !self.ioapic.is_masked(gsi) {
                suppressed |= 1u16 << irq;
            }
        }
        self.pending & !self.mask & !self.in_service & !suppressed
    }

    pub fn has_pending(&self) -> bool {
        !self.msi_pending.is_empty()
            || self.ioapic.has_pending()
            || self.pic_deliverable_mask() != 0
    }

    /// Acknowledge the next deliverable interrupt (MSI first, then IOAPIC if unmasked, else 8259 PIC).
    pub fn acknowledge(&mut self) -> Option<(u8, u8)> {
        if let Some(vec) = self.msi_pending.pop_front() {
            return Some((0xFF, vec));
        }
        if let Some((gsi, vec)) = self.ioapic.acknowledge() {
            return Some((gsi, vec));
        }
        let deliverable = self.pic_deliverable_mask();
        if deliverable == 0 {
            return None;
        }
        // Rotate past `last_acked` so a high-rate timer (IRQ0) cannot starve
        // UART (IRQ4) or PCI devices under host sleep jitter.
        let start = (self.last_acked + 1) % 16;
        let irq = (0..16u8)
            .map(|offset| (start + offset) % 16)
            .find(|&line| deliverable & (1u16 << line) != 0)?;
        self.last_acked = irq;
        self.pending &= !(1u16 << irq);
        self.in_service |= 1u16 << irq;
        Some((irq, self.vector_of(irq)))
    }

    /// Specific EOI for one IRQ line (OCW2 `010`).
    pub fn eoi(&mut self, irq: u8) {
        if irq < 16 {
            self.in_service &= !(1u16 << irq);
        }
    }

    /// Generic EOI (OCW2 `001`): clear the highest-priority in-service IRQ.
    pub fn eoi_generic(&mut self) {
        if self.in_service != 0 {
            let irq = self.in_service.trailing_zeros() as u8;
            self.in_service &= !(1u16 << irq);
        }
    }

    pub fn eoi_vector(&mut self, vector: u8) {
        self.ioapic.eoi_vector(vector);
        if let Some(irq) = self.irq_of_vector(vector) {
            self.eoi(irq);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_respects_mask_and_reports_vector() {
        let mut r = IrqRouter::default();
        r.raise(0);
        assert!(r.acknowledge().is_none(), "IRQ0 starts masked");
        r.set_mask(0, false);
        assert_eq!(r.acknowledge(), Some((0, 0x08)));
        assert!(r.acknowledge().is_none(), "already in service");
        r.eoi_generic();
        r.raise(0);
        assert_eq!(r.acknowledge(), Some((0, 0x08)));
    }

    #[test]
    fn slave_vectors() {
        let mut r = IrqRouter::default();
        r.set_slave_offset(0x70);
        assert_eq!(r.vector_of(8), 0x70);
        assert_eq!(r.vector_of(15), 0x77);
        assert_eq!(r.irq_of_vector(0x77), Some(15));
    }

    #[test]
    fn msi_queue_validates_and_bounds_vectors() {
        let mut r = IrqRouter::default();
        // Vectors < 0x10 are reserved CPU exceptions and ignored.
        r.raise_msi(0x0F);
        assert!(!r.has_pending());
        assert_eq!(r.acknowledge(), None);

        // Valid MSI vectors deliver FIFO with source marker 0xFF.
        r.raise_msi(0x41);
        r.raise_msi(0x42);
        assert!(r.has_pending());
        assert_eq!(r.acknowledge(), Some((0xFF, 0x41)));
        assert_eq!(r.acknowledge(), Some((0xFF, 0x42)));
        assert_eq!(r.acknowledge(), None);

        // Queue stays bounded at MAX_MSI_QUEUE.
        for i in 0..100u8 {
            r.raise_msi(0x50u8.wrapping_add(i));
        }
        let mut count = 0;
        while r.acknowledge().is_some() {
            count += 1;
        }
        assert_eq!(count, MAX_MSI_QUEUE);
    }
}
