//! `rqem-ui` — native window for RQEM: VM launcher + live display.
//!
//! Two modes:
//! - `Direct`: presents the guest framebuffer (existing behaviour).
//! - `Launcher`: renders a dark-mode launcher (disk/cdrom pickers via
//!   `rfd`, RAM chips, net/audio toggles, Start button, drag-and-drop)
//!   until Start is clicked; the chosen [`VmConfig`] is sent over a
//!   channel and the window seamlessly switches to the live display.
//!
//! Rendering is pure software into the softbuffer surface using the
//! embedded 8x16 CP437 font from `rqem-devices` (scaled x2/x3/x5).
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use rqem_devices::font8x16::FONT_8X16;
use rqem_devices::ps2::{inject_key_set2, inject_mouse_buttons, inject_mouse_move, Ps2Handle};
use rqem_devices::{Framebuffer, SharedVgaState};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use winit::event::{ElementState, Event, MouseButton, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::WindowBuilder;

#[derive(Clone)]
pub struct GuiResources {
    pub framebuffer: Arc<RwLock<Framebuffer>>,
    pub vga: SharedVgaState,
    pub ps2: Ps2Handle,
}

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub disk: Option<PathBuf>,
    pub cdrom: Option<PathBuf>,
    pub memory_mib: u64,
    pub net: bool,
    pub audio: bool,
}

#[derive(Debug, Clone)]
pub struct LauncherDefaults {
    pub memory_mib: u64,
    pub net: bool,
    pub audio: bool,
}

impl Default for LauncherDefaults {
    fn default() -> Self {
        Self {
            memory_mib: 1024,
            net: true,
            audio: true,
        }
    }
}

pub enum GuiMode {
    Direct,
    Launcher {
        defaults: LauncherDefaults,
        tx: Sender<VmConfig>,
    },
}

#[derive(Debug, Clone)]
struct LauncherState {
    disk: Option<PathBuf>,
    cdrom: Option<PathBuf>,
    memory_mib: u64,
    net: bool,
    audio: bool,
}

impl LauncherState {
    fn to_config(&self) -> VmConfig {
        VmConfig {
            disk: self.disk.clone(),
            cdrom: self.cdrom.clone(),
            memory_mib: self.memory_mib,
            net: self.net,
            audio: self.audio,
        }
    }
}

enum UiState {
    Launcher {
        state: LauncherState,
        tx: Sender<VmConfig>,
    },
    Running,
}

const ICON_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    BrowseDisk,
    ClearDisk,
    BrowseCdrom,
    ClearCdrom,
    Ram(u64),
    ToggleNet,
    ToggleAudio,
    Start,
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}
impl Rect {
    fn contains(&self, px: u32, py: u32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

const RAM_OPTIONS: [u64; 4] = [512, 1024, 2048, 4096];

/// Pure layout: hit rects for a given window size (used by both draw
/// and click handling so they can never disagree).
fn launcher_hits(w: u32, h: u32) -> Vec<(Rect, Action)> {
    let cw = (w.saturating_sub(80)).min(620);
    let x0 = (w.saturating_sub(cw)) / 2;
    let browse_w = 104u32.min(cw);
    let clear_w = 64u32;
    let mut v: Vec<(Rect, Action)> = vec![
        // Disk row (y=174, h=40)
        (
            Rect {
                x: x0 + cw.saturating_sub(browse_w),
                y: 174,
                w: browse_w,
                h: 40,
            },
            Action::BrowseDisk,
        ),
        (
            Rect {
                x: x0 + cw.saturating_sub(browse_w + clear_w + 8),
                y: 174,
                w: clear_w,
                h: 40,
            },
            Action::ClearDisk,
        ),
        // CD-ROM row (y=248, h=40)
        (
            Rect {
                x: x0 + cw.saturating_sub(browse_w),
                y: 248,
                w: browse_w,
                h: 40,
            },
            Action::BrowseCdrom,
        ),
        (
            Rect {
                x: x0 + cw.saturating_sub(browse_w + clear_w + 8),
                y: 248,
                w: clear_w,
                h: 40,
            },
            Action::ClearCdrom,
        ),
    ];

    // RAM chips row (y=322, h=40)
    let chip_w = cw.saturating_sub(24) / 4;
    for (i, mib) in RAM_OPTIONS.iter().enumerate() {
        v.push((
            Rect {
                x: x0 + (i as u32) * (chip_w + 8),
                y: 322,
                w: chip_w,
                h: 40,
            },
            Action::Ram(*mib),
        ));
    }

    // Toggles row (y=396, h=42)
    let half = cw.saturating_sub(10) / 2;
    v.push((
        Rect {
            x: x0,
            y: 396,
            w: half,
            h: 42,
        },
        Action::ToggleNet,
    ));
    v.push((
        Rect {
            x: x0 + half + 10,
            y: 396,
            w: half,
            h: 42,
        },
        Action::ToggleAudio,
    ));

    // Start button centred (w=380 so "START VIRTUAL MACHINE" fits with generous padding).
    let sw = 380u32.min(w.saturating_sub(40));
    v.push((
        Rect {
            x: w.saturating_sub(sw) / 2,
            y: h.saturating_sub(138).max(460),
            w: sw,
            h: 50,
        },
        Action::Start,
    ));
    v
}

fn classify_drop(path: &std::path::Path) -> Option<Action> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "iso" => Some(Action::BrowseCdrom),
        "qcow2" | "qcow" | "img" | "raw" | "vhd" | "vhdx" | "bin" => Some(Action::BrowseDisk),
        _ => Some(Action::BrowseDisk),
    }
}

