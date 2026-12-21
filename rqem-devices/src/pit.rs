//! Intel 8254 PIT channels 0 and 2 + port `0x61` speaker gate.
//!
//! QEMU reference: `hw/timer/i8254.c`. Channel 0 is the system timer
//! (IRQ0). Channel 2 is the "calibration" channel Linux uses for TSC/LAPIC
//! timer calibration: software sets the count, opens gate 2 via port
//! `0x61` bit 0, and polls the OUT2 pin on port `0x61` bit 5 until the
//! count expires. The two halves share state ([`PitState`]) because the
//! gate freezes/thaws channel 2's counter.
//!
//! Counting is modelled against the host clock rather than per-exit
//! decrements (QEMU does the same with `qemu_clock_get_ns`): counter reads
//! return the live remaining count, IRQ0 deadlines fire from `tick`.

use rqem_core::{BusCtx, PioDevice};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PIT_CLOCK_HZ: f64 = 1_193_182.0;

#[derive(Clone)]
struct Chan {
    count: u16,
    deadline: Option<Instant>,
    loaded_at: Option<Instant>,
    access: u8,
    mode: u8,
    read_hi: bool,
    write_hi: bool,
    pending_lo: u8,
    /// Elapsed ticks captured while channel 2's gate is closed.
    frozen_elapsed: f64,
}

impl Default for Chan {
    fn default() -> Self {
        Self {
            count: 0,
            deadline: None,
            loaded_at: None,
            access: 3,
            mode: 0,
            read_hi: false,
            write_hi: false,
            pending_lo: 0,
            frozen_elapsed: 0.0,
        }
    }
}

struct PitState {
    ch0: Chan,
    ch2: Chan,
    gate2: bool,
    data2: bool,
}

impl PitState {
    fn chan(&mut self, idx: usize) -> &mut Chan {
        match idx {
            0 => &mut self.ch0,
            _ => &mut self.ch2,
        }
    }

    fn elapsed_ticks(&self, idx: usize) -> f64 {
        let c = if idx == 0 { &self.ch0 } else { &self.ch2 };
        if idx == 2 && !self.gate2 {
            return c.frozen_elapsed;
        }
        match c.loaded_at {
            Some(t) => t.elapsed().as_secs_f64() * PIT_CLOCK_HZ,
            None => 0.0,
        }
    }

    fn current_count(&self, idx: usize) -> u16 {
        let c = if idx == 0 { &self.ch0 } else { &self.ch2 };
        let n = if c.count == 0 {
            65536.0
        } else {
            c.count as f64
        };
        let elapsed = self.elapsed_ticks(idx);
        let remaining = if c.mode == 2 || c.mode == 3 {
            n - (elapsed % n)
        } else {
            (n - elapsed).max(0.0)
        };
        remaining.min(65535.0) as u16
    }

    fn load(&mut self, idx: usize, value: u16) {
        let now = Instant::now();
        let c = self.chan(idx);
        c.count = value;
        c.loaded_at = Some(now);
        c.frozen_elapsed = 0.0;
        let n = if value == 0 { 65536 } else { value as u64 };
        let period = Duration::from_secs_f64(n as f64 / PIT_CLOCK_HZ);
        c.deadline = match c.mode {
            2 | 3 => Some(now + period),
            _ => None,
        };
    }

    /// OUT2 pin (port 0x61 bit 5). Mode 0: goes high when the count
    /// reaches zero. Mode 2/3: high during the terminal count window.
    fn ch2_out(&self) -> bool {
        let c = &self.ch2;
        if c.loaded_at.is_none() && c.frozen_elapsed == 0.0 {
            return false;
        }
        let n = if c.count == 0 {
            65536.0
        } else {
            c.count as f64
        };
        let elapsed = self.elapsed_ticks(2);
        match c.mode {
            0 => elapsed >= n,
            2 | 3 => {
                let rem = n - (elapsed % n);
                rem <= 1.0
            }
            _ => false,
        }
    }

