//! Full 8042 PS/2 keyboard + auxiliary (mouse) controller.
//!
//! Modelled on QEMU `hw/input/pckbd.c` + `hw/input/ps2.c`:
//! - Status/command port `0x64`, data port `0x60`.
//! - Controller commands: self-test `0xAA`, port tests `0xAB/0xA9`, config
//!   read/write `0x20/0x60`, aux enable/disable `0xA8/0xA7`, keyboard
//!   enable/disable `0xAE/0xAD`, aux write `0xD4`, output-port read/write
//!   `0xD0/0xD1` (A20 gate bit).
//! - Keyboard device commands: reset `0xFF`, enable/disable scanning
//!   `0xF4/0xF5`, echo `0xEE`, get ID `0xF2`, LEDs `0xED`, scancode set
//!   `0xF0`, typematic `0xF3`, defaults `0xF6`.
//! - Mouse device commands (via `0xD4`): reset `0xFF`, enable reporting
//!   `0xF4`, disable `0xF5`, defaults `0xF6`, ID `0xF2`, resolution `0xE8`,
//!   status `0xE9`, scaling `0xE6/0xE7`, stream/poll `0xEA/0xEC`, echo `0xEE`.
//! - Host input arrives as **scancode set 2** sequences (from the GUI);
//!   the controller translates to set 1 when the config translate bit is
//!   set or set 1 was selected via `0xF0` — mirroring real 8042 behaviour
//!   that Linux/SeaBIOS drivers rely on.
//! - IRQ1 (keyboard) / IRQ12 (mouse) are raised from `tick` (the backend
//!   loop ticks devices between exits and on watchdog cancels), gated by
//!   the config-byte interrupt-enable bits.

use rqem_core::{BusCtx, PioDevice};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
struct OutByte {
    byte: u8,
    from_mouse: bool,
    is_response: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    None,
    Config,
    MouseCmd,
    OutputPort,
    KbdLed,
    KbdSet,
    KbdTypematic,
    MouseArg,
    MouseSet,
}

pub struct Ps2State {
    output: VecDeque<OutByte>,
    expect: Expect,
    // Config byte booleans (composed by config_byte()).
    irq1_enable: bool,
    irq12_enable: bool,
    translate: bool,
    kbd_clock_disabled: bool,
    aux_clock_disabled: bool,
    // Keyboard device state.
    kbd_scanning: bool,
    set1_mode: bool,
    // Mouse device state.
    mouse_reporting: bool,
    mouse_dx: i32,
    mouse_dy: i32,
    mouse_buttons: u8,
    mouse_dirty: bool,
    // Output port (0xD0/0xD1): bit1 = A20 gate.
    a20_gate: bool,
}

impl Default for Ps2State {
    fn default() -> Self {
        Self {
            output: VecDeque::new(),
            expect: Expect::None,
            irq1_enable: true,
            irq12_enable: true,
            translate: true,
            kbd_clock_disabled: false,
            aux_clock_disabled: false,
            kbd_scanning: true,
            set1_mode: false,
            mouse_reporting: false,
            mouse_dx: 0,
            mouse_dy: 0,
            mouse_buttons: 0,
            mouse_dirty: false,
            a20_gate: false,
        }
    }
}

impl Ps2State {
    /// Reset controller and device queues to power-on defaults (used between VM restarts).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

impl Ps2State {
    fn config_byte(&self) -> u8 {
        let mut c = 0x04u8; // system flag
        if self.irq1_enable {
            c |= 0x01;
        }
        if self.irq12_enable {
            c |= 0x02;
        }
        if self.kbd_clock_disabled {
            c |= 0x10;
        }
        if self.aux_clock_disabled {
            c |= 0x20;
        }
        if self.translate {
            c |= 0x40;
        }
        c
    }

    fn set_config_byte(&mut self, v: u8) {
        self.irq1_enable = v & 0x01 != 0;
        self.irq12_enable = v & 0x02 != 0;
        self.kbd_clock_disabled = v & 0x10 != 0;
        self.aux_clock_disabled = v & 0x20 != 0;
        self.translate = v & 0x40 != 0;
    }

    fn push(&mut self, byte: u8, from_mouse: bool, is_response: bool) {
        self.output.push_back(OutByte {
            byte,
            from_mouse,
            is_response,
        });
    }

    fn ack_kbd(&mut self) {
        self.push(0xFA, false, true);
    }
    fn ack_mouse(&mut self) {
        self.push(0xFA, true, true);
    }

