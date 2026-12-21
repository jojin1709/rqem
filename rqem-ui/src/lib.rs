//! `rqem-ui` — native workstation GUI for RQEM (`eframe` / `egui`).
//!
//! Two modes:
//! - `Direct`: presents the live guest VGA framebuffer with PS/2 keyboard & mouse forwarding.
//! - `Launcher`: full workstation-style dark UI (toolbar, VM profiles sidebar,
//!   live/powered-off preview stage, Hardware Configuration card, drag-and-drop,
//!   Settings & About dialogs, and status bar).
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

mod storage;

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
    pub usb_tablet: Arc<std::sync::Mutex<rqem_devices::UsbTabletState>>,
    pub net_tx: Arc<std::sync::atomic::AtomicU64>,
    pub net_rx: Arc<std::sync::atomic::AtomicU64>,
}

fn format_bytes(b: u64) -> String {
    if b >= 1024 * 1024 {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1} KB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASES_URL: &str = "https://github.com/jojin1709/rqem/releases/latest";
const REPO_URL: &str = "https://github.com/jojin1709/rqem";
const WEBSITE_URL: &str = "https://jojin1709.github.io/rqem/";
const RELEASES_API_URL: &str = "https://api.github.com/repos/jojin1709/rqem/releases/latest";

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn hide_console(cmd: &mut std::process::Command) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cmd;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    System,
    Storage,
    Display,
    Audio,
    Network,
    Serial,
    Snapshots,
    Updates,
}