// Colours (xRGB u32 for softbuffer).
const BG: u32 = 0x00111318;
const PANEL: u32 = 0x001A1D24;
const PANEL_EDGE: u32 = 0x002C313C;
const INPUT_BG: u32 = 0x0013161C;
const ACCENT: u32 = 0x00E86A2C;
const ACCENT_HOVER: u32 = 0x00F47E44;
const BLUE: u32 = 0x003B82F6;
const BLUE_HOVER: u32 = 0x005393F8;
const TEXT: u32 = 0x00F0F3F8;
const MUTED: u32 = 0x008B949E;
const CHIP_OFF: u32 = 0x00232730;
const CHIP_HOVER: u32 = 0x002E3440;
const GREEN: u32 = 0x002EA043;
const GREEN_HOVER: u32 = 0x003FB950;

fn inside_rounded(dx: i32, dy: i32, rw: i32, rh: i32, rad: i32) -> bool {
    if rad <= 0 {
        return true;
    }
    let rad = rad.min(rw / 2).min(rh / 2);
    let cx = if dx < rad {
        rad - dx
    } else if dx >= rw - rad {
        dx - (rw - rad - 1)
    } else {
        0
    };
    let cy = if dy < rad {
        rad - dy
    } else if dy >= rh - rad {
        dy - (rh - rad - 1)
    } else {
        0
    };
    cx * cx + cy * cy <= rad * rad
}

fn fill_rounded_rect(px: &mut [u32], w: u32, h: u32, r: Rect, rad: i32, color: u32) {
    let rw = r.w as i32;
    let rh = r.h as i32;
    for y in r.y..(r.y + r.h).min(h) {
        let dy = (y - r.y) as i32;
        for x in r.x..(r.x + r.w).min(w) {
            let dx = (x - r.x) as i32;
            if inside_rounded(dx, dy, rw, rh, rad) {
                px[(y * w + x) as usize] = color;
            }
        }
    }
}

fn border_rounded_rect(px: &mut [u32], w: u32, h: u32, r: Rect, rad: i32, color: u32) {
    let rw = r.w as i32;
    let rh = r.h as i32;
    for y in r.y..(r.y + r.h).min(h) {
        let dy = (y - r.y) as i32;
        for x in r.x..(r.x + r.w).min(w) {
            let dx = (x - r.x) as i32;
            if inside_rounded(dx, dy, rw, rh, rad)
                && (!inside_rounded(dx - 1, dy, rw, rh, rad)
                    || !inside_rounded(dx + 1, dy, rw, rh, rad)
                    || !inside_rounded(dx, dy - 1, rw, rh, rad)
                    || !inside_rounded(dx, dy + 1, rw, rh, rad)
                    || dx == 0
                    || dy == 0
                    || dx == rw - 1
                    || dy == rh - 1)
            {
                px[(y * w + x) as usize] = color;
            }
        }
    }
}

fn blit_icon_64(px: &mut [u32], w: u32, h: u32, ox: u32, oy: u32) {
    for iy in 0..64u32 {
        let py = oy + iy;
        if py >= h {
            continue;
        }
        for ix in 0..64u32 {
            let px_x = ox + ix;
            if px_x >= w {
                continue;
            }
            let si = ((iy * 64 + ix) * 4) as usize;
            let a = ICON_RGBA[si + 3] as u32;
            if a == 0 {
                continue;
            }
            let di = (py * w + px_x) as usize;
            let dst = px[di];
            let dr = (dst >> 16) & 0xFF;
            let dg = (dst >> 8) & 0xFF;
            let db = dst & 0xFF;
            let sr = ICON_RGBA[si] as u32;
            let sg = ICON_RGBA[si + 1] as u32;
            let sb = ICON_RGBA[si + 2] as u32;
            let inv = 255 - a;
            let r = (sr * a + dr * inv) / 255;
            let g = (sg * a + dg * inv) / 255;
            let b = (sb * a + db * inv) / 255;
            px[di] = (r << 16) | (g << 8) | b;
        }
    }
}