    fn handle_kbd_byte(&mut self, b: u8) {
        match b {
            0xFF => {
                self.ack_kbd();
                self.push(0xAA, false, true);
                self.kbd_scanning = true;
                self.set1_mode = false;
            }
            0xF4 => {
                self.ack_kbd();
                self.kbd_scanning = true;
            }
            0xF5 => {
                self.ack_kbd();
                self.kbd_scanning = false;
            }
            0xEE => self.push(0xEE, false, true),
            0xF2 => {
                self.ack_kbd();
                self.push(0xAB, false, true);
                self.push(0x83, false, true);
            }
            0xF6 => {
                self.ack_kbd();
                self.kbd_scanning = true;
            }
            0xED => self.expect = Expect::KbdLed,
            0xF0 => {
                self.ack_kbd();
                self.expect = Expect::KbdSet;
            }
            0xF3 => self.expect = Expect::KbdTypematic,
            _ => self.ack_kbd(),
        }
    }

    fn handle_mouse_byte(&mut self, b: u8) {
        match b {
            0xFF => {
                self.ack_mouse();
                self.push(0xAA, true, true);
                self.push(0x00, true, true);
                self.mouse_reporting = false;
            }
            0xF4 => {
                self.ack_mouse();
                self.mouse_reporting = true;
            }
            0xF5 => {
                self.ack_mouse();
                self.mouse_reporting = false;
            }
            0xF6 => {
                self.ack_mouse();
                self.mouse_reporting = true;
            }
            0xF2 => {
                self.ack_mouse();
                self.push(0x00, true, true);
            }
            0xE8 => self.expect = Expect::MouseArg,
            0xE9 => {
                self.ack_mouse();
                self.push(0x00, true, true);
                self.push(0x02, true, true);
                self.push(0x64, true, true);
            }
            0xE6 | 0xE7 | 0xEA | 0xEE => self.ack_mouse(),
            0xEC => {
                self.ack_mouse();
                self.mouse_reporting = false;
            }
            0xF0 => {
                self.ack_mouse();
                self.expect = Expect::MouseSet;
            }
            _ => self.ack_mouse(),
        }
    }

    fn handle_expect(&mut self, b: u8) {
        match self.expect {
            Expect::Config => {
                self.set_config_byte(b);
                self.expect = Expect::None;
            }
            Expect::OutputPort => {
                self.a20_gate = b & 0x02 != 0;
                self.expect = Expect::None;
            }
            Expect::MouseCmd => {
                self.expect = Expect::None;
                self.handle_mouse_byte(b);
            }
            Expect::KbdLed | Expect::KbdTypematic => {
                self.expect = Expect::None;
                self.ack_kbd();
            }
            Expect::KbdSet => {
                self.expect = Expect::None;
                match b {
                    0x01 => self.set1_mode = true,
                    0x02 | 0x03 => self.set1_mode = false,
                    0x00 => {
                        let set = if self.set1_mode { 1 } else { 2 };
                        self.push(set, false, true);
                    }
                    _ => {}
                }
            }
            Expect::MouseArg => {
                self.expect = Expect::None;
                self.ack_mouse();
            }
            Expect::MouseSet => {
                self.expect = Expect::None;
                if b == 0x00 {
                    self.push(0x02, true, true);
                }
            }
            Expect::None => unreachable!(),
        }
    }

    fn handle_command(&mut self, b: u8) {
        match b {
            0xAA => self.push(0x55, false, true), // controller self-test OK
            0xAB => self.push(0x00, false, true), // port 1 test OK
            0xA9 => self.push(0x00, false, true), // port 2 test OK
            0xA8 => self.aux_clock_disabled = false,
            0xA7 => self.aux_clock_disabled = true,
            0xAE => self.kbd_clock_disabled = false,
            0xAD => self.kbd_clock_disabled = true,
            0x20 => {
                let c = self.config_byte();
                self.push(c, false, true);
            }
            0x60 => self.expect = Expect::Config,
            0xD4 => self.expect = Expect::MouseCmd,
            0xD0 => {
                let mut v = 0x0Cu8; // clock/data lines high
                if self.a20_gate {
                    v |= 0x02;
                }
                self.push(v, false, true);
            }
            0xD1 => self.expect = Expect::OutputPort,
            _ => {}
        }
    }