    fn set_gate2(&mut self, open: bool) {
        if open && !self.gate2 {
            // Resume: rebase loaded_at so elapsed continues from freeze point.
            if let Some(t) = self.ch2.loaded_at {
                let frozen = self.ch2.frozen_elapsed;
                self.ch2.loaded_at = Some(t + Duration::from_secs_f64(frozen / PIT_CLOCK_HZ));
                // Equivalent simpler rebase: now minus frozen elapsed.
                self.ch2.loaded_at =
                    Some(Instant::now() - Duration::from_secs_f64(frozen / PIT_CLOCK_HZ));
            }
        } else if !open && self.gate2 {
            self.ch2.frozen_elapsed = self.elapsed_ticks(2);
        }
        self.gate2 = open;
    }
}

fn chan_index(port: u16) -> Option<usize> {
    match port {
        0x40 => Some(0),
        0x42 => Some(2),
        _ => None,
    }
}

/// PIT proper: register at `0x40..0x43` (channels 0/2 data, control).
pub struct Pit8253 {
    state: Arc<Mutex<PitState>>,
    debug: bool,
}

impl Default for Pit8253 {
    fn default() -> Self {
        Self::new()
    }
}

impl Pit8253 {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(PitState {
                ch0: Chan::default(),
                ch2: Chan::default(),
                gate2: false,
                data2: false,
            })),
            debug: false,
        }
    }

    pub fn set_debug(&mut self, debug: bool) {
        self.debug = debug;
    }

    /// Handle for the port-`0x61` speaker/gate device sharing this PIT.
    pub fn speaker_port(&self) -> SpeakerGate {
        SpeakerGate {
            state: Arc::clone(&self.state),
        }
    }
}

impl PioDevice for Pit8253 {
    fn pio_read(&mut self, port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let Some(idx) = chan_index(port) else {
            return 0xFF;
        };
        let mut st = self.state.lock().unwrap();
        let cur = st.current_count(idx);
        let access = st.chan(idx).access;
        let read_hi = st.chan(idx).read_hi;
        let byte = if access == 2 {
            cur as u8
        } else if read_hi {
            (cur >> 8) as u8
        } else {
            cur as u8
        };
        if access == 3 {
            st.chan(idx).read_hi = !read_hi;
        }
        byte as u64
    }

    fn pio_write(&mut self, port: u16, _size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let v = value as u8;
        let mut st = self.state.lock().unwrap();
        if port == 0x43 {
            let channel = (v >> 6) & 3;
            let access = (v >> 4) & 3;
            let mode = (v >> 1) & 7;
            if access == 0 {
                // Read-back / latch command: reset read toggle(s).
                match channel {
                    0 => st.ch0.read_hi = false,
                    2 => st.ch2.read_hi = false,
                    _ => {
                        st.ch0.read_hi = false;
                        st.ch2.read_hi = false;
                    }
                }
                return;
            }
            match channel {
                0 | 2 => {
                    let c = st.chan(channel as usize);
                    c.access = access;
                    c.mode = mode;
                    c.write_hi = false;
                    c.read_hi = false;
                }
                _ => {}
            }
            return;
        }
        let Some(idx) = chan_index(port) else {
            return;
        };
        let access = st.chan(idx).access;
        if access == 2 {
            st.load(idx, v as u16);
        } else if !st.chan(idx).write_hi {
            st.chan(idx).pending_lo = v;
            st.chan(idx).write_hi = true;
        } else {
            let lo = st.chan(idx).pending_lo;
            st.chan(idx).write_hi = false;
            st.load(idx, lo as u16 | ((v as u16) << 8));
        }
    }

    fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap();
        if let Some(deadline) = st.ch0.deadline {
            let now = Instant::now();
            if now >= deadline {
                // Pulse IRQ0 (low -> high) so edge-triggered IOAPIC (GSI 2) sees
                // a fresh rising edge on every PIT tick.
                if self.debug {
                    eprintln!("[rqem-pit] IRQ0 tick (count={})", st.ch0.count);
                }
                ctx.irq.lower(0);
                ctx.irq.raise(0);
                let n = if st.ch0.count == 0 {
                    65536
                } else {
                    st.ch0.count as u64
                };
                let period = Duration::from_secs_f64(n as f64 / PIT_CLOCK_HZ);
                let overdue = now.duration_since(deadline);
                let steps = overdue.div_duration_f64(period) as u32 + 1;
                st.ch0.deadline = Some(deadline + period * steps);
            }
        }
    }
}

