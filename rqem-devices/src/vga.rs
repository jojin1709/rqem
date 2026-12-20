//! QEMU standard VGA (`hw/display/vga.c` + `bochs-display.c` model):
//! - PCI device 1234:1111, BAR0 = 16 MiB linear framebuffer,
//!   BAR1 = IO (cosmetic), BAR2 = MMIO Bochs dispi registers.
//! - Legacy IO ports: Bochs dispi index/data (`0x1CE/0x1CF`) and the VGA
//!   register file (`0x3B0..0x3DF`: sequencer, CRTC, graphics, attribute,
//!   DAC — stored, SeaBIOS/VGABIOS programming tolerated).
//! - Legacy memory windows: `0xA0000` graphics (stored in FB), `0xB8000`
//!   colour text (80x25, CP437 glyphs from `font8x16`).
//! - Rendering into a shared RGBA [`Framebuffer`] (text mode when dispi is
//!   disabled, VBE modes 32/24/16bpp when enabled). Rendering is lazy:
//!   writes set `dirty`, the UI thread renders at frame rate.

use crate::font8x16::FONT_8X16;
use rqem_core::{BusCtx, MmioDevice, PioDevice};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const VGA_FB_SIZE: usize = 16 * 1024 * 1024;
pub const MAX_VBE_WIDTH: u32 = 4096;
pub const MAX_VBE_HEIGHT: u32 = 4096;
pub const VGA_BIOS_VENDOR: u16 = 0x1234;
pub const VGA_BIOS_DEVICE: u16 = 0x1111;

/// Standard 16-colour VGA palette (RGBA).
const PALETTE16: [[u8; 4]; 16] = [
    [0, 0, 0, 255],
    [170, 0, 0, 255],
    [0, 170, 0, 255],
    [170, 85, 0, 255],
    [0, 0, 170, 255],
    [170, 0, 170, 255],
    [0, 170, 170, 255],
    [170, 170, 170, 255],
    [85, 85, 85, 255],
    [255, 85, 85, 255],
    [85, 255, 85, 255],
    [255, 255, 85, 255],
    [85, 85, 255, 255],
    [255, 85, 255, 255],
    [85, 255, 255, 255],
    [255, 255, 255, 255],
];

#[derive(Debug, Clone)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    /// RGBA8888, row-major.
    pub pixels: Vec<u8>,
}

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            pixels: vec![0; (width * height * 4) as usize],
        }
    }
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.pixels.resize((width * height * 4) as usize, 0);
    }
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        [
            self.pixels[i],
            self.pixels[i + 1],
            self.pixels[i + 2],
            self.pixels[i + 3],
        ]
    }
}

// Bochs dispi register indices.
const DISPI_ID: usize = 0;
const DISPI_XRES: usize = 1;
const DISPI_YRES: usize = 2;
const DISPI_BPP: usize = 3;
const DISPI_ENABLE: usize = 4;
const DISPI_VIRT_WIDTH: usize = 6;
const DISPI_Y_OFFSET: usize = 9;

pub struct VgaState {
    /// Linear framebuffer backing store (BAR0).
    pub vbe_fb: Vec<u8>,
    /// 80x25 colour text buffer (backing for 0xB8000 window).
    pub text_ram: Vec<u8>,
    /// Bochs dispi registers.
    pub dispi: [u16; 16],
    dispi_index: u16,
    // VGA register files (stored; only attribute/mode state affects render)
    seq: [u8; 8],
    seq_idx: u8,
    gc: [u8; 9],
    gc_idx: u8,
    crtc: [u8; 25],
    crtc_idx: u8,
    attr: [u8; 21],
    attr_latch: u8,
    attr_second_write: bool,
    misc: u8,
    dac_index: u8,
    dac_state: u8,
    palette_dac: [[u8; 3]; 256],
    pub dirty: bool,
    started_at: Instant,
}

pub type SharedVgaState = Arc<Mutex<VgaState>>;