    fn emit_mouse_packet(&mut self) {
        if !self.mouse_reporting || !self.mouse_dirty {
            return;
        }
        let dx = self.mouse_dx.clamp(-255, 255);
        let dy = self.mouse_dy.clamp(-255, 255);
        let mut b0 = 0x08 | (self.mouse_buttons & 0x07);
        if dx < 0 {
            b0 |= 0x10;
        }
        if dy < 0 {
            b0 |= 0x20;
        }
        self.push(b0, true, false);
        self.push(dx as i8 as u8, true, false);
        self.push(dy as i8 as u8, true, false);
        self.mouse_dx -= dx;
        self.mouse_dy -= dy;
        if self.mouse_dx == 0 && self.mouse_dy == 0 {
            self.mouse_dirty = false;
        }
    }
}

pub type Ps2Handle = Arc<Mutex<Ps2State>>;

/// Inject a host key event given as a scancode-set-2 sequence
/// (make: `[code]` or `[0xE0, code]`; break: `[0xF0, code]` or
/// `[0xE0, 0xF0, code]`). Translation to set 1 follows config.
pub fn inject_key_set2(state: &Ps2Handle, seq: &[u8]) {
    let mut st = state.lock().unwrap();
    if st.kbd_clock_disabled || !st.kbd_scanning {
        return;
    }
    if st.translate || st.set1_mode {
        for b in translate_set2_to_set1(seq) {
            st.push(b, false, false);
        }
    } else {
        for &b in seq {
            st.push(b, false, false);
        }
    }
}

/// Accumulate relative mouse motion (host pixels, y down) — converted to
/// PS/2 convention (y up) when the packet is emitted. Call from `tick`
/// path: motion is only emitted while the guest enabled reporting.
pub fn inject_mouse_move(state: &Ps2Handle, dx: i32, dy: i32) {
    let mut st = state.lock().unwrap();
    st.mouse_dx += dx;
    st.mouse_dy -= dy;
    st.mouse_dirty = true;
}

/// Set mouse button mask (bit0 left, bit1 right, bit2 middle).
pub fn inject_mouse_buttons(state: &Ps2Handle, buttons: u8) {
    let mut st = state.lock().unwrap();
    if buttons != st.mouse_buttons {
        st.mouse_buttons = buttons;
        st.mouse_dirty = true;
    }
}

/// Set-2 → set-1 translation for the common key block + extended (E0) keys.
fn translate_set2_to_set1(seq: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    let extended = !seq.is_empty() && seq[0] == 0xE0;
    if extended {
        i = 1;
    }
    let is_break = seq.get(i) == Some(&0xF0);
    if is_break {
        i += 1;
    }
    let Some(&code) = seq.get(i) else {
        return out;
    };
    let mapped = if extended {
        ext_lookup(code)
    } else {
        base_lookup(code)
    };
    let Some(m) = mapped else {
        return out;
    };
    if extended {
        out.push(0xE0);
    }
    out.push(if is_break { m | 0x80 } else { m });
    out
}

fn base_lookup(code: u8) -> Option<u8> {
    // Scancode set 2 -> set 1 (main block, then keypad digits as sent
    // with NumLock on — navigation keys arrive E0-prefixed, see ext_lookup).
    Some(match code {
        0x76 => 0x01, // Esc
        0x16 => 0x02,
        0x1E => 0x03,
        0x26 => 0x04,
        0x25 => 0x05,
        0x2E => 0x06,
        0x36 => 0x07,
        0x3D => 0x08,
        0x3E => 0x09,
        0x46 => 0x0A,
        0x45 => 0x0B, // 1..0
        0x4E => 0x0C,
        0x55 => 0x0D, // - =
        0x66 => 0x0E, // Backspace
        0x0D => 0x0F, // Tab
        0x15 => 0x10,
        0x1D => 0x11,
        0x24 => 0x12,
        0x2D => 0x13,
        0x2C => 0x14, // QWERTY
        0x35 => 0x15,
        0x3C => 0x16,
        0x43 => 0x17,
        0x44 => 0x18,
        0x4D => 0x19, // UIOP
        0x54 => 0x1A,
        0x5B => 0x1B, // [ ]
        0x1C => 0x1E,
        0x1B => 0x1F,
        0x23 => 0x20,
        0x2B => 0x21,
        0x34 => 0x22, // ASDFG
        0x33 => 0x23,
        0x3B => 0x24,
        0x42 => 0x25,
        0x4B => 0x26,
        0x4C => 0x27, // HJKLM
        0x52 => 0x28,
        0x0E => 0x29, // ' `
        0x12 => 0x2A, // LShift
        0x5D => 0x2B, // backslash
        0x1A => 0x2C,
        0x22 => 0x2D,
        0x21 => 0x2E,
        0x2A => 0x2F,
        0x32 => 0x30, // ZXCVB
        0x31 => 0x31,
        0x3A => 0x32,
        0x41 => 0x33,
        0x49 => 0x34,
        0x4A => 0x35, // NM,./
        0x59 => 0x36, // RShift
        0x11 => 0x38, // LAlt
        0x29 => 0x39, // Space
        0x58 => 0x3A, // CapsLock
        0x05 => 0x3B,
        0x06 => 0x3C,
        0x04 => 0x3D,
        0x0C => 0x3E,
        0x03 => 0x3F, // F1-F5
        0x0B => 0x40,
        0x83 => 0x41,
        0x0A => 0x42,
        0x01 => 0x43,
        0x09 => 0x44, // F6-F10
        0x77 => 0x45, // NumLock
        0x7E => 0x46, // ScrollLock
        0x6C => 0x47,
        0x75 => 0x48,
        0x7D => 0x49,
        0x7B => 0x4A, // KP7 KP8 KP9 KP-
        0x6B => 0x4B,
        0x73 => 0x4C,
        0x74 => 0x4D,
        0x79 => 0x4E, // KP4 KP5 KP6 KP+
        0x69 => 0x4F,
        0x72 => 0x50,
        0x7A => 0x51,
        0x70 => 0x52,
        0x71 => 0x53, // KP1..KP0 KP.
        0x78 => 0x57, // F11
        0x07 => 0x58, // F12
        0x14 => 0x1D, // LCtrl
        0x5A => 0x1C, // Enter
        _ => return None,
    })
}

fn ext_lookup(code: u8) -> Option<u8> {
    Some(match code {
        0x14 => 0x1D, // RCtrl
        0x11 => 0x38, // RAlt
        0x70 => 0x52, // Insert
        0x71 => 0x53, // Delete
        0x6C => 0x47, // Home
        0x7D => 0x49, // PgUp
        0x75 => 0x48, // Up
        0x6B => 0x4B, // Left
        0x74 => 0x4D, // Right
        0x72 => 0x50, // Down
        0x69 => 0x4F, // End
        0x7A => 0x51, // PgDn
        0x5A => 0x1C, // KP Enter
        0x4A => 0x35, // KP /
        0x2A => 0x37, // PrintScreen (prefix byte; simplified)
        0x37 => 0x37, // Mute-ish dedupe ignore
        _ => return None,
    })
}

pub struct Ps2Controller {
    state: Ps2Handle,
}

impl Ps2Controller {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(Ps2State::default())),
        }
    }

    /// Wrap an existing shared state (created before the machine, e.g. by
    /// the GUI launcher so input can be queued before the VM starts).
    pub fn from_handle(state: Ps2Handle) -> Self {
        Self { state }
    }

    pub fn state_handle(&self) -> Ps2Handle {
        Arc::clone(&self.state)
    }
}

