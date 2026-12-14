//! `rqem-ui` — native workstation GUI for RQEM (`eframe` / `egui`).
//!
//! Two modes:
//! - `Direct`: presents the live guest VGA framebuffer with PS/2 keyboard & mouse forwarding.
//! - `Launcher`: full workstation-style dark UI (toolbar, VM profiles sidebar,
//!   live/powered-off preview stage, Hardware Configuration card, drag-and-drop,
//!   Settings & About dialogs, and status bar).
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use eframe::egui::{self, Color32, ColorImage, RichText, Rounding, Stroke, TextureHandle, Vec2};
use rqem_devices::ps2::{inject_key_set2, inject_mouse_buttons, inject_mouse_move, Ps2Handle};
use rqem_devices::{Framebuffer, SharedVgaState};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const ICON_RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");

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
        stop_vm: Arc<AtomicBool>,
        accel_label: String,
    },
}

#[derive(Debug, Clone)]
struct VmProfile {
    name: String,
    badge: &'static str,
    disk: Option<PathBuf>,
    cdrom: Option<PathBuf>,
    memory_mib: u64,
    net: bool,
    audio: bool,
}

impl VmProfile {
    fn to_config(&self) -> VmConfig {
        VmConfig {
            disk: self.disk.clone(),
            cdrom: self.cdrom.clone(),
            memory_mib: self.memory_mib,
            net: self.net,
            audio: self.audio,
        }
    }

    fn status_hint(&self) -> &'static str {
        if self.disk.is_some() || self.cdrom.is_some() {
            "Ready to Boot"
        } else {
            "Powered Off"
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PowerState {
    PoweredOff,
    Running,
}

fn classify_drop(path: &std::path::Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    ext == "iso"
}

fn basename(p: &Option<PathBuf>, empty: &str) -> String {
    match p {
        None => empty.to_string(),
        Some(path) => path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string()),
    }
}

fn load_window_icon() -> Option<egui::IconData> {
    Some(egui::IconData {
        rgba: ICON_RGBA.to_vec(),
        width: 64,
        height: 64,
    })
}

fn apply_workstation_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(0x16, 0x18, 0x1E);
    visuals.panel_fill = Color32::from_rgb(0x16, 0x18, 0x1E);
    visuals.extreme_bg_color = Color32::from_rgb(0x0E, 0x10, 0x14);
    visuals.faint_bg_color = Color32::from_rgb(0x1D, 0x20, 0x28);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(0x1D, 0x20, 0x28);
    visuals.widgets.noninteractive.bg_stroke =
        Stroke::new(1.0_f32, Color32::from_rgb(0x2A, 0x2E, 0x39));
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(0x23, 0x27, 0x31);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x32, 0x37, 0x44));
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x2D, 0x32, 0x3F);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x45, 0x4C, 0x5E));
    visuals.widgets.active.bg_fill = Color32::from_rgb(0x36, 0x3D, 0x4D);
    visuals.selection.bg_fill = Color32::from_rgb(0x25, 0x63, 0xEB);
    visuals.widgets.inactive.rounding = Rounding::same(6.0);
    visuals.widgets.hovered.rounding = Rounding::same(6.0);
    visuals.widgets.active.rounding = Rounding::same(6.0);
    ctx.set_visuals(visuals);
}

struct RqemApp {
    res: GuiResources,
    direct_only: bool,
    tx: Option<Sender<VmConfig>>,
    stop_vm: Option<Arc<AtomicBool>>,
    accel_label: String,
    profiles: Vec<VmProfile>,
    selected: usize,
    power: PowerState,
    show_settings: bool,
    show_about: bool,
    fb_texture: Option<TextureHandle>,
    logo_texture: Option<TextureHandle>,
    last_fb_render: Instant,
    last_mouse_pos: Option<egui::Pos2>,
    mouse_buttons: u8,
}