/// Port `0x61`: PC speaker / PIT channel 2 gate. Bit0 = gate2, bit1 = data2,
/// bit4 = speaker data (OUT2 AND gate), bit5 = OUT2 pin.
pub struct SpeakerGate {
    state: Arc<Mutex<PitState>>,
}

impl PioDevice for SpeakerGate {
    fn pio_read(&mut self, _port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let st = self.state.lock().unwrap();
        let out2 = st.ch2_out();
        let mut v = 0u8;
        if st.gate2 {
            v |= 0x01;
        }
        if st.data2 {
            v |= 0x02;
        }
        if out2 && st.gate2 {
            v |= 0x10;
        }
        if out2 {
            v |= 0x20;
        }
        v as u64
    }

    fn pio_write(&mut self, _port: u16, _size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let v = value as u8;
        let mut st = self.state.lock().unwrap();
        st.data2 = v & 0x02 != 0;
        st.set_gate2(v & 0x01 != 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::IrqRouter;

    #[test]
    fn pit_count_latch_and_irq() {
        let mut pit = Pit8253::default();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        pit.pio_write(0x43, 1, 0b0011_0110, &mut ctx);
        pit.pio_write(0x40, 1, 0x00, &mut ctx);
        pit.pio_write(0x40, 1, 0x10, &mut ctx);
        let lo = pit.pio_read(0x40, 1, &mut ctx);
        let hi = pit.pio_read(0x40, 1, &mut ctx);
        assert!(hi <= 0x10);
        let _ = lo;
    }

    #[test]
    fn pit_channel2_gate_and_out() {
        let mut pit = Pit8253::default();
        let mut gate = pit.speaker_port();
        let mut irq = IrqRouter::default();
        let mut mem = rqem_core::GuestMemory::new(4096);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        // Channel 2, access lo/hi, mode 0: control = 10_11_000_0 = 0xB0.
        pit.pio_write(0x43, 1, 0xB0, &mut ctx);
        // Count = ~1192 ticks ≈ 1 ms.
        pit.pio_write(0x42, 1, 0xA8, &mut ctx);
        pit.pio_write(0x42, 1, 0x04, &mut ctx);
        // Gate closed: OUT2 must stay low even after the period passes.
        std::thread::sleep(Duration::from_millis(3));
        gate.pio_write(0x61, 1, 0x00, &mut ctx);
        assert_eq!(gate.pio_read(0x61, 1, &mut ctx) & 0x20, 0);
        // Open the gate: resumes counting and OUT2 goes high after ~1 ms.
        gate.pio_write(0x61, 1, 0x01, &mut ctx);
        std::thread::sleep(Duration::from_millis(3));
        assert_eq!(gate.pio_read(0x61, 1, &mut ctx) & 0x20, 0x20);
    }

    #[test]
    fn pit_irq0_delivers_through_ioapic_pin2_and_replays_on_unmask() {
        let mut pit = Pit8253::new();
        let mut ram = rqem_core::GuestMemory::new(4096);
        let mut irq = IrqRouter::default();

        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            // Program PIT ch0 mode 2 (rate generator), small count = 1193 (~1 ms)
            pit.pio_write(0x43, 1, 0x34, &mut ctx);
            pit.pio_write(0x40, 1, 1193 & 0xFF, &mut ctx);
            pit.pio_write(0x40, 1, 1193 >> 8, &mut ctx);
        }

        // Wait for at least one PIT deadline to fire while IOAPIC pin 2 is STILL masked
        std::thread::sleep(Duration::from_millis(5));
        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            pit.tick(&mut ctx);
        }
        assert_eq!(
            irq.acknowledge(),
            None,
            "masked pin 2 must not deliver before unmask"
        );

        // Unmask IOAPIC pin 2 (GSI 2) with vector 0x30, edge-triggered:
        // missed edge while masked must replay immediately!
        irq.ioapic.write_reg(0x14 + 1, 0x0000_0000);
        irq.ioapic.write_reg(0x14, 0x0000_0030);
        assert_eq!(irq.acknowledge(), Some((2, 0x30)));
    }
}