impl Default for Ps2Controller {
    fn default() -> Self {
        Self::new()
    }
}

impl PioDevice for Ps2Controller {
    fn pio_read(&mut self, port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let mut st = self.state.lock().unwrap();
        match port {
            0x64 => {
                // Status: bit0 output full, bit1 input full (always 0:
                // writes are processed synchronously), bit2 system flag,
                // bit3 output byte is command response, bit5 output from
                // mouse.
                let mut s = 0x04u8;
                if let Some(head) = st.output.front() {
                    s |= 0x01;
                    if head.is_response {
                        s |= 0x08;
                    }
                    if head.from_mouse {
                        s |= 0x20;
                    }
                }
                (s | 0x02) as u64
            }
            0x60 => st.output.pop_front().map(|b| b.byte as u64).unwrap_or(0),
            0x61 => 0x00, // speaker port is owned by SpeakerGate (first-match)
            _ => 0xFF,
        }
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap();
        let v = value as u8;
        let _ = size;
        match port {
            0x64 => st.handle_command(v),
            0x60 => {
                if st.expect != Expect::None {
                    st.handle_expect(v);
                } else {
                    st.handle_kbd_byte(v);
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap();
        st.emit_mouse_packet();
        // Raise IRQs for pending output by source.
        let mut raise_kbd = false;
        let mut raise_mouse = false;
        for b in st.output.iter() {
            if b.from_mouse {
                raise_mouse = true;
            } else if !b.is_response {
                raise_kbd = true;
            }
        }
        let (en1, en12) = (st.irq1_enable, st.irq12_enable);
        drop(st);
        if raise_kbd && en1 {
            ctx.irq.raise(1);
        }
        if raise_mouse && en12 {
            ctx.irq.raise(12);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::{GuestMemory, IrqRouter};

    fn setup() -> (Ps2Controller, IrqRouter, GuestMemory) {
        (
            Ps2Controller::new(),
            IrqRouter::default(),
            GuestMemory::new(4096),
        )
    }

    #[test]
    fn controller_self_test_and_config() {
        let (mut dev, mut irq, mut mem) = setup();
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        dev.pio_write(0x64, 1, 0xAA, &mut ctx);
        assert_ne!(dev.pio_read(0x64, 1, &mut ctx) & 0x01, 0, "output ready");
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0x55);
        dev.pio_write(0x64, 1, 0xAB, &mut ctx);
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0x00);
        // Config read: IRQ1+IRQ12+sys+translate = 0x47.
        dev.pio_write(0x64, 1, 0x20, &mut ctx);
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0x47);
    }

    #[test]
    fn keyboard_scancode_translation_and_irq1() {
        let (dev, mut irq, mut mem) = setup();
        let handle = dev.state_handle();
        // Set2 make 'a' (0x1C) -> set1 0x1E; break -> 0x9E.
        inject_key_set2(&handle, &[0x1C]);
        inject_key_set2(&handle, &[0xF0, 0x1C]);
        let mut dev = dev;
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        dev.tick(&mut ctx);
        ctx.irq.set_mask(1, false);
        dev.tick(&mut ctx);
        assert_eq!(ctx.irq.acknowledge(), Some((1, 0x09)));
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0x1E);
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0x9E);
    }