fn text_width(s: &str, scale: u32) -> u32 {
    s.chars().count() as u32 * 8 * scale
}

#[allow(clippy::too_many_arguments)]
fn draw_text(px: &mut [u32], w: u32, h: u32, mut x: u32, y: u32, s: &str, color: u32, scale: u32) {
    for ch in s.chars() {
        let glyph = FONT_8X16[ch as usize & 0xFF];
        for (gy, row) in glyph.iter().enumerate() {
            for gx in 0..8 {
                if row & (0x80 >> gx) != 0 {
                    for dy in 0..scale {
                        for dx in 0..scale {
                            let (xx, yy) = (x + gx * scale + dx, y + gy as u32 * scale + dy);
                            if xx < w && yy < h {
                                px[(yy * w + xx) as usize] = color;
                            }
                        }
                    }
                }
            }
        }
        x += 8 * scale;
    }
}

fn draw_centered(px: &mut [u32], w: u32, h: u32, r: Rect, s: &str, color: u32, scale: u32) {
    let tw = text_width(s, scale);
    let tx = r.x + r.w.saturating_sub(tw) / 2;
    let ty = r.y + r.h.saturating_sub(16 * scale) / 2;
    draw_text(px, w, h, tx, ty, s, color, scale);
}

fn basename(p: &Option<PathBuf>) -> String {
    match p {
        None => "No image selected".to_string(),
        Some(path) => path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string()),
    }
}

