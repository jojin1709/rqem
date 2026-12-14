//! Intel I/O APIC at `0xFEC00000` — QEMU `hw/intc/ioapic.c` (subset).
//!
//! Linux probes the IOAPIC early (`IOAPIC[0]: id 0`, version) and programs
//! redirection entries during IRQ setup. With the WHPX in-kernel LAPIC
//! (xAPIC emulation) routing is done by the hypervisor; this device only
//! needs to *answer register reads correctly* (ID=0, version 0x20, 24
//! redirection entries, masked by default) and store RTE writes.
//! Interrupt delivery from IOAPIC pins into the hypervisor is future work
//! (v0.1 devices raise through the 8259 PIC path).

use rqem_core::{BusCtx, MmioDevice};

pub const IOAPIC_BASE: u64 = 0xFEC0_0000;
const MAX_REDIR: usize = 24;

pub struct IoApic {
    /// Indirect register index latched via IOWIN offset 0x00 writes.
    index: u8,
    /// Redirection table entries (lo dword: vector/dest/mask..., hi: dest).
    rte_lo: [u32; MAX_REDIR],
    rte_hi: [u32; MAX_REDIR],
}

impl Default for IoApic {
    fn default() -> Self {
        Self::new()
    }
}

impl IoApic {
    pub fn new() -> Self {
        let mut s = Self {
            index: 0,
            rte_lo: [0; MAX_REDIR],
            rte_hi: [0; MAX_REDIR],
        };
        for v in s.rte_lo.iter_mut() {
            *v = 1 << 16; // masked at reset
        }
        s
    }

    fn read_reg(&self, reg: u8) -> u32 {
        match reg {
            0x00 => 0x0000_0000, // IOAPICID: id 0 at bits 27:24
            0x01 => 0x0017_0020, // IOAPICVER: version 0x20, maxredir 0x17
            0x02 => 0x0100_0000, // IOAPICARB: arbitration id 0
            0x10..=0x3F => {
                let i = ((reg - 0x10) / 2) as usize;
                if i >= MAX_REDIR {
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

    fn write_reg(&mut self, reg: u8, value: u32) {
        if (0x10..=0x3F).contains(&reg) {
            let i = ((reg - 0x10) / 2) as usize;
            if i < MAX_REDIR {
                if (reg - 0x10).is_multiple_of(2) {
                    self.rte_lo[i] = value;
                } else {
                    self.rte_hi[i] = value;
                }
            }
        }
        // ID/VER/ARB writes: only ID is writable on real hw (bits 27:24);
        // we keep id 0 always — storing is unnecessary for v0.1 behaviour.
    }
}

impl MmioDevice for IoApic {
    fn mmio_read(&mut self, gpa: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let off = (gpa - IOAPIC_BASE) as u32;
        let dword = match off {
            0x00 => self.index as u32,
            0x10 => self.read_reg(self.index),
            _ => 0,
        };
        (dword as u64)
            & match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            }
    }

    fn mmio_write(&mut self, gpa: u64, size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let off = (gpa - IOAPIC_BASE) as u32;
        match off {
            0x00 => self.index = value as u8,
            0x10 => {
                let reg = self.index;
                self.write_reg(reg, value as u32);
            }
            _ => {
                let _ = size;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::IrqRouter;

    #[test]
    fn ioapic_id_and_version() {
        let mut apic = IoApic::new();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        let rd = |a: &mut IoApic, ctx: &mut BusCtx, reg: u32| -> u64 {
            a.mmio_write(IOAPIC_BASE, 4, reg as u64, ctx);
            a.mmio_read(IOAPIC_BASE + 0x10, 4, ctx)
        };
        assert_eq!(rd(&mut apic, &mut ctx, 0x01), 0x0017_0020);
        assert_eq!(rd(&mut apic, &mut ctx, 0x00), 0);
        // RTE0 masked by default; write unmask + vector 0x41 reads back.
        assert_eq!(rd(&mut apic, &mut ctx, 0x10), 1 << 16);
        apic.mmio_write(IOAPIC_BASE, 4, 0x10, &mut ctx);
        apic.mmio_write(IOAPIC_BASE + 0x10, 4, 0x41, &mut ctx);
        assert_eq!(rd(&mut apic, &mut ctx, 0x10), 0x41);
    }
}