impl VgaState {
    pub fn new() -> Self {
        Self {
            vbe_fb: vec![0; VGA_FB_SIZE],
            text_ram: vec![0; 0x8000],
            dispi: [0; 16],
            dispi_index: 0,
            seq: [0; 8],
            seq_idx: 0,
            gc: [0; 9],
            gc_idx: 0,
            crtc: [0; 25],
            crtc_idx: 0,
            attr: [0; 21],
            attr_latch: 0,
            attr_second_write: false,
            misc: 0x63,
            dac_index: 0,
            dac_state: 0,
            palette_dac: [[0; 3]; 256],
            dirty: true,
            started_at: Instant::now(),
        }
    }

    /// Reset VGA/VBE registers and video RAM to power-on state without
    /// reallocating backing buffers (used between VM restarts).
    pub fn reset(&mut self) {
        self.vbe_fb.fill(0);
        self.text_ram.fill(0);
        self.dispi = [0; 16];
        self.dispi_index = 0;
        self.seq = [0; 8];
        self.seq_idx = 0;
        self.gc = [0; 9];
        self.gc_idx = 0;
        self.crtc = [0; 25];
        self.crtc_idx = 0;
        self.attr = [0; 21];
        self.attr_latch = 0;
        self.attr_second_write = false;
        self.misc = 0x63;
        self.dac_index = 0;
        self.dac_state = 0;
        self.palette_dac = [[0; 3]; 256];
        self.dirty = true;
        self.started_at = Instant::now();
    }

    pub fn vbe_enabled(&self) -> bool {
        self.dispi[DISPI_ENABLE] & 0x1 != 0
    }

    /// Render current display state into `fb`. Returns true if rendered.
    pub fn render(&mut self, fb: &mut Framebuffer) -> bool {
        if self.vbe_enabled() && self.dispi[DISPI_XRES] > 0 && self.dispi[DISPI_YRES] > 0 {
            self.render_vbe(fb);
        } else {
            self.render_text(fb);
        }
        self.dirty = false;
        true
    }

    fn render_vbe(&mut self, fb: &mut Framebuffer) {
        let w = (self.dispi[DISPI_XRES] as u32).min(MAX_VBE_WIDTH);
        let h = (self.dispi[DISPI_YRES] as u32).min(MAX_VBE_HEIGHT);
        let bpp = self.dispi[DISPI_BPP] as usize;
        let virt_w = if self.dispi[DISPI_VIRT_WIDTH] != 0 {
            self.dispi[DISPI_VIRT_WIDTH] as u32
        } else {
            w
        };
        let y_off = self.dispi[DISPI_Y_OFFSET] as u32;
        if fb.width != w || fb.height != h {
            fb.resize(w, h);
        }
        let bytes_pp = (bpp / 8).max(1);
        let stride = virt_w as usize * bytes_pp;
        for y in 0..h {
            let src_row = (y_off + y) as usize * stride;
            for x in 0..w {
                let si = src_row + x as usize * bytes_pp;
                let di = ((y * w + x) * 4) as usize;
                let px: [u8; 3] = match bpp {
                    32 => {
                        if si + 2 < self.vbe_fb.len() {
                            // Bochs FB is BGRA in memory.
                            [self.vbe_fb[si + 2], self.vbe_fb[si + 1], self.vbe_fb[si]]
                        } else {
                            [0, 0, 0]
                        }
                    }
                    24 => {
                        if si + 2 < self.vbe_fb.len() {
                            [self.vbe_fb[si + 2], self.vbe_fb[si + 1], self.vbe_fb[si]]
                        } else {
                            [0; 3]
                        }
                    }
                    16 => {
                        if si + 1 < self.vbe_fb.len() {
                            let v = u16::from_le_bytes([self.vbe_fb[si], self.vbe_fb[si + 1]]);
                            let r = ((v >> 11) & 0x1F) as u8;
                            let g = ((v >> 5) & 0x3F) as u8;
                            let b = (v & 0x1F) as u8;
                            [
                                (r << 3) | (r >> 2),
                                (g << 2) | (g >> 4),
                                (b << 3) | (b >> 2),
                            ]
                        } else {
                            [0; 3]
                        }
                    }
                    _ => [0, 0, 0],
                };
                fb.pixels[di] = px[0];
                fb.pixels[di + 1] = px[1];
                fb.pixels[di + 2] = px[2];
                fb.pixels[di + 3] = 255;
            }
        }
    }