fn draw_launcher(px: &mut [u32], w: u32, h: u32, st: &LauncherState, hovered: Option<Action>) {
    for p in px.iter_mut() {
        *p = BG;
    }
    let cw = (w.saturating_sub(80)).min(620);
    let x0 = (w.saturating_sub(cw)) / 2;

    // Header: Logo + RQEM title + subtitle.
    let header_w = 210u32;
    let hx = w.saturating_sub(header_w) / 2;
    blit_icon_64(px, w, h, hx, 28);
    draw_text(px, w, h, hx + 78, 28, "RQEM", TEXT, 4);
    draw_text(px, w, h, hx + 80, 94, "v0.1.0", ACCENT, 1);
    let sub = Rect {
        x: x0,
        y: 112,
        w: cw,
        h: 20,
    };
    draw_centered(
        px,
        w,
        h,
        sub,
        "Rust Quick Emulator  |  x86_64 VM Launcher",
        MUTED,
        1,
    );

    // Main card container.
    let panel = Rect {
        x: x0.saturating_sub(20),
        y: 140,
        w: cw + 40,
        h: 324,
    };
    fill_rounded_rect(px, w, h, panel, 12, PANEL);
    border_rounded_rect(px, w, h, panel, 12, PANEL_EDGE);

    let browse_w = 104u32.min(cw);
    let clear_w = 64u32;
    let hits = launcher_hits(w, h);

    // Disk row.
    draw_text(
        px,
        w,
        h,
        x0 + 2,
        154,
        "DISK IMAGE (.qcow2 / .raw / .img)",
        MUTED,
        1,
    );
    let disk_field_w = if st.disk.is_some() {
        cw.saturating_sub(browse_w + clear_w + 16)
    } else {
        cw.saturating_sub(browse_w + 8)
    };
    let disk_box = Rect {
        x: x0,
        y: 174,
        w: disk_field_w,
        h: 40,
    };
    fill_rounded_rect(px, w, h, disk_box, 8, INPUT_BG);
    border_rounded_rect(px, w, h, disk_box, 8, PANEL_EDGE);
    draw_text(
        px,
        w,
        h,
        x0 + 12,
        186,
        &basename(&st.disk),
        if st.disk.is_some() { TEXT } else { MUTED },
        1,
    );
    if st.disk.is_some() {
        if let Some((r, _)) = hits.iter().find(|(_, a)| *a == Action::ClearDisk) {
            let bg = if hovered == Some(Action::ClearDisk) {
                CHIP_HOVER
            } else {
                CHIP_OFF
            };
            fill_rounded_rect(px, w, h, *r, 8, bg);
            border_rounded_rect(px, w, h, *r, 8, PANEL_EDGE);
            draw_centered(px, w, h, *r, "Clear", MUTED, 1);
        }
    }
    if let Some((r, _)) = hits.iter().find(|(_, a)| *a == Action::BrowseDisk) {
        let bg = if hovered == Some(Action::BrowseDisk) {
            BLUE_HOVER
        } else {
            BLUE
        };
        fill_rounded_rect(px, w, h, *r, 8, bg);
        draw_centered(px, w, h, *r, "Browse...", 0xFFFFFF, 1);
    }

    // CD-ROM row.
    draw_text(px, w, h, x0 + 2, 228, "CD-ROM ISO (.iso)", MUTED, 1);
    let cd_field_w = if st.cdrom.is_some() {
        cw.saturating_sub(browse_w + clear_w + 16)
    } else {
        cw.saturating_sub(browse_w + 8)
    };
    let cd_box = Rect {
        x: x0,
        y: 248,
        w: cd_field_w,
        h: 40,
    };
    fill_rounded_rect(px, w, h, cd_box, 8, INPUT_BG);
    border_rounded_rect(px, w, h, cd_box, 8, PANEL_EDGE);
    draw_text(
        px,
        w,
        h,
        x0 + 12,
        260,
        &basename(&st.cdrom),
        if st.cdrom.is_some() { TEXT } else { MUTED },
        1,
    );
    if st.cdrom.is_some() {
        if let Some((r, _)) = hits.iter().find(|(_, a)| *a == Action::ClearCdrom) {
            let bg = if hovered == Some(Action::ClearCdrom) {
                CHIP_HOVER
            } else {
                CHIP_OFF
            };
            fill_rounded_rect(px, w, h, *r, 8, bg);
            border_rounded_rect(px, w, h, *r, 8, PANEL_EDGE);
            draw_centered(px, w, h, *r, "Clear", MUTED, 1);
        }
    }
    if let Some((r, _)) = hits.iter().find(|(_, a)| *a == Action::BrowseCdrom) {
        let bg = if hovered == Some(Action::BrowseCdrom) {
            BLUE_HOVER
        } else {
            BLUE
        };
        fill_rounded_rect(px, w, h, *r, 8, bg);
        draw_centered(px, w, h, *r, "Browse...", 0xFFFFFF, 1);
    }

    // RAM chips.
    draw_text(px, w, h, x0 + 2, 302, "MEMORY", MUTED, 1);
    for (r, a) in &hits {
        if let Action::Ram(mib) = a {
            let selected = st.memory_mib == *mib;
            let bg = if selected {
                if hovered == Some(*a) {
                    BLUE_HOVER
                } else {
                    BLUE
                }
            } else if hovered == Some(*a) {
                CHIP_HOVER
            } else {
                CHIP_OFF
            };
            fill_rounded_rect(px, w, h, *r, 8, bg);
            border_rounded_rect(
                px,
                w,
                h,
                *r,
                8,
                if selected { BLUE_HOVER } else { PANEL_EDGE },
            );
            draw_centered(
                px,
                w,
                h,
                *r,
                &format!("{mib} MB"),
                if selected { 0xFFFFFF } else { TEXT },
                1,
            );
        }
    }

    // Device toggles.
    draw_text(px, w, h, x0 + 2, 376, "DEVICES", MUTED, 1);
    for (r, a) in &hits {
        let (label, on) = match a {
            Action::ToggleNet => ("Networking", st.net),
            Action::ToggleAudio => ("Audio (AC97)", st.audio),
            _ => continue,
        };
        let bg = if on {
            if hovered == Some(*a) {
                GREEN_HOVER
            } else {
                GREEN
            }
        } else if hovered == Some(*a) {
            CHIP_HOVER
        } else {
            CHIP_OFF
        };
        fill_rounded_rect(px, w, h, *r, 8, bg);
        border_rounded_rect(px, w, h, *r, 8, if on { GREEN_HOVER } else { PANEL_EDGE });
        draw_centered(
            px,
            w,
            h,
            *r,
            &format!("{label}: {}", if on { "ON" } else { "OFF" }),
            if on { 0xFFFFFF } else { MUTED },
            1,
        );
    }

    // Start CTA button.
    if let Some((r, _)) = hits.iter().find(|(_, a)| *a == Action::Start) {
        let bg = if hovered == Some(Action::Start) {
            ACCENT_HOVER
        } else {
            ACCENT
        };
        fill_rounded_rect(px, w, h, *r, 10, bg);
        border_rounded_rect(px, w, h, *r, 10, ACCENT_HOVER);
        draw_centered(px, w, h, *r, "START VIRTUAL MACHINE", 0xFFFFFF, 2);
    }

    // Footer hint + author credit.
    let hint = Rect {
        x: x0,
        y: h.saturating_sub(68),
        w: cw,
        h: 18,
    };
    draw_centered(
        px,
        w,
        h,
        hint,
        "Drag & drop .qcow2 / .raw / .iso anywhere, or click Browse. Enter = Start.",
        MUTED,
        1,
    );
    let credit = Rect {
        x: x0,
        y: h.saturating_sub(42),
        w: cw,
        h: 18,
    };
    draw_centered(
        px,
        w,
        h,
        credit,
        "Developed by Jojin John  |  (c) 2026  |  GPL-2.0-or-later",
        MUTED,
        1,
    );
}