impl RqemApp {
    fn new(res: GuiResources, mode: GuiMode) -> Self {
        match mode {
            GuiMode::Direct => Self {
                res,
                direct_only: true,
                tx: None,
                stop_vm: None,
                accel_label: "WHPX / TCG".to_string(),
                profiles: vec![VmProfile {
                    name: "RQEM Session".to_string(),
                    badge: "VM",
                    disk: None,
                    cdrom: None,
                    memory_mib: 1024,
                    net: true,
                    audio: true,
                }],
                selected: 0,
                power: PowerState::Running,
                show_settings: false,
                show_about: false,
                fb_texture: None,
                logo_texture: None,
                last_fb_render: Instant::now(),
                last_mouse_pos: None,
                mouse_buttons: 0,
            },
            GuiMode::Launcher {
                defaults,
                tx,
                stop_vm,
                accel_label,
            } => Self {
                res,
                direct_only: false,
                tx: Some(tx),
                stop_vm: Some(stop_vm),
                accel_label,
                profiles: vec![
                    VmProfile {
                        name: "Linux Workstation".to_string(),
                        badge: "LNX",
                        disk: None,
                        cdrom: None,
                        memory_mib: defaults.memory_mib,
                        net: defaults.net,
                        audio: defaults.audio,
                    },
                    VmProfile {
                        name: "Custom ISO Boot".to_string(),
                        badge: "ISO",
                        disk: None,
                        cdrom: None,
                        memory_mib: 2048,
                        net: true,
                        audio: true,
                    },
                    VmProfile {
                        name: "Quick BIOS Session".to_string(),
                        badge: "BIOS",
                        disk: None,
                        cdrom: None,
                        memory_mib: 512,
                        net: false,
                        audio: false,
                    },
                ],
                selected: 0,
                power: PowerState::PoweredOff,
                show_settings: false,
                show_about: false,
                fb_texture: None,
                logo_texture: None,
                last_fb_render: Instant::now(),
                last_mouse_pos: None,
                mouse_buttons: 0,
            },
        }
    }

    fn ensure_logo(&mut self, ctx: &egui::Context) {
        if self.logo_texture.is_none() {
            let img = ColorImage::from_rgba_unmultiplied([64, 64], ICON_RGBA);
            self.logo_texture =
                Some(ctx.load_texture("rqem-logo", img, egui::TextureOptions::LINEAR));
        }
    }

    fn update_fb_texture(&mut self, ctx: &egui::Context) {
        if self.last_fb_render.elapsed() < Duration::from_millis(16) && self.fb_texture.is_some() {
            return;
        }
        self.last_fb_render = Instant::now();
        let (vw, vh) = {
            let mut fb = self.res.framebuffer.write().unwrap();
            let mut st = self.res.vga.lock().unwrap();
            if st.dirty {
                st.render(&mut fb);
            }
            (fb.width as usize, fb.height as usize)
        };
        if vw == 0 || vh == 0 {
            return;
        }
        let fb = self.res.framebuffer.read().unwrap();
        if fb.pixels.len() < vw * vh * 4 {
            return;
        }
        let img = ColorImage::from_rgba_unmultiplied([vw, vh], &fb.pixels[..vw * vh * 4]);
        match &mut self.fb_texture {
            Some(tex) => tex.set(img, egui::TextureOptions::LINEAR),
            None => {
                self.fb_texture =
                    Some(ctx.load_texture("vga-fb", img, egui::TextureOptions::LINEAR));
            }
        }
    }

    fn power_on(&mut self) {
        if self.power == PowerState::Running {
            return;
        }
        if let Some(stop) = &self.stop_vm {
            stop.store(false, Ordering::Relaxed);
        }
        if let Some(tx) = &self.tx {
            let cfg = self.profiles[self.selected].to_config();
            if tx.send(cfg).is_ok() {
                self.power = PowerState::Running;
            }
        }
    }

    fn stop_running_vm(&mut self) {
        if self.power == PowerState::PoweredOff {
            return;
        }
        if let Some(stop) = &self.stop_vm {
            stop.store(true, Ordering::Relaxed);
        }
        self.power = PowerState::PoweredOff;
    }

