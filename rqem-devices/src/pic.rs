//! Dual 8259A PIC (master `0x20/0x21`, slave `0xA0/0xA1`) —
//! QEMU `hw/intc/i8259.c`, simplified.
//!
//! Implements the ICW1..ICW4 initialisation sequence, OCW1 (mask), OCW2
//! (EOI generic/specific) and OCW3 (IRR/ISR read select) state machines on
//! top of the shared [`IrqRouter`] in `rqem-core`. Rotation and fully-nested
//! mode subtleties are out of scope for v0.1 (BIOS-boot path).

use rqem_core::{BusCtx, IrqRouter, PioDevice};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChipState {
    /// Idle: data-port writes are OCW1.
    Idle,
    ExpectIcw2,
    ExpectIcw3,
    ExpectIcw4,
}

pub struct Pic8259Pair {
    master_state: ChipState,
    slave_state: ChipState,
    /// ICW3 of the master: bit with 1 = slave attached (IRQ2).
    master_icw3: u8,
    read_isr: bool,
}

impl Default for Pic8259Pair {
    fn default() -> Self {
        Self {
            master_state: ChipState::Idle,
            slave_state: ChipState::Idle,
            master_icw3: 0,
            read_isr: false,
        }
    }
}

impl Pic8259Pair {
    fn handle_data_write(
        state: &mut ChipState,
        is_master: bool,
        value: u8,
        irq: &mut IrqRouter,
        master_icw3: &mut u8,
    ) {
        match *state {
            ChipState::ExpectIcw2 => {
                if is_master {
                    irq.set_master_offset(value);
                } else {
                    irq.set_slave_offset(value);
                }
                // Both chips take an ICW3 next (master: slave mask,
                // slave: cascade identity), then ICW4 if ICW1 bit0 set it.
                *state = ChipState::ExpectIcw3;
            }
            ChipState::ExpectIcw3 => {
                *master_icw3 = value;
                *state = ChipState::ExpectIcw4;
            }
            ChipState::ExpectIcw4 => {
                *state = ChipState::Idle;
            }
            ChipState::Idle => {
                // OCW1: interrupt mask register.
                irq.set_mask_byte(if is_master { 0 } else { 8 }, value);
            }
        }
    }
}

impl PioDevice for Pic8259Pair {
    fn pio_read(&mut self, port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        match port {
            0x21 => _ctx.irq.mask_byte(0) as u64,
            0xA1 => _ctx.irq.mask_byte(8) as u64,
            0x20 => {
                if self.read_isr {
                    _ctx.irq.isr_byte(0) as u64
                } else {
                    _ctx.irq.irr_byte(0) as u64
                }
            }
            0xA0 => {
                if self.read_isr {
                    _ctx.irq.isr_byte(8) as u64
                } else {
                    _ctx.irq.irr_byte(8) as u64
                }
            }
            _ => 0xFF,
        }
    }

    fn pio_write(&mut self, port: u16, _size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let v = value as u8;
        let irq = &mut *_ctx.irq;
        match port {
            0x20 | 0xA0 => {
                let is_master = port == 0x20;
                let state = if is_master {
                    &mut self.master_state
                } else {
                    &mut self.slave_state
                };
                if v & 0x10 != 0 {
                    // ICW1.
                    let needs_icw4 = v & 0x01 != 0;
                    *state = if needs_icw4 {
                        ChipState::ExpectIcw2
                    } else {
                        ChipState::ExpectIcw3
                    };
                    if is_master {
                        self.master_icw3 = 0;
                    }
                } else if v & 0x08 != 0 {
                    // OCW3: select IRR/ISR for command-port reads.
                    self.read_isr = v & 0x02 != 0;
                } else {
                    // OCW2: EOI commands (0b001 = non-specific, 0b011 = specific,
                    // 0b101 / 0b111 = rotate + EOI).
                    match (v >> 5) & 0b111 {
                        0b001 | 0b101 => irq.eoi_generic(),
                        0b011 | 0b111 => {
                            // Specific EOI: low 3 bits = IRQ within chip.
                            let line = v & 0x07;
                            irq.eoi(if is_master { line } else { 8 + line });
                        }
                        _ => {}
                    }
                }
            }
            0x21 => {
                let mut icw3 = self.master_icw3;
                Self::handle_data_write(&mut self.master_state, true, v, irq, &mut icw3);
                self.master_icw3 = icw3;
            }
            0xA1 => {
                let mut icw3 = 0u8;
                Self::handle_data_write(&mut self.slave_state, false, v, irq, &mut icw3);
                // Slave ICW3 (cascade identity) is consumed but not stored.
            }
            _ => {}
        }
    }
}

/// Shared wrapper so master (`0x20..0x22`) and slave (`0xA0..0xA2`) ports
/// route to the same [`Pic8259Pair`] instance.
pub struct SharedPic(pub Arc<Mutex<Pic8259Pair>>);

impl PioDevice for SharedPic {
    fn pio_read(&mut self, port: u16, size: u8, ctx: &mut BusCtx<'_>) -> u64 {
        self.0.lock().unwrap().pio_read(port, size, ctx)
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u64, ctx: &mut BusCtx<'_>) {
        self.0.lock().unwrap().pio_write(port, size, value, ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icw_sequence_programs_vectors_and_mask() {
        let mut pic = Pic8259Pair::default();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        // Master ICW1 (needs ICW4), vector 0x08, ICW3=0x04 (slave on IRQ2), ICW4=0x01.
        pic.pio_write(0x20, 1, 0x11, &mut ctx);
        pic.pio_write(0x21, 1, 0x08, &mut ctx);
        pic.pio_write(0x21, 1, 0x04, &mut ctx);
        pic.pio_write(0x21, 1, 0x01, &mut ctx);
        // Unmask IRQ0 only.
        pic.pio_write(0x21, 1, 0xFE, &mut ctx);
        assert_eq!(pic.pio_read(0x21, 1, &mut ctx), 0xFE);
        assert_eq!(ctx.irq.mask_byte(0), 0xFE);
        ctx.irq.raise(0);
        assert_eq!(ctx.irq.acknowledge(), Some((0, 0x08)));
        // Generic EOI.
        pic.pio_write(0x20, 1, 0x20, &mut ctx);
        assert_eq!(ctx.irq.isr_byte(0), 0);
    }

    #[test]
    fn specific_eoi_clears_isr() {
        let mut pic = Pic8259Pair::default();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        ctx.irq.set_mask(0, false);
        ctx.irq.set_mask(10, false);

        ctx.irq.raise(0);
        assert_eq!(ctx.irq.acknowledge(), Some((0, 0x08)));
        assert_eq!(ctx.irq.isr_byte(0), 0x01);
        // Specific EOI (OCW2 0b011) for master IRQ0: 0x60 | 0.
        pic.pio_write(0x20, 1, 0x60, &mut ctx);
        assert_eq!(ctx.irq.isr_byte(0), 0);

        ctx.irq.raise(10);
        assert_eq!(ctx.irq.acknowledge(), Some((10, 0x72)));
        assert_eq!(ctx.irq.isr_byte(8), 0x04);
        // Rotate + Specific EOI (OCW2 0b111) for slave IRQ2 (line 10): 0xE0 | 2.
        pic.pio_write(0xA0, 1, 0xE2, &mut ctx);
        assert_eq!(ctx.irq.isr_byte(8), 0);
    }
}