    fn render_text(&mut self, fb: &mut Framebuffer) {
        let (w, h) = (640u32, 400u32); // 80x25 cells of 8x16
        if fb.width != w || fb.height != h {
            fb.resize(w, h);
        }
        for row in 0..25usize {
            for col in 0..80usize {
                let cell = row * 160 + col * 2;
                let ch = self.text_ram[cell] as usize;
                let attr = self.text_ram[cell + 1];
                let fg = PALETTE16[(attr & 0x0F) as usize];
                let bg = PALETTE16[((attr >> 4) & 0x0F) as usize];
                let glyph = FONT_8X16[ch];
                for (gy, &bits) in glyph.iter().enumerate() {
                    for gx in 0..8usize {
                        let px = if bits & (0x80 >> gx) != 0 { fg } else { bg };
                        let i = ((row * 16 + gy) * 640 + (col * 8 + gx)) * 4;
                        fb.pixels[i..i + 4].copy_from_slice(&px);
                    }
                }
            }
        }
    }

    fn dispi_read(&mut self, index: u16) -> u16 {
        match index as usize {
            DISPI_ID => 0xB0C5,                 // VBE_DISPI_ID5 (bochs)
            10 => (VGA_FB_SIZE / 65536) as u16, // VBE_DISPI_INDEX_VIDEO_MEMORY_64K
            i if i < self.dispi.len() => self.dispi[i],
            _ => 0,
        }
    }

    fn dispi_write(&mut self, index: u16, val: u16) {
        if (index as usize) < self.dispi.len() {
            self.dispi[index as usize] = val;
            self.dirty = true;
        }
    }
}

impl Default for VgaState {
    fn default() -> Self {
        Self::new()
    }
}

/// Legacy IO-port VBE/VGA registers device (0x1CE/0x1CF, 0x3B0..0x3DF).
pub struct VgaDevice {
    pub state: SharedVgaState,
}

impl VgaDevice {
    pub fn new(state: SharedVgaState) -> Self {
        Self { state }
    }
}

impl PioDevice for VgaDevice {
    fn pio_read(&mut self, port: u16, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let v: u64 = match port {
            0x1CF => {
                let idx = st.dispi_index;
                st.dispi_read(idx) as u64
            }
            0x1CE => st.dispi_index as u64,
            0x3C1 => st.attr[st.attr_latch as usize & 0x1F] as u64,
            0x3C2 | 0x3BA | 0x3DA => {
                // Input status: reset attribute flip-flop; bit0 = retrace
                // (host-clock toggled so guest polling loops terminate).
                st.attr_second_write = false;
                let phase = st.started_at.elapsed().as_millis() % 16;
                let mut r = st.misc as u64;
                if port != 0x3C2 && phase < 8 {
                    r = 0x09; // vertical retrace + display enable-ish bits
                }
                r
            }
            0x3C5 => st.seq.get(st.seq_latch()).copied().unwrap_or(0) as u64,
            0x3CF => st.gc.get(st.gc_latch()).copied().unwrap_or(0) as u64,
            0x3D5 | 0x3B5 => st.crtc.get(st.crtc_latch()).copied().unwrap_or(0) as u64,
            0x3C9 => {
                let c = st.palette_dac[st.dac_index as usize];
                let v = c[st.dac_state as usize & 2] as u64;
                st.dac_state = (st.dac_state + 1) % 3;
                if st.dac_state == 0 {
                    st.dac_index = st.dac_index.wrapping_add(1);
                }
                v
            }
            _ => 0xFF,
        };
        v & lane_mask64(size)
    }

