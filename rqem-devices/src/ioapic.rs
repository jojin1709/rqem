//! Intel 82093AA I/O APIC at `0xFEC00000`.
//!
//! Delegates register & redirection state to [`rqem_core::IoApicState`]
//! inside [`IrqRouter`] so device `raise`/`lower`, MMIO RTE programming,
//! and hypervisor interrupt injection/EOI stay synchronized without extra locks.

use rqem_core::{BusCtx, MmioDevice};

pub const IOAPIC_BASE: u64 = 0xFEC0_0000;

pub struct IoApic {
    debug: bool,
}

impl Default for IoApic {
    fn default() -> Self {
        Self::new()
    }
}

impl IoApic {
    pub fn new() -> Self {
        Self { debug: false }
    }

    pub fn set_debug(&mut self, debug: bool) {
        self.debug = debug;
    }
}

impl MmioDevice for IoApic {
    fn mmio_read(&mut self, gpa: u64, size: u8, ctx: &mut BusCtx<'_>) -> u64 {
        let off = gpa.wrapping_sub(IOAPIC_BASE);
        let dword = match off {
            0x00 => ctx.irq.ioapic.index as u32,
            0x10 => ctx.irq.ioapic.read_reg(ctx.irq.ioapic.index),
            _ => 0,
        };
        (dword as u64)
            & match size {
                1 => 0xFF,
                2 => 0xFFFF,
                4 => 0xFFFF_FFFF,
                _ => 0,
            }
    }