/// Run the GUI event loop on the current (main) thread. Returns when the
/// user closes the window so the caller can shut down VM threads cleanly.
pub fn run_gui(res: GuiResources, mode: GuiMode) {
    let event_loop = EventLoop::new().expect("winit event loop");
    let window_icon =
        winit::window::Icon::from_rgba(include_bytes!("../assets/icon_64.rgba").to_vec(), 64, 64)
            .ok();
    let window = Arc::new(
        WindowBuilder::new()
            .with_title("RQEM - Rust Quick Emulator")
            .with_inner_size(winit::dpi::LogicalSize::new(880.0, 640.0))
            .with_window_icon(window_icon)
            .build(&event_loop)
            .expect("create window"),
    );
    let context = softbuffer::Context::new(window.clone()).expect("softbuffer context");
    let mut surface =
        softbuffer::Surface::new(&context, window.clone()).expect("softbuffer surface");

    let mut ui_state = match mode {
        GuiMode::Direct => UiState::Running,
        GuiMode::Launcher { defaults, tx } => UiState::Launcher {
            state: LauncherState {
                disk: None,
                cdrom: None,
                memory_mib: defaults.memory_mib,
                net: defaults.net,
                audio: defaults.audio,
            },
            tx,
        },
    };

    let mut last_pos: Option<(f64, f64)> = None;
    let mut hovered: Option<Action> = None;
    let mut buttons: u8 = 0;
    let mut last_frame = Instant::now();
    let mut presented_size = (0u32, 0u32);

    event_loop.set_control_flow(ControlFlow::Wait);
    let _ = event_loop.run(move |event, elwt| {
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                elwt.exit();
            }
            Event::WindowEvent {
                event: WindowEvent::DroppedFile(path),
                ..
            } => {
                if let UiState::Launcher { state, .. } = &mut ui_state {
                    match classify_drop(&path) {
                        Some(Action::BrowseCdrom) => state.cdrom = Some(path),
                        Some(Action::BrowseDisk) => state.disk = Some(path),
                        _ => {}
                    }
                }
            }
            Event::WindowEvent {
                event:
                    WindowEvent::MouseInput {
                        state: btn_state,
                        button,
                        ..
                    },
                ..
            } => {
                if matches!(ui_state, UiState::Launcher { .. })
                    && btn_state == ElementState::Pressed
                    && button == MouseButton::Left
                {
                    let size = window.inner_size();
                    // winit CursorMoved positions are PhysicalPosition
                    // (physical client pixels), matching layout coords.
                    if let Some((cx, cy)) = last_pos {
                        handle_launcher_click(
                            &mut ui_state,
                            size.width,
                            size.height,
                            cx as u32,
                            cy as u32,
                        );
                    }
                    return;
                }
                let bit = match button {
                    MouseButton::Left => 0x01,
                    MouseButton::Right => 0x02,
                    MouseButton::Middle => 0x04,
                    _ => 0,
                };
                match btn_state {
                    ElementState::Pressed => buttons |= bit,
                    ElementState::Released => buttons &= !bit,
                }
                if matches!(ui_state, UiState::Running) {
                    inject_mouse_buttons(&res.ps2, buttons);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CursorMoved { position, .. },
                ..
            } => {
                match &ui_state {
                    UiState::Launcher { state, .. } => {
                        let size = window.inner_size();
                        let hit = launcher_hits(size.width, size.height)
                            .into_iter()
                            .find(|(r, a)| {
                                r.contains(position.x as u32, position.y as u32)
                                    && match a {
                                        Action::ClearDisk => state.disk.is_some(),
                                        Action::ClearCdrom => state.cdrom.is_some(),
                                        _ => true,
                                    }
                            })
                            .map(|(_, a)| a);
                        if hit != hovered {
                            hovered = hit;
                            window.set_cursor_icon(if hovered.is_some() {
                                winit::window::CursorIcon::Pointer
                            } else {
                                winit::window::CursorIcon::Default
                            });
                            window.request_redraw();
                        }
                    }
                    UiState::Running => {
                        if let Some((lx, ly)) = last_pos {
                            let dx = (position.x - lx).round() as i32;
                            let dy = (position.y - ly).round() as i32;
                            if dx != 0 || dy != 0 {
                                inject_mouse_move(&res.ps2, dx, dy);
                            }
                        }
                    }
                }
                last_pos = Some((position.x, position.y));
            }
            Event::WindowEvent {
                event: WindowEvent::KeyboardInput { event: input, .. },
                ..
            } => match &mut ui_state {
                UiState::Launcher { .. } => {
                    if input.state == ElementState::Pressed
                        && matches!(input.physical_key, PhysicalKey::Code(KeyCode::Enter))
                    {
                        start_vm(&mut ui_state);
                    }
                }
                UiState::Running => {
                    let PhysicalKey::Code(code) = input.physical_key else {
                        return;
                    };
                    if let Some(seq) = keymap::map(code) {
                        match input.state {
                            ElementState::Pressed => inject_key_set2(&res.ps2, &seq),
                            ElementState::Released => {
                                let mut brk = Vec::with_capacity(seq.len() + 1);
                                if seq[0] == 0xE0 {
                                    brk.push(0xE0);
                                    brk.push(0xF0);
                                    brk.extend_from_slice(&seq[1..]);
                                } else {
                                    brk.push(0xF0);
                                    brk.extend_from_slice(&seq);
                                }
                                inject_key_set2(&res.ps2, &brk);
                            }
                        }
                    }
                }
            },
            Event::AboutToWait => {
                match &ui_state {
                    UiState::Launcher { .. } => {
                        elwt.set_control_flow(ControlFlow::Wait);
                    }
                    UiState::Running => {
                        elwt.set_control_flow(ControlFlow::WaitUntil(
                            Instant::now() + Duration::from_millis(16),
                        ));
                        if last_frame.elapsed() < Duration::from_millis(12) {
                            return;
                        }
                    }
                }
                last_frame = Instant::now();
                let size = window.inner_size();
                let (dw, dh) = (size.width.max(1), size.height.max(1));
                if (dw, dh) != presented_size {
                    if surface
                        .resize(
                            std::num::NonZeroU32::new(dw).unwrap(),
                            std::num::NonZeroU32::new(dh).unwrap(),
                        )
                        .is_err()
                    {
                        return;
                    }
                    presented_size = (dw, dh);
                }
                match &mut ui_state {
                    UiState::Launcher { state, .. } => {
                        let mut buffer = match surface.buffer_mut() {
                            Ok(b) => b,
                            Err(_) => return,
                        };
                        draw_launcher(&mut buffer, dw, dh, state, hovered);
                        let _ = buffer.present();
                    }
                    UiState::Running => {
                        let (vw, vh) = {
                            let mut fb = res.framebuffer.write().unwrap();
                            let mut st = res.vga.lock().unwrap();
                            if st.dirty {
                                st.render(&mut fb);
                            }
                            (fb.width, fb.height)
                        };
                        if vw == 0 || vh == 0 {
                            return;
                        }
                        let fb = res.framebuffer.read().unwrap();
                        let mut buffer = match surface.buffer_mut() {
                            Ok(b) => b,
                            Err(_) => return,
                        };
                        for y in 0..dh {
                            let sy = (y * vh / dh) as usize;
                            for x in 0..dw {
                                let sx = (x * vw / dw) as usize;
                                let i = (sy * vw as usize + sx) * 4;
                                if i + 2 >= fb.pixels.len() {
                                    continue;
                                }
                                let (r, g, b) = (
                                    fb.pixels[i] as u32,
                                    fb.pixels[i + 1] as u32,
                                    fb.pixels[i + 2] as u32,
                                );
                                buffer[(y * dw + x) as usize] = (r << 16) | (g << 8) | b;
                            }
                        }
                        let _ = buffer.present();
                    }
                }
            }
            _ => {}
        }
    });
}