    fn pick_disk(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .set_title("Select Boot Disk Image")
            .add_filter(
                "Disk images",
                &["qcow2", "qcow", "img", "raw", "vhd", "vhdx"],
            )
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.profiles[self.selected].disk = Some(p);
        }
    }

    fn pick_cdrom(&mut self) {
        if let Some(p) = rfd::FileDialog::new()
            .set_title("Select CD-ROM ISO")
            .add_filter("ISO images", &["iso"])
            .add_filter("All files", &["*"])
            .pick_file()
        {
            self.profiles[self.selected].cdrom = Some(p);
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.power != PowerState::PoweredOff {
            return;
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            if let Some(path) = f.path {
                if classify_drop(&path) {
                    self.profiles[self.selected].cdrom = Some(path);
                } else {
                    self.profiles[self.selected].disk = Some(path);
                }
            }
        }
    }

    fn forward_guest_input(&mut self, ctx: &egui::Context, viewport_rect: egui::Rect) {
        if self.power != PowerState::Running {
            return;
        }
        ctx.input(|i| {
            for ev in &i.events {
                match ev {
                    egui::Event::Key {
                        key,
                        physical_key,
                        pressed,
                        repeat,
                        ..
                    } => {
                        if *repeat {
                            continue;
                        }
                        let mapped = physical_key.or(Some(*key)).and_then(keymap::map_egui);
                        if let Some(seq) = mapped {
                            if *pressed {
                                inject_key_set2(&self.res.ps2, &seq);
                            } else {
                                let mut brk = Vec::with_capacity(seq.len() + 1);
                                if seq[0] == 0xE0 {
                                    brk.push(0xE0);
                                    brk.push(0xF0);
                                    brk.extend_from_slice(&seq[1..]);
                                } else {
                                    brk.push(0xF0);
                                    brk.extend_from_slice(&seq);
                                }
                                inject_key_set2(&self.res.ps2, &brk);
                            }
                        }
                    }
                    egui::Event::PointerMoved(pos) => {
                        if viewport_rect.contains(*pos) {
                            if let Some(prev) = self.last_mouse_pos {
                                let dx = (pos.x - prev.x).round() as i32;
                                let dy = (pos.y - prev.y).round() as i32;
                                if dx != 0 || dy != 0 {
                                    inject_mouse_move(&self.res.ps2, dx, dy);
                                }
                            }
                            self.last_mouse_pos = Some(*pos);
                        }
                    }
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        ..
                    } if viewport_rect.contains(*pos) => {
                        let bit = match button {
                            egui::PointerButton::Primary => 0x01,
                            egui::PointerButton::Secondary => 0x02,
                            egui::PointerButton::Middle => 0x04,
                            _ => 0,
                        };
                        if *pressed {
                            self.mouse_buttons |= bit;
                        } else {
                            self.mouse_buttons &= !bit;
                        }
                        inject_mouse_buttons(&self.res.ps2, self.mouse_buttons);
                    }
                    _ => {}
                }
            }
        });
    }
}