impl SettingsTab {
    const ALL: [Self; 9] = [
        Self::General,
        Self::System,
        Self::Storage,
        Self::Display,
        Self::Audio,
        Self::Network,
        Self::Serial,
        Self::Snapshots,
        Self::Updates,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::System => "System",
            Self::Storage => "Storage",
            Self::Display => "Display",
            Self::Audio => "Audio",
            Self::Network => "Network",
            Self::Serial => "Serial & Logs",
            Self::Snapshots => "Snapshots",
            Self::Updates => "Updates",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::General => "GEN",
            Self::System => "SYS",
            Self::Storage => "DSK",
            Self::Display => "VGA",
            Self::Audio => "AUD",
            Self::Network => "NET",
            Self::Serial => "COM",
            Self::Snapshots => "SNP",
            Self::Updates => "UPD",
        }
    }

    fn keywords(self) -> &'static str {
        match self {
            Self::General => "general name description notes os badge identity",
            Self::System => "system memory ram cpu processor cap execution acceleration whpx tcg firmware bios uefi nvram vars",
            Self::Storage => "storage disk qcow2 raw img cdrom iso optical virtio blk vdi vmdk vhd vhdx",
            Self::Display => "display vga bochs vbe framebuffer graphics",
            Self::Audio => "audio sound ac97 cpal wasapi",
            Self::Network => "network nat slirp virtio net ip dns gateway port forward",
            Self::Serial => "serial com1 uart 16550 logs verbose diagnostics spcr",
            Self::Snapshots => "snapshot backup restore checkpoint disk",
            Self::Updates => "updates version release github check",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub disk: Option<PathBuf>,
    pub cdrom: Option<PathBuf>,
    pub memory_mib: u64,
    pub cpus: u8,
    pub cpu_cap_pct: u8,
    pub net: bool,
    pub audio: bool,
    pub accel: String,
    pub uefi: bool,
    pub uefi_vars: Option<PathBuf>,
    pub ahci: bool,
    pub tpm: bool,
    pub verbose: bool,
    pub port_forwards: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LauncherDefaults {
    pub memory_mib: u64,
    pub net: bool,
    pub audio: bool,
    pub accel: String,
    pub uefi: bool,
}

impl Default for LauncherDefaults {
    fn default() -> Self {
        Self {
            memory_mib: 1024,
            net: true,
            audio: true,
            accel: "auto".to_string(),
            uefi: false,
        }
    }
}

pub enum VmEvent {
    Running,
    Stopped,
    Error(String),
}

pub enum GuiMode {
    Direct,
    Launcher {
        defaults: LauncherDefaults,
        tx: Sender<VmConfig>,
        stop_vm: Arc<AtomicBool>,
        events: std::sync::mpsc::Receiver<VmEvent>,
        accel_label: String,
    },
}

#[derive(Debug, Clone)]
struct VmProfile {
    name: String,
    badge: &'static str,
    description: String,
    disk: Option<PathBuf>,
    cdrom: Option<PathBuf>,
    memory_mib: u64,
    cpus: u8,
    cpu_cap_pct: u8,
    net: bool,
    audio: bool,
    accel: String,
    uefi: bool,
    uefi_vars: Option<PathBuf>,
    ahci: bool,
    tpm: bool,
    verbose: bool,
    port_forwards: Vec<String>,
}

fn badge_from_str(s: &str) -> &'static str {
    match s {
        "LNX" => "LNX",
        "WIN" => "WIN",
        "EFI" => "EFI",
        "ISO" => "ISO",
        _ => "VM",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OsPreset {
    name: &'static str,
    badge: &'static str,
    memory_mib: u64,
    uefi: bool,
}

fn detect_os_preset(filename: &str) -> OsPreset {
    let f = filename.to_ascii_lowercase();
    if f.contains("kali") {
        OsPreset {
            name: "Kali Linux",
            badge: "LNX",
            memory_mib: 2048,
            uefi: false,
        }
    } else if f.contains("ubuntu") {
        OsPreset {
            name: "Ubuntu Linux",
            badge: "LNX",
            memory_mib: 2048,
            uefi: true,
        }
    } else if f.contains("debian") {
        OsPreset {
            name: "Debian Linux",
            badge: "LNX",
            memory_mib: 2048,
            uefi: false,
        }
    } else if f.contains("arch") {
        OsPreset {
            name: "Arch Linux",
            badge: "LNX",
            memory_mib: 2048,
            uefi: true,
        }
    } else if f.contains("alpine") {
        OsPreset {
            name: "Alpine Linux",
            badge: "LNX",
            memory_mib: 512,
            uefi: false,
        }
    } else if f.contains("fedora") {
        OsPreset {
            name: "Fedora Linux",
            badge: "LNX",
            memory_mib: 2048,
            uefi: true,
        }
    } else if f.contains("win11") || f.contains("windows-11") || f.contains("windows11") {
        OsPreset {
            name: "Windows 11",
            badge: "WIN",
            memory_mib: 4096,
            uefi: true,
        }
    } else if f.contains("win") {
        OsPreset {
            name: "Windows",
            badge: "WIN",
            memory_mib: 4096,
            uefi: true,
        }
    } else {
        OsPreset {
            name: "Custom VM",
            badge: "VM",
            memory_mib: 1024,
            uefi: false,
        }
    }
}

impl VmProfile {
    fn to_config(&self) -> VmConfig {
        VmConfig {
            disk: self.disk.clone(),
            cdrom: self.cdrom.clone(),
            memory_mib: self.memory_mib,
            cpus: self.cpus,
            cpu_cap_pct: self.cpu_cap_pct,
            net: self.net,
            audio: self.audio,
            accel: self.accel.clone(),
            uefi: self.uefi,
            uefi_vars: self.uefi_vars.clone(),
            ahci: self.ahci,
            tpm: self.tpm,
            verbose: self.verbose,
            port_forwards: self.port_forwards.clone(),
        }
    }

    fn to_saved(&self) -> storage::SavedVm {
        storage::SavedVm {
            name: self.name.clone(),
            badge: self.badge.to_string(),
            description: self.description.clone(),
            disk: self.disk.clone(),
            cdrom: self.cdrom.clone(),
            memory_mib: self.memory_mib,
            cpus: self.cpus,
            cpu_cap_pct: self.cpu_cap_pct,
            net: self.net,
            audio: self.audio,
            accel: self.accel.clone(),
            uefi: self.uefi,
            uefi_vars: self.uefi_vars.clone(),
            ahci: self.ahci,
            tpm: self.tpm,
            verbose: self.verbose,
            port_forwards: self.port_forwards.clone(),
        }
    }

    fn from_saved(s: storage::SavedVm) -> Self {
        Self {
            name: s.name,
            badge: badge_from_str(&s.badge),
            description: s.description,
            disk: s.disk,
            cdrom: s.cdrom,
            memory_mib: s.memory_mib,
            cpus: s.cpus,
            cpu_cap_pct: s.cpu_cap_pct,
            net: s.net,
            audio: s.audio,
            accel: s.accel,
            uefi: s.uefi,
            uefi_vars: s.uefi_vars,
            ahci: s.ahci,
            tpm: s.tpm,
            verbose: s.verbose,
            port_forwards: s.port_forwards,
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

#[derive(Debug, Clone)]
enum UpdateStatus {
    Idle,
    Checking,
    UpToDate(String),
    Available { tag: String, url: String },
    Error(String),
}

fn parse_version_tuple(s: &str) -> Option<(u32, u32, u32)> {
    let trimmed = s.trim().trim_start_matches(['v', 'V']);
    let mut parts = trimmed.split(['.', '-', '+']);
    let maj = parts.next()?.parse().ok()?;
    let min = parts.next()?.parse().ok()?;
    let pat = parts.next().unwrap_or("0").parse().ok()?;
    Some((maj, min, pat))
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    match (parse_version_tuple(latest), parse_version_tuple(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = json[pos + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn open_url(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        hide_console(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

fn show_in_explorer(path: &std::path::Path) {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.arg(format!("/select,{}", path.display()));
        hide_console(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(parent) = path.parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

fn unique_clone_name(base: &str, existing: &[VmProfile]) -> String {
    let candidate = format!("{base} Clone");
    if !existing.iter().any(|p| p.name == candidate) {
        return candidate;
    }
    for n in 2..=999 {
        let c = format!("{base} Clone {n}");
        if !existing.iter().any(|p| p.name == c) {
            return c;
        }
    }
    candidate
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeneralSubTab {
    Identity,
    Description,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemSubTab {
    Motherboard,
    Processor,
    Acceleration,
}

struct RqemApp {
    res: GuiResources,
    direct_only: bool,
    tx: Option<Sender<VmConfig>>,
    stop_vm: Option<Arc<AtomicBool>>,
    vm_events: Option<std::sync::mpsc::Receiver<VmEvent>>,
    last_error: Option<String>,
    accel_label: String,
    profiles: Vec<VmProfile>,
    selected: usize,
    power: PowerState,
    show_settings: bool,
    settings_tab: SettingsTab,
    general_sub: GeneralSubTab,
    system_sub: SystemSubTab,
    settings_search: String,
    settings_draft: Option<VmProfile>,
    new_fwd_input: String,
    new_snap_name: String,
    snap_feedback: Option<String>,
    show_about: bool,
    show_new_vm: bool,
    show_sidebar_running: bool,
    show_hw_running: bool,
    new_vm_draft: VmProfile,
    vm_search: String,
    update_status: UpdateStatus,
    update_rx: Option<std::sync::mpsc::Receiver<UpdateStatus>>,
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
                vm_events: None,
                last_error: None,
                accel_label: "WHPX / TCG".to_string(),
                profiles: vec![VmProfile {
                    name: "RQEM Session".to_string(),
                    badge: "VM",
                    description: String::new(),
                    disk: None,
                    cdrom: None,
                    memory_mib: 1024,
                    cpus: 1,
                    cpu_cap_pct: 100,
                    net: true,
                    audio: true,
                    accel: "auto".to_string(),
                    uefi: false,
                    uefi_vars: None,
                    ahci: false,
                    tpm: false,
                    verbose: false,
                    port_forwards: Vec::new(),
                }],
                selected: 0,
                power: PowerState::Running,
                show_settings: false,
                settings_tab: SettingsTab::General,
                general_sub: GeneralSubTab::Identity,
                system_sub: SystemSubTab::Motherboard,
                settings_search: String::new(),
                settings_draft: None,
                new_fwd_input: String::new(),
                new_snap_name: String::new(),
                snap_feedback: None,
                show_about: false,
                show_new_vm: false,
                show_sidebar_running: false,
                show_hw_running: false,
                new_vm_draft: VmProfile {
                    name: "New VM".to_string(),
                    badge: "VM",
                    description: String::new(),
                    disk: None,
                    cdrom: None,
                    memory_mib: 1024,
                    cpus: 1,
                    cpu_cap_pct: 100,
                    net: true,
                    audio: true,
                    accel: "auto".to_string(),
                    uefi: false,
                    uefi_vars: None,
                    ahci: false,
                    tpm: false,
                    verbose: false,
                    port_forwards: Vec::new(),
                },
                vm_search: String::new(),
                update_status: UpdateStatus::Idle,
                update_rx: None,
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
                events,
                accel_label,
            } => Self {
                res,
                direct_only: false,
                tx: Some(tx),
                stop_vm: Some(stop_vm),
                vm_events: Some(events),
                last_error: None,
                accel_label,
                profiles: {
                    let loaded = storage::load_profiles();
                    if loaded.is_empty() {
                        vec![VmProfile {
                            name: "Default VM".to_string(),
                            badge: "VM",
                            description: String::new(),
                            disk: None,
                            cdrom: None,
                            memory_mib: defaults.memory_mib,
                            cpus: 1,
                            cpu_cap_pct: 100,
                            net: defaults.net,
                            audio: defaults.audio,
                            accel: defaults.accel,
                            uefi: defaults.uefi,
                            uefi_vars: None,
                            ahci: false,
                            tpm: false,
                            verbose: false,
                            port_forwards: Vec::new(),
                        }]
                    } else {
                        loaded.into_iter().map(VmProfile::from_saved).collect()
                    }
                },
                selected: 0,
                power: PowerState::PoweredOff,
                show_settings: false,
                settings_tab: SettingsTab::General,
                general_sub: GeneralSubTab::Identity,
                system_sub: SystemSubTab::Motherboard,
                settings_search: String::new(),
                settings_draft: None,
                new_fwd_input: String::new(),
                new_snap_name: String::new(),
                snap_feedback: None,
                show_about: false,
                show_new_vm: false,
                show_sidebar_running: false,
                show_hw_running: false,
                new_vm_draft: VmProfile {
                    name: "New VM".to_string(),
                    badge: "VM",
                    description: String::new(),
                    disk: None,
                    cdrom: None,
                    memory_mib: 1024,
                    cpus: 1,
                    cpu_cap_pct: 100,
                    net: true,
                    audio: true,
                    accel: "auto".to_string(),
                    uefi: false,
                    uefi_vars: None,
                    ahci: false,
                    tpm: false,
                    verbose: false,
                    port_forwards: Vec::new(),
                },
                vm_search: String::new(),
                update_status: UpdateStatus::Idle,
                update_rx: None,
                fb_texture: None,
                logo_texture: None,
                last_fb_render: Instant::now(),
                last_mouse_pos: None,
                mouse_buttons: 0,
            },
        }
    }

    fn persist_profiles(&self) {
        if self.direct_only {
            return;
        }
        let saved: Vec<_> = self.profiles.iter().map(VmProfile::to_saved).collect();
        storage::save_profiles(&saved);
    }

    fn open_settings(&mut self, tab: SettingsTab) {
        self.settings_tab = tab;
        self.settings_draft = Some(self.profiles[self.selected].clone());
        self.settings_search.clear();
        self.show_settings = true;
        self.show_about = false;
    }

    fn clone_vm(&mut self, idx: usize) {
        if self.power != PowerState::PoweredOff || idx >= self.profiles.len() {
            return;
        }
        let mut cloned = self.profiles[idx].clone();
        cloned.name = unique_clone_name(&cloned.name, &self.profiles);
        self.profiles.push(cloned);
        self.selected = self.profiles.len() - 1;
        self.persist_profiles();
    }

    fn remove_vm(&mut self, idx: usize) {
        if self.power != PowerState::PoweredOff || self.profiles.len() <= 1 {
            return;
        }
        if idx < self.profiles.len() {
            self.profiles.remove(idx);
            if self.selected >= self.profiles.len() {
                self.selected = self.profiles.len() - 1;
            }
            self.persist_profiles();
        }
    }

    fn sort_vms(&mut self) {
        if self.profiles.len() <= 1 {
            return;
        }
        let sel_name = self.profiles[self.selected].name.clone();
        self.profiles.sort_by_key(|p| p.name.to_ascii_lowercase());
        if let Some(pos) = self.profiles.iter().position(|p| p.name == sel_name) {
            self.selected = pos;
        }
        self.persist_profiles();
    }

    fn start_update_check(&mut self) {
        self.update_status = UpdateStatus::Checking;
        let (tx, rx) = std::sync::mpsc::channel();
        self.update_rx = Some(rx);
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("curl.exe");
            cmd.args([
                "-fsSL",
                "--max-time",
                "8",
                "-H",
                "User-Agent: rqem-updater",
                RELEASES_API_URL,
            ]);
            hide_console(&mut cmd);
            let result = cmd.output();
            let status = match result {
                Ok(out) if out.status.success() => {
                    let body = String::from_utf8_lossy(&out.stdout);
                    if let Some(tag) = extract_json_string(&body, "tag_name") {
                        let url = extract_json_string(&body, "html_url")
                            .unwrap_or_else(|| RELEASES_URL.to_string());
                        if is_newer_version(&tag, APP_VERSION) {
                            UpdateStatus::Available { tag, url }
                        } else {
                            UpdateStatus::UpToDate(tag)
                        }
                    } else {
                        UpdateStatus::Error("unexpected response from GitHub".into())
                    }
                }
                Ok(out) => UpdateStatus::Error(format!("curl exited with {}", out.status)),
                Err(e) => UpdateStatus::Error(format!("could not run curl: {e}")),
            };
            let _ = tx.send(status);
        });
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
            let mut fb = self
                .res
                .framebuffer
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let mut st = self.res.vga.lock().unwrap_or_else(|e| e.into_inner());
            if st.dirty {
                st.render(&mut fb);
            }
            (fb.width as usize, fb.height as usize)
        };
        if vw == 0 || vh == 0 {
            return;
        }
        let fb = self
            .res
            .framebuffer
            .read()
            .unwrap_or_else(|e| e.into_inner());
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
        self.last_error = None;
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
                &["qcow2", "qcow", "vdi", "vmdk", "vhd", "vhdx", "img", "raw"],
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
                            let abs_x = (((pos.x - viewport_rect.left())
                                / viewport_rect.width().max(1.0))
                            .clamp(0.0, 1.0)
                                * 32767.0)
                                .round() as u16;
                            let abs_y = (((pos.y - viewport_rect.top())
                                / viewport_rect.height().max(1.0))
                            .clamp(0.0, 1.0)
                                * 32767.0)
                                .round() as u16;
                            if let Ok(mut tab) = self.res.usb_tablet.lock() {
                                tab.set_abs(abs_x, abs_y, self.mouse_buttons);
                            }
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
                        let abs_x = (((pos.x - viewport_rect.left())
                            / viewport_rect.width().max(1.0))
                        .clamp(0.0, 1.0)
                            * 32767.0)
                            .round() as u16;
                        let abs_y = (((pos.y - viewport_rect.top())
                            / viewport_rect.height().max(1.0))
                        .clamp(0.0, 1.0)
                            * 32767.0)
                            .round() as u16;
                        if let Ok(mut tab) = self.res.usb_tablet.lock() {
                            tab.set_abs(abs_x, abs_y, self.mouse_buttons);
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

        // Drain background VM lifecycle events so errors & exits never stay stuck on a black screen.
        if let Some(rx) = &self.vm_events {
            while let Ok(ev) = rx.try_recv() {
                match ev {
                    VmEvent::Running => {
                        self.power = PowerState::Running;
                        self.last_error = None;
                    }
                    VmEvent::Stopped => {
                        self.power = PowerState::PoweredOff;
                    }
                    VmEvent::Error(msg) => {
                        self.power = PowerState::PoweredOff;
                        self.last_error = Some(msg);
                    }
                }
            }
        }

        if self.power == PowerState::Running {
            self.update_fb_texture(ctx);
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if matches!(self.update_status, UpdateStatus::Checking) {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        // Launcher keyboard shortcuts when not typing in a text field.
        if !self.direct_only && !ctx.wants_keyboard_input() {
            let (open_s, clone_s, del_s, f11_s) = ctx.input(|i| {
                (
                    i.modifiers.ctrl && i.key_pressed(egui::Key::S),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::O),
                    i.key_pressed(egui::Key::Delete),
                    i.key_pressed(egui::Key::F11),
                )
            });
            if f11_s {
                let is_fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!is_fs));
            } else if open_s {
                self.open_settings(SettingsTab::General);
            } else if clone_s && self.power == PowerState::PoweredOff {
                self.clone_vm(self.selected);
            } else if del_s && self.power == PowerState::PoweredOff {
                self.remove_vm(self.selected);
            }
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
                        self.new_vm_draft = VmProfile {
                            name: format!("VM {idx}"),
                            badge: "VM",
                            description: String::new(),
                            disk: None,
                            cdrom: None,
                            memory_mib: 1024,
                            cpus: 1,
                            cpu_cap_pct: 100,
                            net: true,
                            audio: true,
                            accel: "auto".to_string(),
                            uefi: false,
                            uefi_vars: None,
                            ahci: false,
                            tpm: false,
                            verbose: false,
                            port_forwards: Vec::new(),
                        };
                        self.show_new_vm = true;
                        self.show_settings = false;
                        self.show_about = false;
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
                        self.open_settings(SettingsTab::General);
                    }
                    if ui.add(egui::Button::new("About").frame(false)).clicked() {
                        self.show_about = true;
                        self.show_settings = false;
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

                    ui.separator();

                    if ui
                        .add_enabled(
                            self.power == PowerState::Running,
                            egui::Button::new("Ctrl+Alt+Del").rounding(Rounding::same(6.0)),
                        )
                        .clicked()
                    {
                        // PS/2 Set 2 make + break for LCtrl (0x14), LAlt (0x11), Del (0xE0 0x71).
                        inject_key_set2(&self.res.ps2, &[0x14, 0x11, 0xE0, 0x71]);
                        inject_key_set2(&self.res.ps2, &[0xE0, 0xF0, 0x71, 0xF0, 0x11, 0xF0, 0x14]);
                    }
                    if ui
                        .add(egui::Button::new("Fullscreen (F11)").rounding(Rounding::same(6.0)))
                        .clicked()
                    {
                        let is_fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!is_fs));
                    }
                    if self.power == PowerState::Running {
                        let sb_lbl = if self.show_sidebar_running {
                            "Hide Sidebar"
                        } else {
                            "Show Sidebar"
                        };
                        if ui
                            .add(egui::Button::new(sb_lbl).rounding(Rounding::same(6.0)))
                            .clicked()
                        {
                            self.show_sidebar_running = !self.show_sidebar_running;
                        }
                        let hw_lbl = if self.show_hw_running {
                            "Hide Config"
                        } else {
                            "Config"
                        };
                        if ui
                            .add(egui::Button::new(hw_lbl).rounding(Rounding::same(6.0)))
                            .clicked()
                        {
                            self.show_hw_running = !self.show_hw_running;
                        }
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
                    let status_text = if self.power == PowerState::Running {
                        let tx = self.res.net_tx.load(Ordering::Relaxed);
                        let rx = self.res.net_rx.load(Ordering::Relaxed);
                        format!(
                            "Running  ·  Hypervisor: {}  ·  Net TX {} / RX {}",
                            self.accel_label,
                            format_bytes(tx),
                            format_bytes(rx),
                        )
                    } else {
                        format!("Ready  ·  Hypervisor: {}", self.accel_label)
                    };
                    ui.label(
                        RichText::new(status_text)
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

        // Left Sidebar (Virtual Machines) — auto-hidden when VM is running unless toggled on.
        let is_fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        let show_sidebar =
            (self.power == PowerState::PoweredOff && !is_fullscreen) || self.show_sidebar_running;
        if show_sidebar {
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
                    ui.add_space(6.0);
                    if self.profiles.len() > 1 {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.vm_search)
                                .hint_text("Filter VMs...")
                                .desired_width(ui.available_width()),
                        );
                        ui.add_space(6.0);
                    }

                    let mut pending_settings: Option<usize> = None;
                    let mut pending_clone: Option<usize> = None;
                    let mut pending_remove: Option<usize> = None;
                    let mut pending_start: Option<usize> = None;
                    let mut pending_stop = false;
                    let mut pending_sort = false;
                    let q = self.vm_search.trim().to_ascii_lowercase();
                    let total_vms = self.profiles.len();

                    for i in 0..total_vms {
                        if !q.is_empty() && !self.profiles[i].name.to_ascii_lowercase().contains(&q)
                        {
                            continue;
                        }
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
                        if resp.secondary_clicked() && self.power == PowerState::PoweredOff {
                            self.selected = i;
                        }
                        let vm_disk = self.profiles[i].disk.clone();
                        let vm_iso = self.profiles[i].cdrom.clone();
                        let is_off = self.power == PowerState::PoweredOff;
                        resp.context_menu(|ui| {
                            ui.set_min_width(190.0);
                            if ui.button("Settings...          Ctrl+S").clicked() {
                                pending_settings = Some(i);
                                ui.close_menu();
                            }
                            if ui
                                .add_enabled(
                                    is_off,
                                    egui::Button::new("Clone...             Ctrl+O"),
                                )
                                .clicked()
                            {
                                pending_clone = Some(i);
                                ui.close_menu();
                            }
                            if ui
                                .add_enabled(
                                    is_off && total_vms > 1,
                                    egui::Button::new("Remove...            Del"),
                                )
                                .on_disabled_hover_text("Keep at least one VM profile")
                                .clicked()
                            {
                                pending_remove = Some(i);
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui
                                .add_enabled(is_off, egui::Button::new("Start (Power On)"))
                                .clicked()
                            {
                                pending_start = Some(i);
                                ui.close_menu();
                            }
                            if ui
                                .add_enabled(!is_off && is_sel, egui::Button::new("Stop"))
                                .clicked()
                            {
                                pending_stop = true;
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui
                                .add_enabled(
                                    vm_disk.is_some(),
                                    egui::Button::new("Show Disk in Explorer"),
                                )
                                .clicked()
                            {
                                if let Some(p) = &vm_disk {
                                    show_in_explorer(p);
                                }
                                ui.close_menu();
                            }
                            if ui
                                .add_enabled(
                                    vm_iso.is_some(),
                                    egui::Button::new("Show ISO in Explorer"),
                                )
                                .clicked()
                            {
                                if let Some(p) = &vm_iso {
                                    show_in_explorer(p);
                                }
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui
                                .add_enabled(total_vms > 1, egui::Button::new("Sort VMs (A-Z)"))
                                .clicked()
                            {
                                pending_sort = true;
                                ui.close_menu();
                            }
                        });
                        ui.add_space(4.0);
                    }

                    if let Some(i) = pending_settings {
                        self.selected = i;
                        self.open_settings(SettingsTab::General);
                    }
                    if let Some(i) = pending_clone {
                        self.clone_vm(i);
                    }
                    if let Some(i) = pending_remove {
                        self.remove_vm(i);
                    }
                    if let Some(i) = pending_start {
                        self.selected = i;
                        self.power_on();
                    }
                    if pending_stop {
                        self.stop_running_vm();
                    }
                    if pending_sort {
                        self.sort_vms();
                    }

                    ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                        let count_txt = if self.profiles.len() == 1 {
                            "1 VM · Right-click for menu".to_string()
                        } else {
                            format!("{} VMs · Right-click for menu", self.profiles.len())
                        };
                        ui.label(
                            RichText::new(count_txt)
                                .size(11.0)
                                .color(Color32::from_rgb(0x7D, 0x85, 0x90)),
                        );
                    });
                });
        }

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
                                "RQEM · Rust Quick Emulator v{APP_VERSION} · {}",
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

                if let Some(err) = self.last_error.clone() {
                    egui::Frame::none()
                        .fill(Color32::from_rgb(0x3B, 0x18, 0x1A))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x99, 0x2B, 0x2E)))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(14.0, 9.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.colored_label(
                                    Color32::from_rgb(0xFC, 0xA5, 0xA5),
                                    format!("VM Error: {err}"),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui.small_button("Dismiss").clicked() {
                                            self.last_error = None;
                                        }
                                    },
                                );
                            });
                        });
                    ui.add_space(10.0);
                }

                // Preview / Live Guest Display Stage
                let avail_w = ui.available_width();
                let show_hw = self.power == PowerState::PoweredOff || self.show_hw_running;
                let preview_h = if self.power == PowerState::Running {
                    if show_hw {
                        (ui.available_height() - 260.0).max(260.0)
                    } else {
                        ui.available_height().max(320.0)
                    }
                } else {
                    210.0
                };
                let preview_w = if self.power == PowerState::Running && !show_hw {
                    avail_w
                } else {
                    (avail_w * 0.72).max(420.0).min(avail_w)
                };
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

                if show_hw {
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
                                                RichText::new(format!("{mib} MB"))
                                                    .size(12.0)
                                                    .color(if active {
                                                        Color32::WHITE
                                                    } else {
                                                        Color32::from_rgb(0xC9, 0xD1, 0xD9)
                                                    }),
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
                                    ui.label(RichText::new("Boot Disk").size(13.0).strong());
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
                                    ui.label(
                                        RichText::new("CD/DVD Drive (.iso)").size(13.0).strong(),
                                    );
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
                                        if ui
                                            .add_enabled(!locked, egui::Button::new(label))
                                            .clicked()
                                        {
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
                                        if ui
                                            .add_enabled(!locked, egui::Button::new(label))
                                            .clicked()
                                        {
                                            self.profiles[self.selected].audio = !aud_on;
                                        }
                                    },
                                );
                            });
                        });
                }
            });

        // Poll background update check result if running.
        if let Some(rx) = &self.update_rx {
            if let Ok(status) = rx.try_recv() {
                self.update_status = status;
                self.update_rx = None;
            }
        }

        // Categorized Settings Modal (VirtualBox-style sidebar, real options only, OK/Cancel/Help)
        if self.show_settings {
            if self.settings_draft.is_none() {
                self.settings_draft = Some(self.profiles[self.selected].clone());
            }
            let mut open = self.show_settings;
            let locked = self.power == PowerState::Running;
            let mut check_updates_clicked = false;
            let mut commit_changes = false;
            let mut cancel_changes = false;
            let win_title = format!(
                "{} — Settings",
                self.settings_draft
                    .as_ref()
                    .map(|d| d.name.as_str())
                    .unwrap_or(&self.profiles[self.selected].name)
            );
            egui::Window::new(win_title)
                .id(egui::Id::new("rqem_settings_modal"))
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .fixed_size(Vec2::new(760.0, 490.0))
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    // Top bar with search
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(self.settings_tab.label())
                                .size(15.0)
                                .strong()
                                .color(Color32::from_rgb(0xF0, 0xF4, 0xF8)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_search)
                                    .hint_text("Search settings...")
                                    .desired_width(190.0),
                            );
                        });
                    });
                    ui.add_space(6.0);
                    ui.separator();

                    let body_h = 370.0;
                    let search_q = self.settings_search.trim().to_ascii_lowercase();
                    ui.horizontal_top(|ui| {
                        // Left category rail (explicit vertical layout so items stack cleanly).
                        egui::Frame::none()
                            .fill(Color32::from_rgb(0x12, 0x15, 0x1B))
                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(0x26, 0x2A, 0x34)))
                            .rounding(Rounding::same(6.0))
                            .inner_margin(egui::Margin::same(6.0))
                            .show(ui, |ui| {
                                ui.set_width(154.0);
                                ui.set_min_height(body_h - 14.0);
                                ui.vertical(|ui| {
                                    ui.set_width(142.0);
                                    for tab in SettingsTab::ALL {
                                        let matches_search = search_q.is_empty()
                                            || tab.keywords().contains(&search_q)
                                            || tab.label().to_ascii_lowercase().contains(&search_q);
                                        if !matches_search {
                                            continue;
                                        }
                                        let selected = self.settings_tab == tab;
                                        let bg = if selected {
                                            Color32::from_rgb(0x1D, 0x4E, 0xD8)
                                        } else {
                                            Color32::TRANSPARENT
                                        };
                                        let text_col = if selected {
                                            Color32::WHITE
                                        } else {
                                            Color32::from_rgb(0xC9, 0xD1, 0xD9)
                                        };
                                        let resp = egui::Frame::none()
                                            .fill(bg)
                                            .rounding(Rounding::same(5.0))
                                            .inner_margin(egui::Margin::symmetric(8.0, 7.0))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        RichText::new(tab.tag())
                                                            .size(10.0)
                                                            .strong()
                                                            .color(if selected {
                                                                Color32::from_rgb(0xDB, 0xEA, 0xFE)
                                                            } else {
                                                                Color32::from_rgb(0xE8, 0x6A, 0x2C)
                                                            }),
                                                    );
                                                    ui.label(
                                                        RichText::new(tab.label())
                                                            .size(12.5)
                                                            .color(text_col),
                                                    );
                                                });
                                            })
                                            .response
                                            .interact(egui::Sense::click());
                                        if resp.clicked() {
                                            self.settings_tab = tab;
                                        }
                                        ui.add_space(2.0);
                                    }
                                });
                            });

                        ui.add_space(10.0);

                        // Right panel content (explicit width + vertical layout).
                        ui.vertical(|ui| {
                            ui.set_width(516.0);
                            ui.set_min_height(body_h - 4.0);
                            egui::ScrollArea::vertical()
                                .id_salt("settings_content_scroll")
                                .max_height(body_h - 6.0)
                                .show(ui, |ui| {
                                    ui.set_width(498.0);
                                    if let Some(p) = &mut self.settings_draft {
                                        match self.settings_tab {
                                            SettingsTab::General => {
                                                ui.horizontal(|ui| {
                                                    ui.selectable_value(&mut self.general_sub, GeneralSubTab::Identity, "Identity");
                                                    ui.selectable_value(&mut self.general_sub, GeneralSubTab::Description, "Description");
                                                });
                                                ui.separator();
                                                ui.add_space(6.0);
                                                match self.general_sub {
                                                    GeneralSubTab::Identity => {
                                                        egui::Grid::new("gen_grid")
                                                            .num_columns(2)
                                                            .spacing([18.0, 10.0])
                                                            .show(ui, |ui| {
                                                                ui.label("VM Name");
                                                                ui.add_enabled(!locked, egui::TextEdit::singleline(&mut p.name).desired_width(300.0));
                                                                ui.end_row();
                                                                ui.label("Icon Badge");
                                                                ui.add_enabled_ui(!locked, |ui| {
                                                                    ui.horizontal(|ui| {
                                                                        for badge in ["VM", "LNX", "WIN", "EFI", "ISO"] {
                                                                            ui.selectable_value(&mut p.badge, badge, badge);
                                                                        }
                                                                    });
                                                                });
                                                                ui.end_row();
                                                                ui.label("Disk Format");
                                                                let fmt = p.disk.as_ref().and_then(|d| d.extension()).map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_else(|| "None attached".into());
                                                                ui.label(fmt);
                                                                ui.end_row();
                                                            });
                                                        ui.add_space(10.0);
                                                        ui.label(RichText::new("Tip: Right-click any VM in the sidebar to clone, remove, start, or reveal its disk in Explorer.").size(11.5).color(Color32::from_rgb(0x8B, 0x94, 0x9E)));
                                                    }
                                                    GeneralSubTab::Description => {
                                                        ui.label(RichText::new("Notes & Description").strong().size(13.0));
                                                        ui.add_space(6.0);
                                                        ui.add_enabled(!locked, egui::TextEdit::multiline(&mut p.description).desired_width(460.0).desired_rows(9).hint_text("Optional notes for this VM..."));
                                                    }
                                                }
                                            }
                                            SettingsTab::System => {
                                                ui.horizontal(|ui| {
                                                    ui.selectable_value(&mut self.system_sub, SystemSubTab::Motherboard, "Motherboard");
                                                    ui.selectable_value(&mut self.system_sub, SystemSubTab::Processor, "Processor");
                                                    ui.selectable_value(&mut self.system_sub, SystemSubTab::Acceleration, "Acceleration");
                                                });
                                                ui.separator();
                                                ui.add_space(6.0);
                                                match self.system_sub {
                                                    SystemSubTab::Motherboard => {
                                                        egui::Grid::new("sys_mb_grid")
                                                            .num_columns(2)
                                                            .spacing([18.0, 10.0])
                                                            .show(ui, |ui| {
                                                                ui.label("Base Memory");
                                                                ui.add_enabled_ui(!locked, |ui| {
                                                                    ui.vertical(|ui| {
                                                                        ui.add(egui::Slider::new(&mut p.memory_mib, 128..=8192).step_by(128.0).suffix(" MB"));
                                                                        ui.horizontal(|ui| {
                                                                            for mb in [512u64, 1024, 2048, 4096] {
                                                                                ui.selectable_value(&mut p.memory_mib, mb, format!("{mb} MB"));
                                                                            }
                                                                        });
                                                                    });
                                                                });
                                                                ui.end_row();
                                                                ui.label("Chipset");
                                                                ui.label("Intel 440FX + PIIX4 PM");
                                                                ui.end_row();
                                                                ui.label("Firmware");
                                                                ui.add_enabled_ui(!locked, |ui| {
                                                                    ui.horizontal(|ui| {
                                                                        ui.selectable_value(&mut p.uefi, false, "SeaBIOS (Legacy)");
                                                                        ui.selectable_value(&mut p.uefi, true, "UEFI (EDK II)");
                                                                    });
                                                                });
                                                                ui.end_row();
                                                                if p.uefi {
                                                                    ui.label("UEFI NVRAM (VARS)");
                                                                    ui.add_enabled_ui(!locked, |ui| {
                                                                        ui.horizontal(|ui| {
                                                                            ui.label(basename(&p.uefi_vars, "Volatile (RAM)"));
                                                                            if ui.button("Browse...").clicked() {
                                                                                if let Some(f) = rfd::FileDialog::new().add_filter("UEFI Vars", &["fd", "bin", "vars"]).pick_file() {
                                                                                    p.uefi_vars = Some(f);
                                                                                }
                                                                            }
                                                                            if p.uefi_vars.is_some() && ui.button("Clear").clicked() {
                                                                                p.uefi_vars = None;
                                                                            }
                                                                        });
                                                                    });
                                                                    ui.end_row();
                                                                }
                                                                ui.label("Features");
                                                                ui.vertical(|ui| {
                                                                    ui.label("I/O APIC (82093AA) · ACPI 2.0+ (SPCR) · UTC RTC");
                                                                    ui.add_enabled_ui(!locked, |ui| {
                                                                        ui.checkbox(&mut p.tpm, "Software TPM 2.0 (CRB MMIO)");
                                                                    });
                                                                });
                                                                ui.end_row();
                                                            });
                                                    }
                                                    SystemSubTab::Processor => {
                                                        egui::Grid::new("sys_cpu_grid")
                                                            .num_columns(2)
                                                            .spacing([18.0, 10.0])
                                                            .show(ui, |ui| {
                                                                ui.label("Processors");
                                                                ui.add_enabled_ui(!locked, |ui| {
                                                                    let mut cpus = p.cpus as u32;
                                                                    if ui
                                                                        .add(
                                                                            egui::Slider::new(&mut cpus, 1..=8)
                                                                                .suffix(" vCPU"),
                                                                        )
                                                                        .changed()
                                                                    {
                                                                        p.cpus = cpus as u8;
                                                                    }
                                                                });
                                                                ui.end_row();
                                                                ui.label("Execution Cap");
                                                                ui.add_enabled_ui(!locked, |ui| {
                                                                    let mut cap = p.cpu_cap_pct as u32;
                                                                    if ui
                                                                        .add(
                                                                            egui::Slider::new(&mut cap, 10..=100)
                                                                                .suffix("%"),
                                                                        )
                                                                        .changed()
                                                                    {
                                                                        p.cpu_cap_pct = cap as u8;
                                                                    }
                                                                });
                                                                ui.end_row();
                                                            });
                                                    }
                                                    SystemSubTab::Acceleration => {
                                                        egui::Grid::new("sys_acc_grid")
                                                            .num_columns(2)
                                                            .spacing([18.0, 10.0])
                                                            .show(ui, |ui| {
                                                                ui.label("Backend");
                                                                ui.add_enabled_ui(!locked, |ui| {
                                                                    egui::ComboBox::from_id_salt("accel_combo")
                                                                        .selected_text(match p.accel.as_str() {
                                                                            "whpx" => "WHPX (Hardware)",
                                                                            "tcg" => "TCG (Software)",
                                                                            _ => "Auto (Prefer WHPX)",
                                                                        })
                                                                        .show_ui(ui, |ui| {
                                                                            ui.selectable_value(&mut p.accel, "auto".into(), "Auto (Prefer WHPX)");
                                                                            ui.selectable_value(&mut p.accel, "whpx".into(), "WHPX (Hardware)");
                                                                            ui.selectable_value(&mut p.accel, "tcg".into(), "TCG (Software)");
                                                                        });
                                                                });
                                                                ui.end_row();
                                                                ui.label("Host Platform");
                                                                ui.label(&self.accel_label);
                                                                ui.end_row();
                                                            });
                                                    }
                                                }
                                            }
                                            SettingsTab::Storage => {
                                                ui.label(RichText::new("Storage Controller & Drives").strong().size(13.5));
                                                ui.add_space(6.0);
                                                ui.add_enabled_ui(!locked, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.label("Controller:");
                                                        ui.selectable_value(&mut p.ahci, false, "VirtIO 1.0 Blk (PCI)");
                                                        ui.selectable_value(&mut p.ahci, true, "AHCI SATA (Intel ICH9)");
                                                    });
                                                });
                                                ui.add_space(6.0);
                                                egui::Grid::new("stor_grid")
                                                    .num_columns(2)
                                                    .spacing([18.0, 12.0])
                                                    .show(ui, |ui| {
                                                        ui.label("Boot Disk");
                                                        ui.vertical(|ui| {
                                                            ui.label(basename(&p.disk, "No disk attached"));
                                                            ui.horizontal(|ui| {
                                                                if ui.add_enabled(!locked, egui::Button::new("Browse...")).clicked() {
                                                                    if let Some(f) = rfd::FileDialog::new()
                                                                        .set_title("Select Boot Disk Image")
                                                                        .add_filter("Disk images", &["qcow2", "qcow", "vdi", "vmdk", "vhd", "vhdx", "img", "raw"])
                                                                        .add_filter("All files", &["*"])
                                                                        .pick_file()
                                                                    {
                                                                        p.disk = Some(f);
                                                                    }
                                                                }
                                                                if let Some(path) = p.disk.clone() {
                                                                    if ui.add_enabled(!locked, egui::Button::new("Clear")).clicked() {
                                                                        p.disk = None;
                                                                    }
                                                                    if ui.button("Show in Explorer").clicked() {
                                                                        show_in_explorer(&path);
                                                                    }
                                                                }
                                                            });
                                                        });
                                                        ui.end_row();

                                                        ui.label("CD/DVD Drive");
                                                        ui.vertical(|ui| {
                                                            ui.label(basename(&p.cdrom, "No ISO attached"));
                                                            ui.horizontal(|ui| {
                                                                if ui.add_enabled(!locked, egui::Button::new("Browse...")).clicked() {
                                                                    if let Some(f) = rfd::FileDialog::new()
                                                                        .set_title("Select CD-ROM ISO")
                                                                        .add_filter("ISO images", &["iso"])
                                                                        .add_filter("All files", &["*"])
                                                                        .pick_file()
                                                                    {
                                                                        p.cdrom = Some(f);
                                                                    }
                                                                }
                                                                if let Some(path) = p.cdrom.clone() {
                                                                    if ui.add_enabled(!locked, egui::Button::new("Clear")).clicked() {
                                                                        p.cdrom = None;
                                                                    }
                                                                    if ui.button("Show in Explorer").clicked() {
                                                                        show_in_explorer(&path);
                                                                    }
                                                                }
                                                            });
                                                        });
                                                        ui.end_row();
                                                    });
                                                ui.add_space(10.0);
                                                ui.label(
                                                    RichText::new("Supported formats: QCOW2, VirtualBox VDI, VMware VMDK (monolithicSparse), Hyper-V VHD/VHDX, and raw.")
                                                        .size(11.5)
                                                        .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                                                );
                                            }
                                            SettingsTab::Display => {
                                                ui.label(RichText::new("Graphics Controller").strong().size(13.5));
                                                ui.add_space(6.0);
                                                egui::Grid::new("disp_grid")
                                                    .num_columns(2)
                                                    .spacing([18.0, 10.0])
                                                    .show(ui, |ui| {
                                                        ui.label("Adapter");
                                                        ui.label("Bochs VBE Standard VGA (PCI 00:01.0)");
                                                        ui.end_row();
                                                        ui.label("Video Memory");
                                                        ui.label("16 MiB (BAR0 0x8000_0000)");
                                                        ui.end_row();
                                                        ui.label("Modes");
                                                        ui.label("80x25 Text + 16/32bpp Linear Framebuffer");
                                                        ui.end_row();
                                                    });
                                            }
                                            SettingsTab::Audio => {
                                                ui.label(RichText::new("Audio Device").strong().size(13.5));
                                                ui.add_space(6.0);
                                                ui.add_enabled_ui(!locked, |ui| {
                                                    ui.checkbox(&mut p.audio, "Enable Intel AC97 Audio (PCI 00:03.0)");
                                                });
                                                ui.add_space(6.0);
                                                ui.label(
                                                    RichText::new("Host backend: cpal / WASAPI with automatic null-sink fallback.")
                                                        .size(11.5)
                                                        .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                                                );
                                            }
                                            SettingsTab::Network => {
                                                ui.label(RichText::new("Network Adapter").strong().size(13.5));
                                                ui.add_space(6.0);
                                                ui.add_enabled_ui(!locked, |ui| {
                                                    ui.checkbox(&mut p.net, "Enable VirtIO-Net (PCI 00:02.0) — SLIRP NAT");
                                                });
                                                ui.add_space(8.0);
                                                egui::Grid::new("net_grid")
                                                    .num_columns(2)
                                                    .spacing([18.0, 8.0])
                                                    .show(ui, |ui| {
                                                        ui.label("Guest IP (DHCP)");
                                                        ui.label("10.0.2.15 / 24");
                                                        ui.end_row();
                                                        ui.label("Gateway");
                                                        ui.label("10.0.2.2");
                                                        ui.end_row();
                                                        ui.label("DNS Proxy");
                                                        ui.label("10.0.2.3");
                                                        ui.end_row();
                                                        ui.label("Driver");
                                                        ui.label("Pure-Rust smoltcp (no TAP driver required)");
                                                        ui.end_row();
                                                    });
                                                ui.add_space(10.0);
                                                ui.separator();
                                                ui.add_space(6.0);
                                                ui.label(RichText::new("Port Forwarding (TCP / UDP -> Guest)").strong().size(13.0));
                                                ui.add_space(4.0);
                                                ui.add_enabled_ui(!locked, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.add(
                                                            egui::TextEdit::singleline(&mut self.new_fwd_input)
                                                                .hint_text("2222:22 or udp:5353:53")
                                                                .desired_width(170.0),
                                                        );
                                                        if ui.button("Add Rule").clicked() {
                                                            let rule = self.new_fwd_input.trim().to_string();
                                                            let rest = rule
                                                                .strip_prefix("tcp:")
                                                                .or_else(|| rule.strip_prefix("udp:"))
                                                                .unwrap_or(&rule);
                                                            if let Some((h, g)) = rest.split_once(':') {
                                                                if h.trim().parse::<u16>().is_ok_and(|x| x > 0)
                                                                    && g.trim().parse::<u16>().is_ok_and(|x| x > 0)
                                                                    && !p.port_forwards.contains(&rule)
                                                                {
                                                                    p.port_forwards.push(rule);
                                                                    self.new_fwd_input.clear();
                                                                }
                                                            }
                                                        }
                                                    });
                                                    let mut remove_idx = None;
                                                    for (ri, r) in p.port_forwards.iter().enumerate() {
                                                        ui.horizontal(|ui| {
                                                            ui.label(format!("127.0.0.1:{r} -> 10.0.2.15"));
                                                            if ui.small_button("Remove").clicked() {
                                                                remove_idx = Some(ri);
                                                            }
                                                        });
                                                    }
                                                    if let Some(ri) = remove_idx {
                                                        p.port_forwards.remove(ri);
                                                    }
                                                });
                                            }
                                            SettingsTab::Snapshots => {
                                                ui.label(RichText::new("Offline VM Snapshots").strong().size(13.5));
                                                ui.add_space(4.0);
                                                ui.label(
                                                    RichText::new("Saves the VM configuration and copies the attached disk image when powered off.")
                                                        .size(11.5)
                                                        .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                                                );
                                                ui.add_space(8.0);
                                                ui.add_enabled_ui(!locked, |ui| {
                                                    ui.horizontal(|ui| {
                                                        ui.add(
                                                            egui::TextEdit::singleline(&mut self.new_snap_name)
                                                                .hint_text("Snapshot name...")
                                                                .desired_width(200.0),
                                                        );
                                                        if ui.button("Take Snapshot").clicked() {
                                                            let saved = p.to_saved();
                                                            match storage::take_snapshot(&saved, &self.new_snap_name) {
                                                                Ok(s) => {
                                                                    self.snap_feedback = Some(format!("Saved snapshot '{}'.", s.name));
                                                                    self.new_snap_name.clear();
                                                                }
                                                                Err(e) => {
                                                                    self.snap_feedback = Some(format!("Error: {e}"));
                                                                }
                                                            }
                                                        }
                                                    });
                                                });
                                                if let Some(msg) = &self.snap_feedback {
                                                    ui.label(RichText::new(msg).size(11.5).color(Color32::from_rgb(0x9A, 0xD1, 0xFF)));
                                                }
                                                ui.add_space(8.0);
                                                ui.separator();
                                                let snaps = storage::list_snapshots(&p.name);
                                                if snaps.is_empty() {
                                                    ui.label(RichText::new("No snapshots yet.").color(Color32::from_rgb(0x8B, 0x94, 0x9E)));
                                                } else {
                                                    for s in snaps {
                                                        ui.horizontal(|ui| {
                                                            ui.label(format!("{}  ({} MB, cap {}%)", s.name, s.memory_mib, s.cpu_cap_pct));
                                                            if ui.add_enabled(!locked, egui::Button::new("Restore")).clicked() {
                                                                match storage::restore_snapshot(&s) {
                                                                    Ok(()) => {
                                                                        p.memory_mib = s.memory_mib;
                                                                        p.cpu_cap_pct = s.cpu_cap_pct;
                                                                        p.uefi = s.uefi;
                                                                        p.net = s.net;
                                                                        p.audio = s.audio;
                                                                        self.snap_feedback = Some(format!("Restored '{}'.", s.name));
                                                                    }
                                                                    Err(e) => {
                                                                        self.snap_feedback = Some(format!("Restore failed: {e}"));
                                                                    }
                                                                }
                                                            }
                                                            if ui.add_enabled(!locked, egui::Button::new("Delete")).clicked() {
                                                                let _ = storage::delete_snapshot(&s);
                                                                self.snap_feedback = Some(format!("Deleted '{}'.", s.name));
                                                            }
                                                        });
                                                    }
                                                }
                                            }
                                            SettingsTab::Serial => {
                                                ui.label(RichText::new("Serial Port & Diagnostics").strong().size(13.5));
                                                ui.add_space(6.0);
                                                egui::Grid::new("ser_grid")
                                                    .num_columns(2)
                                                    .spacing([18.0, 8.0])
                                                    .show(ui, |ui| {
                                                        ui.label("COM1 UART");
                                                        ui.label("16550A at 0x3F8 (IRQ 4 / GSI 4, ACPI SPCR)");
                                                        ui.end_row();
                                                    });
                                                ui.add_space(10.0);
                                                ui.add_enabled_ui(!locked, |ui| {
                                                    ui.checkbox(&mut p.verbose, "Enable verbose VM exit logging");
                                                });
                                            }
                                            SettingsTab::Updates => {
                                                ui.label(RichText::new("Software Updates").strong().size(13.5));
                                                ui.add_space(6.0);
                                                ui.label(format!("Installed version: v{APP_VERSION}"));
                                                ui.add_space(8.0);
                                                ui.horizontal(|ui| {
                                                    if ui
                                                        .add_enabled(
                                                            !matches!(self.update_status, UpdateStatus::Checking),
                                                            egui::Button::new("Check for Updates"),
                                                        )
                                                        .clicked()
                                                    {
                                                        check_updates_clicked = true;
                                                    }
                                                    if ui.button("Open Releases Page").clicked() {
                                                        open_url(RELEASES_URL);
                                                    }
                                                });
                                                ui.add_space(8.0);
                                                match &self.update_status {
                                                    UpdateStatus::Idle => {
                                                        ui.label(
                                                            RichText::new("Checks GitHub Releases silently in the background.")
                                                                .size(11.5)
                                                                .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                                                        );
                                                    }
                                                    UpdateStatus::Checking => {
                                                        ui.label("Checking GitHub Releases...");
                                                    }
                                                    UpdateStatus::UpToDate(v) => {
                                                        ui.colored_label(
                                                            Color32::from_rgb(0x3F, 0xB9, 0x50),
                                                            format!("You are up to date (latest: {v})."),
                                                        );
                                                    }
                                                    UpdateStatus::Available { tag, url } => {
                                                        ui.horizontal(|ui| {
                                                            ui.colored_label(
                                                                Color32::from_rgb(0xF5, 0x9E, 0x0B),
                                                                format!("New release available: {tag}"),
                                                            );
                                                            if ui.button("Download Update").clicked() {
                                                                open_url(url);
                                                            }
                                                        });
                                                    }
                                                    UpdateStatus::Error(e) => {
                                                        ui.colored_label(
                                                            Color32::from_rgb(0xF8, 0x71, 0x71),
                                                            format!("Update check failed: {e}"),
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                });
                        });
                    });

                    ui.separator();
                    ui.add_space(4.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Help").clicked() {
                            open_url(WEBSITE_URL);
                        }
                        if ui.button("Cancel").clicked() {
                            cancel_changes = true;
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("  OK  ").color(Color32::WHITE))
                                    .fill(Color32::from_rgb(0x25, 0x63, 0xEB)),
                            )
                            .clicked()
                        {
                            commit_changes = true;
                        }
                    });
                });

            if check_updates_clicked {
                self.start_update_check();
            }
            if commit_changes {
                if let Some(draft) = self.settings_draft.take() {
                    self.profiles[self.selected] = draft;
                    self.persist_profiles();
                }
                self.show_settings = false;
            } else if cancel_changes || !open {
                self.settings_draft = None;
                self.show_settings = false;
            }
        }

        // Guided New VM Setup Wizard
        if self.show_new_vm {
            let mut open = self.show_new_vm;
            let mut create_clicked = false;
            let mut cancel_clicked = false;
            egui::Window::new("Create New Virtual Machine")
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .fixed_size(Vec2::new(480.0, 320.0))
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new("Pick an ISO or disk image to auto-detect OS defaults.")
                            .size(11.5)
                            .color(Color32::from_rgb(0x8B, 0x94, 0x9E)),
                    );
                    ui.add_space(8.0);
                    let d = &mut self.new_vm_draft;
                    egui::Grid::new("new_vm_grid")
                        .num_columns(2)
                        .spacing([16.0, 10.0])
                        .show(ui, |ui| {
                            ui.label("VM Name");
                            ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(260.0));
                            ui.end_row();

                            ui.label("Boot Disk");
                            ui.horizontal(|ui| {
                                ui.label(basename(&d.disk, "None"));
                                if ui.button("Browse...").clicked() {
                                    if let Some(f) = rfd::FileDialog::new()
                                        .add_filter(
                                            "Disk images",
                                            &[
                                                "qcow2", "qcow", "vdi", "vmdk", "vhd", "vhdx",
                                                "img", "raw",
                                            ],
                                        )
                                        .pick_file()
                                    {
                                        if let Some(fname) = f.file_name().and_then(|n| n.to_str())
                                        {
                                            let preset = detect_os_preset(fname);
                                            if preset.name != "Custom VM" {
                                                d.name = preset.name.to_string();
                                                d.badge = preset.badge;
                                                d.memory_mib = preset.memory_mib;
                                                d.uefi = preset.uefi;
                                            }
                                        }
                                        d.disk = Some(f);
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("ISO Image");
                            ui.horizontal(|ui| {
                                ui.label(basename(&d.cdrom, "None"));
                                if ui.button("Browse...").clicked() {
                                    if let Some(f) = rfd::FileDialog::new()
                                        .add_filter("ISO images", &["iso"])
                                        .pick_file()
                                    {
                                        if let Some(fname) = f.file_name().and_then(|n| n.to_str())
                                        {
                                            let preset = detect_os_preset(fname);
                                            if preset.name != "Custom VM" {
                                                d.name = preset.name.to_string();
                                                d.badge = preset.badge;
                                                d.memory_mib = preset.memory_mib;
                                                d.uefi = preset.uefi;
                                            }
                                        }
                                        d.cdrom = Some(f);
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("Memory");
                            ui.horizontal(|ui| {
                                for mb in [512u64, 1024, 2048, 4096] {
                                    ui.selectable_value(&mut d.memory_mib, mb, format!("{mb} MB"));
                                }
                            });
                            ui.end_row();

                            ui.label("Firmware");
                            ui.horizontal(|ui| {
                                ui.selectable_value(&mut d.uefi, false, "SeaBIOS");
                                ui.selectable_value(&mut d.uefi, true, "UEFI (EDK II)");
                            });
                            ui.end_row();

                            ui.label("Devices");
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut d.net, "VirtIO-Net");
                                ui.checkbox(&mut d.audio, "AC97 Audio");
                            });
                            ui.end_row();
                        });
                    ui.add_space(14.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            cancel_clicked = true;
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Create VM").color(Color32::WHITE))
                                    .fill(Color32::from_rgb(0x1F, 0x88, 0x3D)),
                            )
                            .clicked()
                        {
                            create_clicked = true;
                        }
                    });
                });
            if create_clicked {
                let mut vm = self.new_vm_draft.clone();
                if vm.name.trim().is_empty() {
                    vm.name = format!("VM {}", self.profiles.len() + 1);
                }
                self.profiles.push(vm);
                self.selected = self.profiles.len() - 1;
                self.persist_profiles();
                self.show_new_vm = false;
            } else if cancel_clicked || !open {
                self.show_new_vm = false;
            }
        }

        // About Modal (centered, real version, links & update trigger)
        if self.show_about {
            let mut open = self.show_about;
            let mut check_updates_clicked = false;
            egui::Window::new("About RQEM")
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .fixed_size(Vec2::new(430.0, 250.0))
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if let Some(logo) = &self.logo_texture {
                            ui.image((logo.id(), Vec2::new(56.0, 56.0)));
                        }
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("RQEM — Rust Quick Emulator")
                                    .strong()
                                    .size(16.0),
                            );
                            ui.label(format!("Version {APP_VERSION} · Pure Rust x86_64 VMM"));
                            ui.label(format!("Acceleration: {}", self.accel_label));
                            ui.label("Developed by Jojin John · GPL-2.0-or-later");
                        });
                    });
                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            "WHPX & TCG · SeaBIOS & EDK II UEFI · ACPI & IOAPIC\n\
                             VirtIO Blk/Net · QCOW2 (COW, backing files) & Raw\n\
                             Pure-Rust SLIRP NAT · Intel AC97 Audio",
                        )
                        .size(12.0)
                        .color(Color32::from_rgb(0xB0, 0xB8, 0xC4)),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if ui.button("GitHub").clicked() {
                            open_url(REPO_URL);
                        }
                        if ui.button("Website").clicked() {
                            open_url(WEBSITE_URL);
                        }
                        if ui.button("Releases").clicked() {
                            open_url(RELEASES_URL);
                        }
                        if ui.button("Check Updates").clicked() {
                            check_updates_clicked = true;
                            self.show_about = false;
                            self.open_settings(SettingsTab::Updates);
                        }
                    });
                    ui.add_space(8.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            self.show_about = false;
                        }
                    });
                });
            if check_updates_clicked {
                self.start_update_check();
            }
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
            description: "notes".into(),
            disk: Some(PathBuf::from("a.qcow2")),
            cdrom: None,
            memory_mib: 2048,
            cpus: 2,
            cpu_cap_pct: 80,
            net: true,
            audio: false,
            accel: "whpx".into(),
            uefi: true,
            uefi_vars: Some(PathBuf::from("vars.fd")),
            ahci: true,
            tpm: true,
            verbose: true,
            port_forwards: vec!["2222:22".into()],
        };
        let cfg = p.to_config();
        assert_eq!(cfg.memory_mib, 2048);
        assert!(cfg.net);
        assert!(!cfg.audio);
        assert_eq!(cfg.accel, "whpx");
        assert!(cfg.uefi);
        assert_eq!(cfg.uefi_vars, Some(PathBuf::from("vars.fd")));
        assert!(cfg.verbose);
        assert_eq!(cfg.disk, Some(PathBuf::from("a.qcow2")));
    }

    #[test]
    fn os_preset_auto_detection() {
        let kali = detect_os_preset("kali-linux-2026.3-virtualbox-amd64.vdi");
        assert_eq!(kali.name, "Kali Linux");
        assert_eq!(kali.badge, "LNX");
        let ubuntu = detect_os_preset("ubuntu-24.04-desktop-amd64.iso");
        assert_eq!(ubuntu.name, "Ubuntu Linux");
        assert!(ubuntu.uefi);
        let win = detect_os_preset("Win11_24H2_English_x64.iso");
        assert_eq!(win.name, "Windows 11");
        assert_eq!(win.memory_mib, 4096);
        assert!(win.uefi);
        let custom = detect_os_preset("my-disk.raw");
        assert_eq!(custom.name, "Custom VM");
    }

    #[test]
    fn update_version_comparison() {
        assert!(is_newer_version("v0.12.0", "0.11.0"));
        assert!(is_newer_version("1.0.0", "0.11.0"));
        assert!(!is_newer_version("v0.11.0", "0.11.0"));
        assert!(!is_newer_version("v0.10.0", "0.11.0"));
        assert_eq!(
            extract_json_string(
                r#"{"tag_name": "v0.12.0", "html_url": "https://example.com"}"#,
                "tag_name"
            ),
            Some("v0.12.0".to_string())
        );
    }
}