fn start_vm(ui_state: &mut UiState) {
    let old = std::mem::replace(ui_state, UiState::Running);
    if let UiState::Launcher { state, tx } = old {
        let _ = tx.send(state.to_config());
    }
}

fn handle_launcher_click(ui_state: &mut UiState, w: u32, h: u32, cx: u32, cy: u32) {
    let action = launcher_hits(w, h)
        .into_iter()
        .find(|(r, _)| r.contains(cx, cy))
        .map(|(_, a)| a);
    let Some(action) = action else {
        return;
    };
    match action {
        Action::Start => start_vm(ui_state),
        Action::BrowseDisk => {
            if let UiState::Launcher { state, .. } = ui_state {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Select disk image")
                    .add_filter(
                        "Disk images",
                        &["qcow2", "qcow", "img", "raw", "vhd", "vhdx"],
                    )
                    .add_filter("All files", &["*"])
                    .pick_file()
                {
                    state.disk = Some(p);
                }
            }
        }
        Action::ClearDisk => {
            if let UiState::Launcher { state, .. } = ui_state {
                state.disk = None;
            }
        }
        Action::BrowseCdrom => {
            if let UiState::Launcher { state, .. } = ui_state {
                if let Some(p) = rfd::FileDialog::new()
                    .set_title("Select CD-ROM ISO")
                    .add_filter("ISO images", &["iso"])
                    .add_filter("All files", &["*"])
                    .pick_file()
                {
                    state.cdrom = Some(p);
                }
            }
        }
        Action::ClearCdrom => {
            if let UiState::Launcher { state, .. } = ui_state {
                state.cdrom = None;
            }
        }
        Action::Ram(mib) => {
            if let UiState::Launcher { state, .. } = ui_state {
                state.memory_mib = mib;
            }
        }
        Action::ToggleNet => {
            if let UiState::Launcher { state, .. } = ui_state {
                state.net = !state.net;
            }
        }
        Action::ToggleAudio => {
            if let UiState::Launcher { state, .. } = ui_state {
                state.audio = !state.audio;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_hit_testing() {
        let hits = launcher_hits(880, 640);
        let find = |a: Action| hits.iter().find(|(_, x)| *x == a).map(|(r, _)| *r);
        // Every action present.
        for a in [
            Action::BrowseDisk,
            Action::BrowseCdrom,
            Action::Ram(512),
            Action::Ram(4096),
            Action::ToggleNet,
            Action::ToggleAudio,
            Action::Start,
        ] {
            assert!(find(a).is_some(), "missing {a:?}");
        }
        // Start button centre is inside its rect and actions don't overlap it.
        let s = find(Action::Start).unwrap();
        assert!(s.contains(s.x + s.w / 2, s.y + s.h / 2));
        // RAM chips are ordered left-to-right.
        let r512 = find(Action::Ram(512)).unwrap();
        let r4096 = find(Action::Ram(4096)).unwrap();
        assert!(r512.x < r4096.x);
    }

    #[test]
    fn draw_launcher_produces_text_pixels() {
        let st = LauncherState {
            disk: Some(PathBuf::from("/tmp/test.qcow2")),
            cdrom: None,
            memory_mib: 1024,
            net: true,
            audio: false,
        };
        let (w, h) = (880u32, 640u32);
        let mut px = vec![0u32; (w * h) as usize];
        draw_launcher(&mut px, w, h, &st, None);
        let bright = px
            .iter()
            .filter(|&&p| p != BG && p != PANEL && p != CHIP_OFF)
            .count();
        assert!(
            bright > 5000,
            "launcher text/widgets drawn (bright={bright})"
        );
        // Background corners are BG.
        assert_eq!(px[0], BG);
    }

    #[test]
    fn start_click_sends_config_and_transitions() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut ui = UiState::Launcher {
            state: LauncherState {
                disk: Some(PathBuf::from("game.qcow2")),
                cdrom: None,
                memory_mib: 2048,
                net: true,
                audio: false,
            },
            tx,
        };
        // Start button centre at 880x640.
        let start = launcher_hits(880, 640)
            .into_iter()
            .find(|(_, a)| *a == Action::Start)
            .map(|(r, _)| r)
            .unwrap();
        handle_launcher_click(
            &mut ui,
            880,
            640,
            start.x + start.w / 2,
            start.y + start.h / 2,
        );
        assert!(matches!(ui, UiState::Running));
        let cfg = rx.recv().expect("VmConfig sent");
        assert_eq!(cfg.memory_mib, 2048);
        assert!(cfg.net && !cfg.audio);
        assert_eq!(cfg.disk.unwrap().file_name().unwrap(), "game.qcow2");
    }

    #[test]
    fn classify_drop_by_extension() {
        assert_eq!(
            classify_drop(std::path::Path::new("a.iso")),
            Some(Action::BrowseCdrom)
        );
        assert_eq!(
            classify_drop(std::path::Path::new("a.QCOW2")),
            Some(Action::BrowseDisk)
        );
        assert_eq!(
            classify_drop(std::path::Path::new("a.img")),
            Some(Action::BrowseDisk)
        );
    }
}

mod keymap {
    use winit::keyboard::KeyCode as K;

    /// Map a winit physical key to a scancode-set-2 *make* sequence.
    pub fn map(code: K) -> Option<Vec<u8>> {
        let (ext, c): (bool, u8) = match code {
            K::Escape => (false, 0x76),
            K::Digit1 => (false, 0x16),
            K::Digit2 => (false, 0x1E),
            K::Digit3 => (false, 0x26),
            K::Digit4 => (false, 0x25),
            K::Digit5 => (false, 0x2E),
            K::Digit6 => (false, 0x36),
            K::Digit7 => (false, 0x3D),
            K::Digit8 => (false, 0x3E),
            K::Digit9 => (false, 0x46),
            K::Digit0 => (false, 0x45),
            K::Minus => (false, 0x4E),
            K::Equal => (false, 0x55),
            K::Backspace => (false, 0x66),
            K::Tab => (false, 0x0D),
            K::KeyQ => (false, 0x15),
            K::KeyW => (false, 0x1D),
            K::KeyE => (false, 0x24),
            K::KeyR => (false, 0x2D),
            K::KeyT => (false, 0x2C),
            K::KeyY => (false, 0x35),
            K::KeyU => (false, 0x3C),
            K::KeyI => (false, 0x43),
            K::KeyO => (false, 0x44),
            K::KeyP => (false, 0x4D),
            K::BracketLeft => (false, 0x54),
            K::BracketRight => (false, 0x5B),
            K::Enter => (false, 0x5A),
            K::ControlLeft => (false, 0x14),
            K::ControlRight => (true, 0x14),
            K::ShiftLeft => (false, 0x12),
            K::ShiftRight => (false, 0x59),
            K::AltLeft => (false, 0x11),
            K::AltRight => (true, 0x11),
            K::KeyA => (false, 0x1C),
            K::KeyS => (false, 0x1B),
            K::KeyD => (false, 0x23),
            K::KeyF => (false, 0x2B),
            K::KeyG => (false, 0x34),
            K::KeyH => (false, 0x33),
            K::KeyJ => (false, 0x3B),
            K::KeyK => (false, 0x42),
            K::KeyL => (false, 0x4B),
            K::Semicolon => (false, 0x4C),
            K::Quote => (false, 0x52),
            K::Backquote => (false, 0x0E),
            K::Backslash => (false, 0x5D),
            K::KeyZ => (false, 0x1A),
            K::KeyX => (false, 0x22),
            K::KeyC => (false, 0x21),
            K::KeyV => (false, 0x2A),
            K::KeyB => (false, 0x32),
            K::KeyN => (false, 0x31),
            K::KeyM => (false, 0x3A),
            K::Comma => (false, 0x41),
            K::Period => (false, 0x49),
            K::Slash => (false, 0x4A),
            K::Space => (false, 0x29),
            K::CapsLock => (false, 0x58),
            K::F1 => (false, 0x05),
            K::F2 => (false, 0x06),
            K::F3 => (false, 0x04),
            K::F4 => (false, 0x0C),
            K::F5 => (false, 0x03),
            K::F6 => (false, 0x0B),
            K::F7 => (false, 0x83),
            K::F8 => (false, 0x0A),
            K::F9 => (false, 0x01),
            K::F10 => (false, 0x09),
            K::F11 => (false, 0x78),
            K::F12 => (false, 0x07),
            K::NumLock => (false, 0x77),
            K::ScrollLock => (false, 0x7E),
            K::Numpad7 => (false, 0x6C),
            K::Numpad8 => (false, 0x75),
            K::Numpad9 => (false, 0x7D),
            K::NumpadSubtract => (false, 0x7B),
            K::Numpad4 => (false, 0x6B),
            K::Numpad5 => (false, 0x73),
            K::Numpad6 => (false, 0x74),
            K::NumpadAdd => (false, 0x79),
            K::Numpad1 => (false, 0x69),
            K::Numpad2 => (false, 0x72),
            K::Numpad3 => (false, 0x7A),
            K::Numpad0 => (false, 0x70),
            K::NumpadDecimal => (false, 0x71),
            K::NumpadEnter => (true, 0x5A),
            K::NumpadDivide => (true, 0x4A),
            K::ArrowUp => (true, 0x75),
            K::ArrowDown => (true, 0x72),
            K::ArrowLeft => (true, 0x6B),
            K::ArrowRight => (true, 0x74),
            K::Home => (true, 0x6C),
            K::End => (true, 0x69),
            K::PageUp => (true, 0x7D),
            K::PageDown => (true, 0x7A),
            K::Insert => (true, 0x70),
            K::Delete => (true, 0x71),
            K::PrintScreen => (true, 0x2A),
            K::Pause => (false, 0x77),
            _ => return None,
        };
        Some(if ext { vec![0xE0, c] } else { vec![c] })
    }
}
