//! Zero-dependency persistence for VM profiles and offline VM snapshots.
//!
//! Profiles are stored under `%APPDATA%\RQEM\vms.cfg` (or `$HOME/.config/rqem/vms.cfg`
//! on non-Windows). Offline snapshots copy the attached disk image (if any) and
//! store the VM configuration alongside it.
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct SavedSnapshot {
    pub name: String,
    pub vm_name: String,
    pub disk_copy: Option<PathBuf>,
    pub orig_disk: Option<PathBuf>,
    pub memory_mib: u64,
    pub cpu_cap_pct: u8,
    pub uefi: bool,
    pub net: bool,
    pub audio: bool,
}

#[derive(Debug, Clone)]
pub struct SavedVm {
    pub name: String,
    pub badge: String,
    pub description: String,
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

pub fn data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("RQEM");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".config").join("rqem");
    }
    std::env::temp_dir().join("RQEM")
}

fn profiles_path() -> PathBuf {
    data_dir().join("vms.cfg")
}

fn snapshots_dir(vm_name: &str) -> PathBuf {
    let safe: String = vm_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    data_dir().join("snapshots").join(if safe.is_empty() {
        "vm".to_string()
    } else {
        safe
    })
}

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "")
        .replace('=', "\\e")
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('e') => out.push('='),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn save_profiles(vms: &[SavedVm]) {
    save_profiles_to(&profiles_path(), vms);
}

pub fn save_profiles_to(path: &Path, vms: &[SavedVm]) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut out = String::new();
    for vm in vms {
        out.push_str("[vm]\n");
        out.push_str(&format!("name={}\n", escape(&vm.name)));
        out.push_str(&format!("badge={}\n", escape(&vm.badge)));
        out.push_str(&format!("desc={}\n", escape(&vm.description)));
        if let Some(d) = &vm.disk {
            out.push_str(&format!("disk={}\n", escape(&d.display().to_string())));
        }
        if let Some(c) = &vm.cdrom {
            out.push_str(&format!("cdrom={}\n", escape(&c.display().to_string())));
        }
        out.push_str(&format!("mem={}\n", vm.memory_mib));
        out.push_str(&format!("cpus={}\n", vm.cpus.clamp(1, 16)));
        out.push_str(&format!("cpu_cap={}\n", vm.cpu_cap_pct.clamp(1, 100)));
        out.push_str(&format!("net={}\n", vm.net));
        out.push_str(&format!("audio={}\n", vm.audio));
        out.push_str(&format!("accel={}\n", escape(&vm.accel)));
        out.push_str(&format!("uefi={}\n", vm.uefi));
        out.push_str(&format!("ahci={}\n", vm.ahci));
        out.push_str(&format!("tpm={}\n", vm.tpm));
        if let Some(v) = &vm.uefi_vars {
            out.push_str(&format!("uefi_vars={}\n", escape(&v.display().to_string())));
        }
        out.push_str(&format!("verbose={}\n", vm.verbose));
        if !vm.port_forwards.is_empty() {
            out.push_str(&format!("fwd={}\n", escape(&vm.port_forwards.join(","))));
        }
    }
    let _ = std::fs::write(path, out);
}

pub fn load_profiles() -> Vec<SavedVm> {
    load_profiles_from(&profiles_path())
}

pub fn load_profiles_from(path: &Path) -> Vec<SavedVm> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cur: Option<SavedVm> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line == "[vm]" {
            if let Some(vm) = cur.take() {
                out.push(vm);
            }
            cur = Some(SavedVm {
                name: "VM".to_string(),
                badge: "VM".to_string(),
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
            });
            continue;
        }
        let Some(vm) = cur.as_mut() else {
            continue;
        };
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let val = unescape(v);
        match k {
            "name" if !val.is_empty() => vm.name = val,
            "badge" if !val.is_empty() => vm.badge = val,
            "desc" => vm.description = val,
            "disk" if !val.is_empty() => vm.disk = Some(PathBuf::from(val)),
            "cdrom" if !val.is_empty() => vm.cdrom = Some(PathBuf::from(val)),
            "mem" => {
                if let Ok(m) = val.parse::<u64>() {
                    vm.memory_mib = m.clamp(128, 16384);
                }
            }
            "cpus" => {
                if let Ok(c) = val.parse::<u8>() {
                    vm.cpus = c.clamp(1, 16);
                }
            }
            "cpu_cap" => {
                if let Ok(c) = val.parse::<u8>() {
                    vm.cpu_cap_pct = c.clamp(1, 100);
                }
            }
            "net" => vm.net = val == "true",
            "audio" => vm.audio = val == "true",
            "accel" => vm.accel = val,
            "uefi" => vm.uefi = val == "true",
            "ahci" => vm.ahci = val == "true",
            "tpm" => vm.tpm = val == "true",
            "uefi_vars" if !val.is_empty() => vm.uefi_vars = Some(PathBuf::from(val)),
            "verbose" => vm.verbose = val == "true",
            "fwd" => {
                vm.port_forwards = val
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            _ => {}
        }
    }
    if let Some(vm) = cur {
        out.push(vm);
    }
    out
}