impl eframe::App for RqemApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ensure_logo(ctx);
        self.handle_dropped_files(ctx);

        if self.power == PowerState::Running {
            self.update_fb_texture(ctx);
            ctx.request_repaint_after(Duration::from_millis(16));
        }

        if self.direct_only {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(Color32::BLACK))
                .show(ctx, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    if let Some(tex) = &self.fb_texture {
                        let tex_sz = tex.size_vec2();
                        let scale = (rect.width() / tex_sz.x).min(rect.height() / tex_sz.y);
                        let draw_sz = tex_sz * scale;
                        let draw_rect = egui::Rect::from_center_size(rect.center(), draw_sz);
                        ui.put(draw_rect, egui::Image::new(tex).fit_to_exact_size(draw_sz));
                        self.forward_guest_input(ctx, draw_rect);
                    }
                });
            return;
        }

        // Top Toolbar
        egui::TopBottomPanel::top("toolbar")
            .exact_height(46.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x1B, 0x1E, 0x25))
                    .inner_margin(egui::Margin::symmetric(14.0, 7.0))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x28, 0x2C, 0x37))),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    if ui
                        .add_enabled(
                            self.power == PowerState::PoweredOff,
                            egui::Button::new("+ New VM").frame(false),
                        )
                        .clicked()
                    {
                        let idx = self.profiles.len() + 1;
                        self.profiles.push(VmProfile {
                            name: format!("Custom VM {idx}"),
                            badge: "VM",
                            disk: None,
                            cdrom: None,
                            memory_mib: 1024,
                            net: true,
                            audio: true,
                        });
                        self.selected = self.profiles.len() - 1;
                    }
                    if ui
                        .add_enabled(
                            self.power == PowerState::PoweredOff,
                            egui::Button::new("Open Disk").frame(false),
                        )
                        .clicked()
                    {
                        self.pick_disk();
                    }
                    if ui.add(egui::Button::new("Settings").frame(false)).clicked() {
                        self.show_settings = true;
                    }
                    if ui.add(egui::Button::new("About").frame(false)).clicked() {
                        self.show_about = true;
                    }

                    ui.separator();

                    let power_btn = egui::Button::new(
                        RichText::new("  Power On VM  ")
                            .color(Color32::WHITE)
                            .strong(),
                    )
                    .fill(if self.power == PowerState::PoweredOff {
                        Color32::from_rgb(0x1F, 0x88, 0x3D)
                    } else {
                        Color32::from_rgb(0x23, 0x3A, 0x2B)
                    })
                    .rounding(Rounding::same(6.0));

                    if ui
                        .add_enabled(self.power == PowerState::PoweredOff, power_btn)
                        .clicked()
                    {
                        self.power_on();
                    }

                    let stop_btn =
                        egui::Button::new(RichText::new("  Stop  ")).rounding(Rounding::same(6.0));
                    if ui
                        .add_enabled(self.power == PowerState::Running, stop_btn)
                        .clicked()
                    {
                        self.stop_running_vm();
                    }
                });
            });

        // Bottom Status Bar
        egui::TopBottomPanel::bottom("statusbar")
            .exact_height(28.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x13, 0x15, 0x1B))
                    .inner_margin(egui::Margin::symmetric(14.0, 5.0))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x26, 0x2A, 0x34))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let state_str = if self.power == PowerState::Running {
                        "Running"
                    } else {
                        "Ready"
                    };
                    ui.label(
                        RichText::new(format!("{state_str}  ·  Hypervisor: {}", self.accel_label))
                            .size(12.0)
                            .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("Developed by Jojin John  ·  GPL-2.0-or-later")
                                .size(12.0)
                                .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                        );
                    });
                });
            });

        // Left Sidebar (Virtual Machines)
        egui::SidePanel::left("sidebar")
            .exact_width(240.0)
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x14, 0x17, 0x1D))
                    .inner_margin(egui::Margin::symmetric(12.0, 14.0))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x26, 0x2A, 0x34))),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("VIRTUAL MACHINES")
                        .size(11.0)
                        .strong()
                        .color(Color32::from_rgb(0x7D, 0x85, 0x90)),
                );
                ui.add_space(10.0);

                for i in 0..self.profiles.len() {
                    let is_sel = i == self.selected;
                    let fill = if is_sel {
                        Color32::from_rgb(0x20, 0x2C, 0x3E)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let stroke = if is_sel {
                        Stroke::new(1.0_f32, Color32::from_rgb(0x32, 0x48, 0x68))
                    } else {
                        Stroke::NONE
                    };
                    let resp = egui::Frame::none()
                        .fill(fill)
                        .stroke(stroke)
                        .rounding(Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(10.0, 9.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                egui::Frame::none()
                                    .fill(Color32::from_rgb(0x27, 0x2D, 0x38))
                                    .rounding(Rounding::same(6.0))
                                    .inner_margin(egui::Margin::symmetric(6.0, 5.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(self.profiles[i].badge)
                                                .size(10.0)
                                                .strong()
                                                .color(Color32::from_rgb(0xE8, 0x6A, 0x2C)),
                                        );
                                    });
                                ui.add_space(4.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(&self.profiles[i].name)
                                            .size(13.5)
                                            .strong()
                                            .color(Color32::from_rgb(0xEE, 0xF2, 0xF7)),
                                    );
                                    let sub = if is_sel && self.power == PowerState::Running {
                                        "Running"
                                    } else {
                                        self.profiles[i].status_hint()
                                    };
                                    ui.label(
                                        RichText::new(sub)
                                            .size(11.5)
                                            .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                                    );
                                });
                            });
                        })
                        .response
                        .interact(egui::Sense::click());

                    if resp.clicked() && self.power == PowerState::PoweredOff {
                        self.selected = i;
                    }
                    ui.add_space(4.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(
                        RichText::new(format!("{} VMs available", self.profiles.len()))
                            .size(11.5)
                            .color(Color32::from_rgb(0x7D, 0x85, 0x90)),
                    );
                });
            });

        // Main Content Area
        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x18, 0x1B, 0x22))
                    .inner_margin(egui::Margin::symmetric(28.0, 22.0)),
            )
            .show(ctx, |ui| {
                // Header Row
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(&self.profiles[self.selected].name)
                                .size(22.0)
                                .strong()
                                .color(Color32::from_rgb(0xF0, 0xF4, 0xF8)),
                        );
                        ui.label(
                            RichText::new(format!(
                                "RQEM · Rust Quick Emulator v0.1.0 · {}",
                                self.accel_label
                            ))
                            .size(12.5)
                            .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (dot_col, txt) = if self.power == PowerState::Running {
                            (Color32::from_rgb(0x3F, 0xB9, 0x50), "Running")
                        } else {
                            (Color32::from_rgb(0x8B, 0x94, 0x9E), "Powered Off")
                        };
                        egui::Frame::none()
                            .fill(Color32::from_rgb(0x22, 0x26, 0x30))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x31, 0x36, 0x44)))
                            .rounding(Rounding::same(14.0))
                            .inner_margin(egui::Margin::symmetric(12.0, 5.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("●").size(10.0).color(dot_col));
                                    ui.label(RichText::new(txt).size(12.0));
                                });
                            });
                    });
                });

                ui.add_space(18.0);

                // Preview / Live Guest Display Stage
                let avail_w = ui.available_width();
                let preview_h = if self.power == PowerState::Running {
                    (ui.available_height() - 260.0).max(240.0)
                } else {
                    210.0
                };
                let preview_w = (avail_w * 0.72).max(420.0).min(avail_w);
                ui.vertical_centered(|ui| {
                    egui::Frame::none()
                        .fill(Color32::from_rgb(0x0B, 0x0D, 0x11))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x27, 0x2B, 0x35)))
                        .rounding(Rounding::same(10.0))
                        .show(ui, |ui| {
                            ui.set_min_size(Vec2::new(preview_w, preview_h));
                            ui.set_max_size(Vec2::new(preview_w, preview_h));
                            if self.power == PowerState::Running {
                                if let Some(tex) = &self.fb_texture {
                                    let rect = ui.available_rect_before_wrap();
                                    let tex_sz = tex.size_vec2();
                                    let scale =
                                        (rect.width() / tex_sz.x).min(rect.height() / tex_sz.y);
                                    let draw_sz = tex_sz * scale;
                                    let draw_rect =
                                        egui::Rect::from_center_size(rect.center(), draw_sz);
                                    ui.put(
                                        draw_rect,
                                        egui::Image::new(tex).fit_to_exact_size(draw_sz),
                                    );
                                    self.forward_guest_input(ctx, draw_rect);
                                }
                            } else {
                                ui.centered_and_justified(|ui| {
                                    ui.vertical_centered(|ui| {
                                        ui.add_space(preview_h * 0.30);
                                        if let Some(logo) = &self.logo_texture {
                                            ui.image((logo.id(), Vec2::new(42.0, 42.0)));
                                        }
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new(
                                                "Powered Off — Click 'Power On VM' to Start",
                                            )
                                            .size(13.5)
                                            .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                                        );
                                    });
                                });
                            }
                        });
                });

                ui.add_space(20.0);

                // Hardware Configuration Section
                ui.label(
                    RichText::new("Hardware Configuration")
                        .size(15.0)
                        .strong()
                        .color(Color32::from_rgb(0xE6, 0xEA, 0xF0)),
                );
                ui.add_space(8.0);

                let locked = self.power == PowerState::Running;
                egui::Frame::none()
                    .fill(Color32::from_rgb(0x1D, 0x20, 0x27))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x2B, 0x30, 0x3C)))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(egui::Margin::symmetric(16.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let row_sep = |ui: &mut egui::Ui| {
                            ui.add_space(4.0);
                            ui.separator();
                            ui.add_space(4.0);
                        };

                        // 1. System Memory
                        ui.horizontal(|ui| {
                            ui.allocate_ui(Vec2::new(170.0, 26.0), |ui| {
                                ui.label(RichText::new("System Memory").size(13.0).strong());
                            });
                            let cur_ram = self.profiles[self.selected].memory_mib;
                            ui.label(
                                RichText::new(format!("{cur_ram} MB"))
                                    .size(13.0)
                                    .color(Color32::from_rgb(0x9A, 0xA2, 0xAE)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    for &mib in [4096u64, 2048, 1024, 512].iter() {
                                        let active = cur_ram == mib;
                                        let btn = egui::Button::new(
                                            RichText::new(format!("{mib} MB")).size(12.0).color(
                                                if active {
                                                    Color32::WHITE
                                                } else {
                                                    Color32::from_rgb(0xC9, 0xD1, 0xD9)
                                                },
                                            ),
                                        )
                                        .fill(if active {
                                            Color32::from_rgb(0x25, 0x63, 0xEB)
                                        } else {
                                            Color32::from_rgb(0x27, 0x2B, 0x36)
                                        });
                                        if ui.add_enabled(!locked, btn).clicked() {
                                            self.profiles[self.selected].memory_mib = mib;
                                        }
                                    }
                                },
                            );
                        });
                        row_sep(ui);

                        // 2. Boot Disk
                        ui.horizontal(|ui| {
                            ui.allocate_ui(Vec2::new(170.0, 26.0), |ui| {
                                ui.label(RichText::new("Boot Disk (.qcow2)").size(13.0).strong());
                            });
                            let disk_txt = basename(
                                &self.profiles[self.selected].disk,
                                "No disk selected — drag & drop or browse",
                            );
                            ui.label(RichText::new(disk_txt).size(13.0).color(
                                if self.profiles[self.selected].disk.is_some() {
                                    Color32::from_rgb(0xE6, 0xEA, 0xF0)
                                } else {
                                    Color32::from_rgb(0x8B, 0x94, 0x9E)
                                },
                            ));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_enabled(!locked, egui::Button::new("Browse..."))
                                        .clicked()
                                    {
                                        self.pick_disk();
                                    }
                                    if self.profiles[self.selected].disk.is_some()
                                        && ui
                                            .add_enabled(!locked, egui::Button::new("Clear"))
                                            .clicked()
                                    {
                                        self.profiles[self.selected].disk = None;
                                    }
                                },
                            );
                        });
                        row_sep(ui);

                        // 3. CD/DVD Drive
                        ui.horizontal(|ui| {
                            ui.allocate_ui(Vec2::new(170.0, 26.0), |ui| {
                                ui.label(RichText::new("CD/DVD Drive (.iso)").size(13.0).strong());
                            });
                            let iso_txt = basename(
                                &self.profiles[self.selected].cdrom,
                                "No ISO image loaded",
                            );
                            ui.label(RichText::new(iso_txt).size(13.0).color(
                                if self.profiles[self.selected].cdrom.is_some() {
                                    Color32::from_rgb(0xE6, 0xEA, 0xF0)
                                } else {
                                    Color32::from_rgb(0x8B, 0x94, 0x9E)
                                },
                            ));
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_enabled(!locked, egui::Button::new("Browse..."))
                                        .clicked()
                                    {
                                        self.pick_cdrom();
                                    }
                                    if self.profiles[self.selected].cdrom.is_some()
                                        && ui
                                            .add_enabled(!locked, egui::Button::new("Clear"))
                                            .clicked()
                                    {
                                        self.profiles[self.selected].cdrom = None;
                                    }
                                },
                            );
                        });
                        row_sep(ui);

                        // 4. Network Adapter
                        ui.horizontal(|ui| {
                            ui.allocate_ui(Vec2::new(170.0, 26.0), |ui| {
                                ui.label(RichText::new("Network Adapter").size(13.0).strong());
                            });
                            let net_on = self.profiles[self.selected].net;
                            ui.label(
                                RichText::new(if net_on {
                                    "VirtIO Network (NAT) — Connected"
                                } else {
                                    "Disabled"
                                })
                                .size(13.0)
                                .color(Color32::from_rgb(0x9A, 0xA2, 0xAE)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let label = if net_on { "Disable" } else { "Enable" };
                                    if ui.add_enabled(!locked, egui::Button::new(label)).clicked() {
                                        self.profiles[self.selected].net = !net_on;
                                    }
                                },
                            );
                        });
                        row_sep(ui);

                        // 5. Audio Device
                        ui.horizontal(|ui| {
                            ui.allocate_ui(Vec2::new(170.0, 26.0), |ui| {
                                ui.label(RichText::new("Audio Device").size(13.0).strong());
                            });
                            let aud_on = self.profiles[self.selected].audio;
                            ui.label(
                                RichText::new(if aud_on {
                                    "Intel AC97 Audio — Enabled"
                                } else {
                                    "Disabled"
                                })
                                .size(13.0)
                                .color(Color32::from_rgb(0x9A, 0xA2, 0xAE)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let label = if aud_on { "Disable" } else { "Enable" };
                                    if ui.add_enabled(!locked, egui::Button::new(label)).clicked() {
                                        self.profiles[self.selected].audio = !aud_on;
                                    }
                                },
                            );
                        });
                    });
            });

        // Settings Modal
        if self.show_settings {
            let mut open = self.show_settings;
            egui::Window::new("Settings")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!("Acceleration Backend: {}", self.accel_label));
                    ui.label("SLIRP Guest IP: 10.0.2.15 (Gateway 10.0.2.2, DNS 10.0.2.3)");
                    ui.label("Audio Output: cpal / WASAPI (Null-sink fallback)");
                    ui.add_space(8.0);
                    if ui.button("Close").clicked() {
                        self.show_settings = false;
                    }
                });
            if !open {
                self.show_settings = false;
            }
        }

        // About Modal
        if self.show_about {
            let mut open = self.show_about;
            egui::Window::new("About RQEM")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(logo) = &self.logo_texture {
                            ui.image((logo.id(), Vec2::new(48.0, 48.0)));
                        }
                        ui.vertical(|ui| {
                            ui.label(RichText::new("RQEM — Rust Quick Emulator").strong());
                            ui.label("Version 0.1.0 · Pure Rust x86_64 VMM");
                            ui.label("Developed by Jojin John · GPL-2.0-or-later");
                        });
                    });
                    ui.add_space(8.0);
                    if ui.button("Close").clicked() {
                        self.show_about = false;
                    }
                });
            if !open {
                self.show_about = false;
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(stop) = &self.stop_vm {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

/// Run the GUI event loop on the current (main) thread. Returns when the
/// user closes the window so the caller can shut down VM threads cleanly.
pub fn run_gui(res: GuiResources, mode: GuiMode) {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("RQEM - Rust Quick Emulator")
        .with_inner_size([1060.0, 720.0])
        .with_min_inner_size([820.0, 580.0]);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let _ = eframe::run_native(
        "RQEM - Rust Quick Emulator",
        options,
        Box::new(move |cc| {
            apply_workstation_theme(&cc.egui_ctx);
            Ok(Box::new(RqemApp::new(res, mode)))
        }),
    );
}

mod keymap {
    use eframe::egui::Key as K;

    pub fn map_egui(k: K) -> Option<Vec<u8>> {
        let (ext, c) = match k {
            K::Escape => (false, 0x76),
            K::Num1 => (false, 0x16),
            K::Num2 => (false, 0x1E),
            K::Num3 => (false, 0x26),
            K::Num4 => (false, 0x25),
            K::Num5 => (false, 0x2E),
            K::Num6 => (false, 0x36),
            K::Num7 => (false, 0x3D),
            K::Num8 => (false, 0x3E),
            K::Num9 => (false, 0x46),
            K::Num0 => (false, 0x45),
            K::Minus => (false, 0x4E),
            K::Equals => (false, 0x55),
            K::Backspace => (false, 0x66),
            K::Tab => (false, 0x0D),
            K::Q => (false, 0x15),
            K::W => (false, 0x1D),
            K::E => (false, 0x24),
            K::R => (false, 0x2D),
            K::T => (false, 0x2C),
            K::Y => (false, 0x35),
            K::U => (false, 0x3C),
            K::I => (false, 0x43),
            K::O => (false, 0x44),
            K::P => (false, 0x4D),
            K::OpenBracket => (false, 0x54),
            K::CloseBracket => (false, 0x5B),
            K::Enter => (false, 0x5A),
            K::A => (false, 0x1C),
            K::S => (false, 0x1B),
            K::D => (false, 0x23),
            K::F => (false, 0x2B),
            K::G => (false, 0x34),
            K::H => (false, 0x33),
            K::J => (false, 0x3B),
            K::K => (false, 0x42),
            K::L => (false, 0x4B),
            K::Semicolon => (false, 0x4C),
            K::Quote => (false, 0x52),
            K::Backtick => (false, 0x0E),
            K::Backslash => (false, 0x5D),
            K::Z => (false, 0x1A),
            K::X => (false, 0x22),
            K::C => (false, 0x21),
            K::V => (false, 0x2A),
            K::B => (false, 0x32),
            K::N => (false, 0x31),
            K::M => (false, 0x3A),
            K::Comma => (false, 0x41),
            K::Period => (false, 0x49),
            K::Slash => (false, 0x4A),
            K::Space => (false, 0x29),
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
            _ => return None,
        };
        Some(if ext { vec![0xE0, c] } else { vec![c] })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_drop_by_extension() {
        assert!(classify_drop(std::path::Path::new("/tmp/ubuntu.iso")));
        assert!(classify_drop(std::path::Path::new("C:\\ISOs\\WIN.ISO")));
        assert!(!classify_drop(std::path::Path::new("disk.qcow2")));
        assert!(!classify_drop(std::path::Path::new("disk.raw")));
    }

    #[test]
    fn profile_to_config_preserves_fields() {
        let p = VmProfile {
            name: "Test".into(),
            badge: "VM",
            disk: Some(PathBuf::from("a.qcow2")),
            cdrom: None,
            memory_mib: 2048,
            net: true,
            audio: false,
        };
        let cfg = p.to_config();
        assert_eq!(cfg.memory_mib, 2048);
        assert!(cfg.net);
        assert!(!cfg.audio);
        assert_eq!(cfg.disk, Some(PathBuf::from("a.qcow2")));
    }
}