    fn pio_write(&mut self, port: u16, size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let v = value as u8;
        match port {
            0x1CE => {
                st.dispi_index = value as u16;
            }
            0x1CF => {
                let idx = st.dispi_index;
                st.dispi_write(idx, value as u16);
            }
            0x3C0 => {
                if !st.attr_second_write {
                    st.attr_latch = v & 0x1F;
                    st.attr_second_write = true;
                } else {
                    let ai = (st.attr_latch & 0x1F) as usize;
                    if let Some(slot) = st.attr.get_mut(ai) {
                        *slot = v;
                    }
                    st.attr_second_write = false;
                    st.dirty = true;
                }
            }
            0x3C2 => st.misc = v,
            0x3C4 => st.set_seq_latch(v),
            0x3C5 => {
                let i = st.seq_latch();
                if let Some(slot) = st.seq.get_mut(i) {
                    *slot = v;
                }
            }
            0x3C8 => {
                st.dac_index = v;
                st.dac_state = 0;
            }
            0x3C9 => {
                let (di, ds) = (st.dac_index as usize, (st.dac_state & 2) as usize);
                st.palette_dac[di][ds] = v;
                st.dac_state = (st.dac_state + 1) % 3;
                if st.dac_state == 0 {
                    st.dac_index = st.dac_index.wrapping_add(1);
                }
            }
            0x3CE => st.set_gc_latch(v),
            0x3CF => {
                let i = st.gc_latch();
                if let Some(slot) = st.gc.get_mut(i) {
                    *slot = v;
                }
            }
            0x3D4 | 0x3B4 => st.set_crtc_latch(v),
            0x3D5 | 0x3B5 => {
                let i = st.crtc_latch();
                if let Some(slot) = st.crtc.get_mut(i) {
                    *slot = v;
                }
                st.dirty = true;
            }
            _ => {
                let _ = size;
            }
        }
    }
}

impl VgaState {
    fn seq_latch(&self) -> usize {
        (self.seq_idx & 0x07) as usize
    }
    fn set_seq_latch(&mut self, v: u8) {
        self.seq_idx = v;
    }
    fn gc_latch(&self) -> usize {
        (self.gc_idx & 0x0F) as usize
    }
    fn set_gc_latch(&mut self, v: u8) {
        self.gc_idx = v;
    }
    fn crtc_latch(&self) -> usize {
        (self.crtc_idx & 0x1F) as usize
    }
    fn set_crtc_latch(&mut self, v: u8) {
        self.crtc_idx = v;
    }
}

fn lane_mask64(size: u8) -> u64 {
    match size {
        1 => 0xFF,
        2 => 0xFFFF,
        _ => 0xFFFF_FFFF,
    }
}

/// BAR0 handler: linear framebuffer writes into `vbe_fb`.
pub struct VgaFbBar {
    pub state: SharedVgaState,
}

impl MmioDevice for VgaFbBar {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let st = self.state.lock().unwrap();
        let mut tmp = [0u8; 8];
        let i = off as usize;
        let n = (size as usize).min(8);
        if i < st.vbe_fb.len() {
            let take = n.min(st.vbe_fb.len() - i);
            tmp[..take].copy_from_slice(&st.vbe_fb[i..i + take]);
        }
        u64::from_le_bytes(tmp)
    }
    fn mmio_write(&mut self, off: u64, size: u8, val: u64, _ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let i = off as usize;
        if i < st.vbe_fb.len() {
            let bytes = val.to_le_bytes();
            let n = (size as usize).min(8).min(st.vbe_fb.len() - i);
            st.vbe_fb[i..i + n].copy_from_slice(&bytes[..n]);
            st.dirty = true;
        }
    }
}

/// BAR2 handler: MMIO Bochs dispi registers (32-bit spaced, u16 values).
pub struct VgaRegBar {
    pub state: SharedVgaState,
}

impl MmioDevice for VgaRegBar {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let idx = if off >= 0x500 {
            ((off - 0x500) / 2) as u16
        } else {
            (off / 4) as u16
        };
        (st.dispi_read(idx) as u64) & lane_mask64(size)
    }
    fn mmio_write(&mut self, off: u64, size: u8, val: u64, _ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let idx = if off >= 0x500 {
            ((off - 0x500) / 2) as u16
        } else {
            (off / 4) as u16
        };
        let shift = ((off & 3) * 8) as u32;
        let cur = st.dispi_read(idx) as u32;
        let mask = (lane_mask64(size) as u32) << shift;
        let new = (cur & !mask) | (((val as u32) << shift) & mask);
        st.dispi_write(idx, new as u16);
        let _ = size;
    }
}

/// Legacy memory window handler for GPA `0xA0000..0xC0000`.
pub struct VgaLegacyWindow {
    pub state: SharedVgaState,
}