    #[test]
    fn mouse_reset_reporting_and_irq12() {
        let (mut dev, mut irq, mut mem) = setup();
        let handle = dev.state_handle();
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        // Mouse reset via 0xD4: expect FA AA 00 from mouse.
        dev.pio_write(0x64, 1, 0xD4, &mut ctx);
        dev.pio_write(0x60, 1, 0xFF, &mut ctx);
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0xFA);
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0xAA);
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0x00);
        // Enable reporting.
        dev.pio_write(0x64, 1, 0xD4, &mut ctx);
        dev.pio_write(0x60, 1, 0xF4, &mut ctx);
        assert_eq!(dev.pio_read(0x60, 1, &mut ctx), 0xFA);
        // Motion dx=5, dy=-3 (host y-down 3) -> packet flags/signs.
        inject_mouse_move(&handle, 5, 3);
        inject_mouse_buttons(&handle, 1);
        ctx.irq.set_mask(12, false);
        dev.tick(&mut ctx);
        assert_eq!(ctx.irq.acknowledge(), Some((12, 0x74)));
        let b0 = dev.pio_read(0x60, 1, &mut ctx);
        let b1 = dev.pio_read(0x60, 1, &mut ctx);
        let b2 = dev.pio_read(0x60, 1, &mut ctx);
        // flags: always-1 bit3 | L button | Y sign (dy moved down in host
        // coords => PS/2 dy negative => sign bit5 set). dx=+5.
        assert_eq!(b0, 0x08 | 0x01 | 0x20);
        assert_eq!(b1, 5);
        assert_eq!(b2, ((-3i8) as u8) as u64);
    }

    #[test]
    fn output_port_a20_roundtrip() {
        let (mut dev, mut irq, mut mem) = setup();
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        dev.pio_write(0x64, 1, 0xD1, &mut ctx);
        dev.pio_write(0x60, 1, 0x0F, &mut ctx); // A20 bit set
        dev.pio_write(0x64, 1, 0xD0, &mut ctx);
        let v = dev.pio_read(0x60, 1, &mut ctx);
        assert_ne!(v & 0x02, 0, "A20 gate bit preserved: {v:#x}");
    }

    #[test]
    fn ps2_reset_clears_pending_output_and_mouse_state() {
        let (mut dev, mut irq, mut mem) = setup();
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        let handle = dev.state_handle();
        inject_key_set2(&handle, &[0x1C, 0xF0, 0x1C]);
        inject_mouse_move(&handle, 10, -5);
        assert!(!handle.lock().unwrap().output.is_empty());

        handle.lock().unwrap().reset();
        assert!(handle.lock().unwrap().output.is_empty());
        assert!(!handle.lock().unwrap().mouse_reporting);
        assert!(!handle.lock().unwrap().a20_gate);
        assert_eq!(dev.pio_read(0x64, 1, &mut ctx) & 0x01, 0);
    }
}
