//! 16550A UART (COM1 at `0x3F8`), modelled on QEMU `hw/char/serial.c`.
//!
//! Behaviour notes for v0.1:
//! - THR writes go straight to the output writer (stdout by default in the
//!   CLI) — QEMU does the same through its chardev backend, minus threads
//!   and locks beyond the writer's own.
//! - Input is a shared queue ([`Serial16550::input_handle`]) so a host stdin
//!   thread can feed bytes without touching the vCPU thread's device.
//! - IIR reads report "no interrupt" (`0x01`) or receiver-data-available
//!   (`0x04`); interrupt generation itself is wired through the IRQ router
//!   only for THR-empty/RX when IER enables it — BIOS polling works either
//!   way, which is what the v0.1 milestone needs.

use rqem_core::{BusCtx, PioDevice};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::{Arc, Mutex};

pub type InputQueue = Arc<Mutex<VecDeque<u8>>>;

pub struct Serial16550 {
    ier: u8,
    iir_fcr: u8,
    lcr: u8,
    mcr: u8,
    msr: u8,
    scr: u8,
    divisor: u16,
    /// Set when THR has been drained (instantly, in our model) while the
    /// THR-empty interrupt is enabled; cleared when IIR is read.
    thr_empty_pending: bool,
    input: InputQueue,
    output: Box<dyn Write + Send>,
}

impl Serial16550 {
    pub fn new(output: Box<dyn Write + Send>) -> Self {
        Self {
            ier: 0,
            iir_fcr: 0,
            lcr: 0,
            mcr: 0,
            msr: 0xB0, // CTS | DSR | CD asserted (no modem attached)
            scr: 0,
            divisor: 1,
            thr_empty_pending: false,
            input: Arc::new(Mutex::new(VecDeque::new())),
            output,
        }
    }

    /// Handle for host-side input producers (CLI stdin pump).
    pub fn input_handle(&self) -> InputQueue {
        Arc::clone(&self.input)
    }

    pub fn push_input(&self, bytes: &[u8]) {
        let mut q = self.input.lock().unwrap();
        q.extend(bytes.iter().copied());
    }

    fn dlab(&self) -> bool {
        self.lcr & 0x80 != 0
    }

    fn lsr(&self) -> u8 {
        // THRE | TEMT always set (instant drain), DR if input pending.
        let mut v = 0x60u8;
        if !self.input.lock().unwrap().is_empty() {
            v |= 0x01;
        }
        v
    }
}