impl MmioDevice for VgaLegacyWindow {
    fn mmio_read(&mut self, gpa: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let st = self.state.lock().unwrap();
        let mut tmp = [0u8; 8];
        let n = (size as usize).min(8);
        match gpa {
            0xB8000..0xC0000 => {
                let i = (gpa - 0xB8000) as usize;
                if i < st.text_ram.len() {
                    let take = n.min(st.text_ram.len() - i);
                    tmp[..take].copy_from_slice(&st.text_ram[i..i + take]);
                }
            }
            0xB0000..0xB8000 => {
                let i = (gpa - 0xB0000) as usize;
                if i < st.text_ram.len() {
                    let take = n.min(st.text_ram.len() - i);
                    tmp[..take].copy_from_slice(&st.text_ram[i..i + take]);
                }
            }
            _ => {
                let i = (gpa - 0xA0000) as usize;
                if i < st.vbe_fb.len() {
                    let take = n.min(st.vbe_fb.len() - i);
                    tmp[..take].copy_from_slice(&st.vbe_fb[i..i + take]);
                }
            }
        }
        u64::from_le_bytes(tmp)
    }

    fn mmio_write(&mut self, gpa: u64, size: u8, val: u64, _ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let n = (size as usize).min(8);
        let bytes = val.to_le_bytes();
        match gpa {
            0xB8000..0xC0000 => {
                let i = (gpa - 0xB8000) as usize;
                if i < st.text_ram.len() {
                    let m = n.min(st.text_ram.len() - i);
                    st.text_ram[i..i + m].copy_from_slice(&bytes[..m]);
                    st.dirty = true;
                }
            }
            0xB0000..0xB8000 => {
                let i = (gpa - 0xB0000) as usize;
                if i < st.text_ram.len() {
                    let m = n.min(st.text_ram.len() - i);
                    st.text_ram[i..i + m].copy_from_slice(&bytes[..m]);
                    st.dirty = true;
                }
            }
            0xA0000..0xB0000 => {
                let i = (gpa - 0xA0000) as usize;
                if i < st.vbe_fb.len() {
                    let m = n.min(st.vbe_fb.len() - i);
                    st.vbe_fb[i..i + m].copy_from_slice(&bytes[..m]);
                    st.dirty = true;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::{GuestMemory, IrqRouter};

    fn ctx<'a>(irq: &'a mut IrqRouter, mem: &'a mut GuestMemory) -> BusCtx<'a> {
        BusCtx { irq, mem }
    }

    #[test]
    fn vga_out_of_bounds_register_indices_never_panic() {
        let state = Arc::new(Mutex::new(VgaState::new()));
        let mut dev = VgaDevice::new(state);
        let mut irq = IrqRouter::default();
        let mut mem = GuestMemory::new(4096);
        let mut c = ctx(&mut irq, &mut mem);
        // Guest writes out-of-range indices to CRTC (0x3D4), SEQ (0x3C4), GC (0x3CE).
        dev.pio_write(0x3D4, 1, 25, &mut c);
        assert_eq!(dev.pio_read(0x3D5, 1, &mut c), 0);
        dev.pio_write(0x3D5, 1, 0xAB, &mut c);
        dev.pio_write(0x3C4, 1, 255, &mut c);
        assert_eq!(dev.pio_read(0x3C5, 1, &mut c), 0);
        dev.pio_write(0x3C5, 1, 0xCD, &mut c);
        dev.pio_write(0x3CE, 1, 255, &mut c);
        assert_eq!(dev.pio_read(0x3CF, 1, &mut c), 0);
        dev.pio_write(0x3CF, 1, 0xEF, &mut c);
    }

    #[test]
    fn text_mode_renders_glyphs() {
        let state = Arc::new(Mutex::new(VgaState::new()));
        {
            let mut st = state.lock().unwrap();
            // "A" white on black at cell (0,0); "S" green on black at (1,0)
            st.text_ram[0] = b'A';
            st.text_ram[1] = 0x0F;
            st.text_ram[2] = b'S';
            st.text_ram[3] = 0x0A;
            st.dirty = true;
        }
        let mut fb = Framebuffer::new(640, 400);
        state.lock().unwrap().render_text(&mut fb);
        assert_eq!((fb.width, fb.height), (640, 400));
        // 'A' glyph has foreground pixels somewhere in cell (0,0), bg black at corner.
        let cell_has_fg = (0..16).any(|y| (0..8).any(|x| fb.pixel(x, y) == [255, 255, 255, 255]));
        assert!(cell_has_fg, "expected white 'A' pixels");
        assert_eq!(fb.pixel(0, 15), [0, 0, 0, 255], "bottom-left bg black");
        // 'S' in green (palette index 10 = 85,255,85)
        let s_has_green = (0..16).any(|y| (8..16).any(|x| fb.pixel(x, y) == [85, 255, 85, 255]));
        assert!(s_has_green, "expected green 'S' pixels");
    }

    #[test]
    fn vbe_mode_switch_and_pixels() {
        let state = Arc::new(Mutex::new(VgaState::new()));
        let mut dev = VgaDevice::new(state.clone());
        let mut irq = IrqRouter::default();
        let mut mem = GuestMemory::new(4096);
        // Bochs: index ID reads 0xB0C5.
        dev.pio_write(0x1CE, 2, DISPI_ID as u64, &mut ctx(&mut irq, &mut mem));
        assert_eq!(dev.pio_read(0x1CF, 2, &mut ctx(&mut irq, &mut mem)), 0xB0C5);
        // Set 320x200x32 and enable.
        let set = |dev: &mut VgaDevice,
                   irq: &mut IrqRouter,
                   mem: &mut GuestMemory,
                   idx: u64,
                   val: u64| {
            dev.pio_write(0x1CE, 2, idx, &mut ctx(irq, mem));
            dev.pio_write(0x1CF, 2, val, &mut ctx(irq, mem));
        };
        set(&mut dev, &mut irq, &mut mem, DISPI_XRES as u64, 320);
        set(&mut dev, &mut irq, &mut mem, DISPI_YRES as u64, 200);
        set(&mut dev, &mut irq, &mut mem, DISPI_BPP as u64, 32);
        set(&mut dev, &mut irq, &mut mem, DISPI_ENABLE as u64, 1);
        // Write BGRA pixel (10,20,30) at (5,7) through BAR0 handler.
        let mut fbbar = VgaFbBar {
            state: state.clone(),
        };
        let off = (7 * 320 + 5) * 4;
        fbbar.mmio_write(off, 4, 0xFF1E140A, &mut ctx(&mut irq, &mut mem)); // LE bytes [0A,14,1E,FF] = B=10,G=20,R=30
        let mut fb = Framebuffer::new(640, 400);
        state.lock().unwrap().render(&mut fb);
        assert_eq!((fb.width, fb.height), (320, 200));
        assert_eq!(fb.pixel(5, 7), [30, 20, 10, 255]);
    }

    #[test]
    fn vbe_16bpp_conversion() {
        let state = Arc::new(Mutex::new(VgaState::new()));
        {
            let mut st = state.lock().unwrap();
            st.dispi[DISPI_XRES] = 2;
            st.dispi[DISPI_YRES] = 1;
            st.dispi[DISPI_BPP] = 16;
            st.dispi[DISPI_ENABLE] = 1;
            // 0xF800 = pure red in RGB565 at pixel 0.
            st.vbe_fb[0] = 0x00;
            st.vbe_fb[1] = 0xF8;
        }
        let mut fb = Framebuffer::new(640, 400);
        state.lock().unwrap().render(&mut fb);
        assert_eq!(fb.pixel(0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn vga_reset_clears_vram_and_dispi_registers() {
        let mut st = VgaState::new();
        st.dispi[DISPI_XRES] = 800;
        st.dispi[DISPI_YRES] = 600;
        st.dispi[DISPI_ENABLE] = 1;
        st.vbe_fb[0] = 0xAA;
        st.text_ram[0] = b'Z';
        st.misc = 0x11;
        st.reset();
        assert!(!st.vbe_enabled());
        assert_eq!(st.dispi[DISPI_XRES], 0);
        assert_eq!(st.vbe_fb[0], 0);
        assert_eq!(st.text_ram[0], 0);
        assert_eq!(st.misc, 0x63);
        assert!(st.dirty);
    }
}