    fn mmio_write(&mut self, gpa: u64, size: u8, value: u64, ctx: &mut BusCtx<'_>) {
        // Intel 82093AA registers are 32-bit aligned; ignore unsupported sizes.
        if size != 4 && size != 1 && size != 2 {
            return;
        }
        let off = gpa.wrapping_sub(IOAPIC_BASE);
        match off {
            0x00 => ctx.irq.ioapic.index = value as u8,
            0x10 if size == 4 => {
                let reg = ctx.irq.ioapic.index;
                if self.debug {
                    eprintln!(
                        "[rqem-ioapic] write reg={reg:#04x} val={:#010x}",
                        value as u32
                    );
                }
                ctx.irq.ioapic.write_reg(reg, value as u32);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::IrqRouter;

    fn mk_ctx<'a>(irq: &'a mut IrqRouter, mem: &'a mut rqem_core::GuestMemory) -> BusCtx<'a> {
        BusCtx { irq, mem }
    }

    fn rd(a: &mut IoApic, ctx: &mut BusCtx, reg: u32) -> u64 {
        a.mmio_write(IOAPIC_BASE, 4, reg as u64, ctx);
        a.mmio_read(IOAPIC_BASE + 0x10, 4, ctx)
    }

    fn wr(a: &mut IoApic, ctx: &mut BusCtx, reg: u32, val: u32) {
        a.mmio_write(IOAPIC_BASE, 4, reg as u64, ctx);
        a.mmio_write(IOAPIC_BASE + 0x10, 4, val as u64, ctx);
    }

    #[test]
    fn ioapic_id_version_and_invalid_regs() {
        let mut apic = IoApic::new();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = mk_ctx(&mut irq, &mut mem);

        assert_eq!(rd(&mut apic, &mut ctx, 0x01), 0x0017_0020);
        assert_eq!(rd(&mut apic, &mut ctx, 0x00), 0);
        // IOAPICID bits 27:24 are writable.
        wr(&mut apic, &mut ctx, 0x00, 0x0200_0000);
        assert_eq!(rd(&mut apic, &mut ctx, 0x00), 0x0200_0000);
        // Version register is read-only.
        wr(&mut apic, &mut ctx, 0x01, 0x1234_5678);
        assert_eq!(rd(&mut apic, &mut ctx, 0x01), 0x0017_0020);
        // Out-of-range registers return 0 and ignore writes.
        wr(&mut apic, &mut ctx, 0x40, 0xDEAD_BEEF);
        assert_eq!(rd(&mut apic, &mut ctx, 0x40), 0);
        // Unsupported MMIO offset returns 0.
        assert_eq!(apic.mmio_read(IOAPIC_BASE + 0x20, 4, &mut ctx), 0);
    }

    #[test]
    fn ioapic_masked_and_edge_triggered_delivery() {
        let mut apic = IoApic::new();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = mk_ctx(&mut irq, &mut mem);

        // RTE4 starts masked; raising IRQ4 must not deliver via IOAPIC (and PIC is also masked).
        ctx.irq.raise(4);
        assert_eq!(ctx.irq.acknowledge(), None);

        // Unmask RTE4: edge-triggered, active-high, Fixed, vector 0x34, dest APIC ID 0.
        wr(&mut apic, &mut ctx, 0x18 + 1, 0x0000_0000);
        wr(&mut apic, &mut ctx, 0x18, 0x0000_0034);
        // Edge happened while masked, so re-assert rising edge:
        ctx.irq.lower(4);
        ctx.irq.raise(4);
        assert_eq!(ctx.irq.acknowledge(), Some((4, 0x34)));
        // Edge-triggered clears IRR on acknowledge and does not set Remote IRR.
        assert_eq!(rd(&mut apic, &mut ctx, 0x18) & (1 << 14), 0);
        assert_eq!(ctx.irq.acknowledge(), None);
    }

    #[test]
    fn ioapic_level_triggered_remote_irr_eoi_and_polarity() {
        let mut apic = IoApic::new();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = mk_ctx(&mut irq, &mut mem);

        // RTE10: level-triggered (bit 15), active-high (bit 13 = 0), unmasked, vector 0x4A.
        wr(&mut apic, &mut ctx, 0x10 + 10 * 2 + 1, 0x0000_0000);
        wr(&mut apic, &mut ctx, 0x10 + 10 * 2, 0x0000_804A);

        ctx.irq.raise(10);
        assert_eq!(ctx.irq.acknowledge(), Some((10, 0x4A)));
        // Remote IRR (bit 14) must now be set, blocking duplicate delivery before EOI.
        assert_ne!(rd(&mut apic, &mut ctx, 0x10 + 10 * 2) & (1 << 14), 0);
        assert_eq!(ctx.irq.acknowledge(), None);

        // Guest lowers line before EOI -> EOI clears Remote IRR and does not re-trigger.
        ctx.irq.lower(10);
        ctx.irq.eoi_vector(0x4A);
        assert_eq!(rd(&mut apic, &mut ctx, 0x10 + 10 * 2) & (1 << 14), 0);
        assert_eq!(ctx.irq.acknowledge(), None);

        // If line stays high across EOI, EOI re-triggers level-triggered interrupt!
        ctx.irq.raise(10);
        assert_eq!(ctx.irq.acknowledge(), Some((10, 0x4A)));
        ctx.irq.eoi_vector(0x4A);
        assert_eq!(ctx.irq.acknowledge(), Some((10, 0x4A)));
        ctx.irq.lower(10);
        ctx.irq.eoi_vector(0x4A);

        // Non-zero destination (APIC ID 1, absent on single-vCPU) does not deliver.
        wr(&mut apic, &mut ctx, 0x10 + 10 * 2 + 1, 0x0100_0000);
        ctx.irq.raise(10);
        assert_eq!(ctx.irq.acknowledge(), None);
        ctx.irq.lower(10);

        // Active-low polarity (bit 13): delivers when line is low, quiet when line is high.
        wr(&mut apic, &mut ctx, 0x10 + 10 * 2 + 1, 0x0000_0000);
        wr(&mut apic, &mut ctx, 0x10 + 10 * 2, 0x0000_A04A);
        assert_eq!(ctx.irq.acknowledge(), Some((10, 0x4A)));
        ctx.irq.raise(10);
        ctx.irq.eoi_vector(0x4A);
        assert_eq!(ctx.irq.acknowledge(), None);
    }

    #[test]
    fn ioapic_overrides_pic_without_duplicate_delivery() {
        let mut apic = IoApic::new();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = mk_ctx(&mut irq, &mut mem);

        // Unmask IRQ0 on PIC and also unmask GSI 2 (IRQ0 ISO) on IOAPIC.
        ctx.irq.set_mask(0, false);
        wr(&mut apic, &mut ctx, 0x10 + 2 * 2, 0x0000_0030);
        ctx.irq.raise(0);

        // Must deliver ONLY via IOAPIC (GSI 2, vector 0x30), never also via PIC (IRQ0, 0x08).
        assert_eq!(ctx.irq.acknowledge(), Some((2, 0x30)));
        assert_eq!(ctx.irq.acknowledge(), None);
    }
}