pub fn list_snapshots(vm_name: &str) -> Vec<SavedSnapshot> {
    let dir = snapshots_dir(vm_name);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("snap") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        let mut s = SavedSnapshot {
            name: p
                .file_stem()
                .map(|x| x.to_string_lossy().to_string())
                .unwrap_or_default(),
            vm_name: vm_name.to_string(),
            disk_copy: None,
            orig_disk: None,
            memory_mib: 1024,
            cpu_cap_pct: 100,
            uefi: false,
            net: true,
            audio: true,
        };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let val = unescape(v);
            match k {
                "name" if !val.is_empty() => s.name = val,
                "disk_copy" if !val.is_empty() => s.disk_copy = Some(PathBuf::from(val)),
                "orig_disk" if !val.is_empty() => s.orig_disk = Some(PathBuf::from(val)),
                "mem" => {
                    if let Ok(m) = val.parse() {
                        s.memory_mib = m;
                    }
                }
                "cpu_cap" => {
                    if let Ok(c) = val.parse() {
                        s.cpu_cap_pct = c;
                    }
                }
                "uefi" => s.uefi = val == "true",
                "net" => s.net = val == "true",
                "audio" => s.audio = val == "true",
                _ => {}
            }
        }
        out.push(s);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn take_snapshot(vm: &SavedVm, snap_name: &str) -> Result<SavedSnapshot, String> {
    let clean: String = snap_name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        return Err("snapshot name cannot be empty".into());
    }
    let dir = snapshots_dir(&vm.name);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create snapshot folder: {e}"))?;
    let file_stem = clean.replace(' ', "_");

    let disk_copy = if let Some(src) = &vm.disk {
        let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("disk");
        let dst = dir.join(format!("{file_stem}.{ext}"));
        std::fs::copy(src, &dst).map_err(|e| format!("copying disk image failed: {e}"))?;
        Some(dst)
    } else {
        None
    };

    let meta_path = dir.join(format!("{file_stem}.snap"));
    let mut meta = String::new();
    meta.push_str(&format!("name={}\n", escape(&clean)));
    if let Some(dc) = &disk_copy {
        meta.push_str(&format!(
            "disk_copy={}\n",
            escape(&dc.display().to_string())
        ));
    }
    if let Some(od) = &vm.disk {
        meta.push_str(&format!(
            "orig_disk={}\n",
            escape(&od.display().to_string())
        ));
    }
    meta.push_str(&format!("mem={}\n", vm.memory_mib));
    meta.push_str(&format!("cpu_cap={}\n", vm.cpu_cap_pct));
    meta.push_str(&format!("uefi={}\n", vm.uefi));
    meta.push_str(&format!("net={}\n", vm.net));
    meta.push_str(&format!("audio={}\n", vm.audio));
    std::fs::write(&meta_path, meta).map_err(|e| format!("writing snapshot metadata: {e}"))?;

    Ok(SavedSnapshot {
        name: clean,
        vm_name: vm.name.clone(),
        disk_copy,
        orig_disk: vm.disk.clone(),
        memory_mib: vm.memory_mib,
        cpu_cap_pct: vm.cpu_cap_pct,
        uefi: vm.uefi,
        net: vm.net,
        audio: vm.audio,
    })
}

pub fn restore_snapshot(snap: &SavedSnapshot) -> Result<(), String> {
    if let (Some(copy), Some(orig)) = (&snap.disk_copy, &snap.orig_disk) {
        std::fs::copy(copy, orig).map_err(|e| format!("restoring disk image failed: {e}"))?;
    }
    Ok(())
}

pub fn delete_snapshot(snap: &SavedSnapshot) -> Result<(), String> {
    let dir = snapshots_dir(&snap.vm_name);
    let file_stem = snap.name.replace(' ', "_");
    let _ = std::fs::remove_file(dir.join(format!("{file_stem}.snap")));
    if let Some(copy) = &snap.disk_copy {
        let _ = std::fs::remove_file(copy);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_roundtrip_with_escaping() {
        let path = std::env::temp_dir().join("rqem_storage_test.cfg");
        let vms = vec![SavedVm {
            name: "Kali=Linux".into(),
            badge: "LNX".into(),
            description: "line1\nline2".into(),
            disk: Some(PathBuf::from("C:\\VMs\\kali.vdi")),
            cdrom: None,
            memory_mib: 2048,
            cpus: 2,
            cpu_cap_pct: 75,
            net: true,
            audio: false,
            accel: "whpx".into(),
            uefi: true,
            uefi_vars: None,
            ahci: false,
            tpm: true,
            verbose: true,
            port_forwards: vec!["2222:22".into(), "8080:80".into()],
        }];
        save_profiles_to(&path, &vms);
        let loaded = load_profiles_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Kali=Linux");
        assert_eq!(loaded[0].description, "line1\nline2");
        assert_eq!(loaded[0].cpu_cap_pct, 75);
        assert_eq!(loaded[0].port_forwards, vec!["2222:22", "8080:80"]);
    }
}
