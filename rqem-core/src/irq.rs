//! Interrupt routing — the part of QEMU's `hw/intc/i8259.c` + `ioapic`
//! cross-connect that both the 8259 port handlers and the hypervisor backend
//! need: a pending/in-service/mask bitmap over IRQ lines 0..16 plus the
//! vector offsets programmed by ICW2.
//!
//! There is deliberately no single global lock (QEMU's BQL): the router is
//! owned by `Machine` and only touched by the vCPU thread or by device tick
//! callbacks running on that same thread.

#[derive(Debug, Clone)]
pub struct IrqRouter {
    pending: u16,
    in_service: u16,
    /// 1 = masked off. Reset state of an 8259 is "all masked".
    mask: u16,
    master_offset: u8,
    slave_offset: u8,
    last_acked: u8,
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
        }
    }
}

impl IrqRouter {
    pub fn raise(&mut self, irq: u8) {
        if irq < 16 {
            self.pending |= 1u16 << irq;
        }
    }

    pub fn lower(&mut self, irq: u8) {
        if irq < 16 {
            self.pending &= !(1u16 << irq);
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

    pub fn has_pending(&self) -> bool {
        self.pending & !self.mask & !self.in_service != 0
    }

    /// Acknowledge the highest-priority (lowest-numbered) deliverable IRQ:
    /// clears it from pending, marks it in-service, returns `(irq, vector)`.
    /// Priority here is simplified numeric order, not true 8259 rotate mode
    /// (v0.1; IRQ0/IRQ1 are the lines that matter for BIOS boot).
    pub fn acknowledge(&mut self) -> Option<(u8, u8)> {
        let deliverable = self.pending & !self.mask & !self.in_service;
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
}