impl PioDevice for Serial16550 {
    fn pio_read(&mut self, _port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let off = _port & 7;
        let v: u8 = match off {
            0 => {
                if self.dlab() {
                    (self.divisor & 0xFF) as u8
                } else {
                    self.input.lock().unwrap().pop_front().unwrap_or(0)
                }
            }
            1 => {
                if self.dlab() {
                    (self.divisor >> 8) as u8
                } else {
                    self.ier
                }
            }
            2 => {
                // IIR priority: RX data (0x04) > THR empty (0x02) > none (0x01).
                // FIFO-enable bits (0xC0) reflect FCR writes; 16550A reports
                // 16-byte FIFOs, which is what Linux's probe looks for.
                let base = if self.iir_fcr & 0x01 != 0 { 0xC0 } else { 0x00 };
                let has_rx = !self.input.lock().unwrap().is_empty();
                if has_rx && self.ier & 0x01 != 0 {
                    base | 0x04
                } else if self.thr_empty_pending && self.ier & 0x02 != 0 {
                    self.thr_empty_pending = false;
                    base | 0x02
                } else if has_rx {
                    base | 0x04
                } else {
                    base | 0x01
                }
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => self.lsr(),
            6 => self.msr,
            _ => self.scr,
        };
        v as u64
    }

    fn pio_write(&mut self, _port: u16, _size: u8, value: u64, ctx: &mut BusCtx<'_>) {
        let off = _port & 7;
        let v = value as u8;
        match off {
            0 => {
                if self.dlab() {
                    self.divisor = (self.divisor & 0xFF00) | v as u16;
                } else if self.mcr & 0x10 != 0 {
                    // Internal loopback (MCR bit4): THR -> RX queue.
                    self.input.lock().unwrap().push_back(v);
                    if self.ier & 0x01 != 0 {
                        ctx.irq.raise(4);
                    }
                } else {
                    let _ = self.output.write_all(&[v]);
                    let _ = self.output.flush();
                    if self.ier & 0x02 != 0 {
                        self.thr_empty_pending = true;
                        ctx.irq.raise(4);
                    }
                }
            }
            1 => {
                if self.dlab() {
                    self.divisor = (self.divisor & 0x00FF) | ((v as u16) << 8);
                } else {
                    self.ier = v;
                    // Enabling RX interrupts with data already queued must
                    // assert IRQ4 immediately (Linux serial core relies on
                    // the IIR poll too, but be prompt).
                    if v & 0x01 != 0 && !self.input.lock().unwrap().is_empty() {
                        ctx.irq.raise(4);
                    }
                    if v & 0x02 != 0 {
                        self.thr_empty_pending = true;
                        ctx.irq.raise(4);
                    }
                }
            }
            2 => {
                // FCR: bit0 FIFO enable, bit1 RX FIFO clear, bit2 TX clear.
                self.iir_fcr = v;
                if v & 0x02 != 0 {
                    self.input.lock().unwrap().clear();
                }
            }
            3 => self.lcr = v,
            4 => self.mcr = v,
            6 => {} // MSR is read-only
            7 => self.scr = v,
            _ => {}
        }
    }

    fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        // Host stdin arrives asynchronously; surface RX-ready as IRQ4 here
        // (the backend loop ticks devices between exits / on watchdog
        // cancels, so latency is bounded by the 10 ms watchdog cadence).
        if (self.ier & 0x01 != 0 && !self.input.lock().unwrap().is_empty())
            || (self.ier & 0x02 != 0 && self.thr_empty_pending)
        {
            ctx.irq.raise(4);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::IrqRouter;
    use std::sync::Arc as StdArc;

    #[derive(Default)]
    struct Sink(StdArc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn thr_writes_and_rbr_reads() {
        let sink = Sink::default();
        let captured = sink.0.clone();
        let mut uart = Serial16550::new(Box::new(sink));
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };

        uart.pio_write(0x3F8, 1, b'H' as u64, &mut ctx);
        uart.pio_write(0x3FB, 1, 0x80, &mut ctx); // LCR: DLAB=1
        uart.pio_write(0x3F8, 1, 0x01, &mut ctx); // divisor lo
        assert_eq!(uart.pio_read(0x3F8, 1, &mut ctx), 1);
        uart.pio_write(0x3FB, 1, 0x03, &mut ctx); // DLAB=0, 8n1
        assert_eq!(captured.lock().unwrap().as_slice(), b"H");

        uart.push_input(b"x");
        assert_ne!(uart.pio_read(0x3FD, 1, &mut ctx) & 0x01, 0, "LSR DR set");
        assert_eq!(uart.pio_read(0x3F8, 1, &mut ctx), b'x' as u64);
    }

    #[test]
    fn rx_interrupt_and_loopback() {
        let sink = Sink::default();
        let mut uart = Serial16550::new(Box::new(sink));
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };

        // Enable RX interrupt (IER bit0), push input, tick raises IRQ4.
        uart.pio_write(0x3F9, 1, 0x01, &mut ctx);
        uart.push_input(b"k");
        uart.tick(&mut ctx);
        assert_eq!(
            ctx.irq.acknowledge(),
            None,
            "IRQ4 masked by default router mask"
        );
        ctx.irq.set_mask(4, false);
        uart.tick(&mut ctx);
        assert_eq!(ctx.irq.acknowledge(), Some((4, 0x0C)));

        // Loopback: THR byte comes back as RX.
        uart.pio_write(0x3FC, 1, 0x10, &mut ctx); // MCR loopback
        uart.pio_write(0x3F8, 1, b'Q' as u64, &mut ctx);
        assert_eq!(uart.pio_read(0x3F8, 1, &mut ctx), b'k' as u64); // queued first
        assert_eq!(uart.pio_read(0x3F8, 1, &mut ctx), b'Q' as u64);
    }

    #[test]
    fn thri_raises_irq4_and_iir_read_clears_it() {
        let sink = Sink::default();
        let mut uart = Serial16550::new(Box::new(sink));
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        ctx.irq.set_mask(4, false);

        // Enabling THRI (IER bit1) must raise IRQ4 so 8250 IRQ probing succeeds.
        uart.pio_write(0x3F9, 1, 0x02, &mut ctx);
        assert_eq!(ctx.irq.acknowledge(), Some((4, 0x0C)));
        ctx.irq.eoi(4);

        // Reading IIR reports THRI (0x02) and clears thr_empty_pending.
        assert_eq!(uart.pio_read(0x3FA, 1, &mut ctx) & 0x0F, 0x02);
        uart.tick(&mut ctx);
        assert_eq!(ctx.irq.acknowledge(), None);
    }
}
