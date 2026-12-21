//! `rqem` CLI — composition root.
//!
//! Builds the [`Machine`] (RAM + chipset devices), loads BIOS firmware,
//! picks the execution backend (WHPX on Windows, TCG interpreter fallback),
//! and runs. Host interaction that must not block the vCPU thread — stdin
//! feeding the serial queue, Ctrl-C cancellation — runs as tokio tasks /
//! a blocking pool, the Rust analogue of QEMU's chardev backend threads.
//!
//! Copyright (C) 2026 Jojin John — Licensed under GPL-2.0-or-later (see LICENSE).

// Release builds are GUI-subsystem: double-clicking rqem.exe opens only
// the native window, no console. Console-attached flags (--nographic,
// --help, --version) re-attach to the parent console in main() below.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rqem_accel::{
    create_backend_with_cpus, whpx_available, HypervisorBackend, InterpreterBackend, RunOptions,
};
use rqem_core::Machine;
use rqem_devices::serial::InputQueue;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt;

const USAGE: &str = "\
RQEM (Rust Quick Emulator) v0.1 — x86_64 system emulation, inspired by QEMU 11.1.94

USAGE:
    rqem run [OPTIONS]
    rqem img info <path>
    rqem img create <path> <size_mib>
    rqem img resize <path> <new_size_mib>
    rqem img convert <src> <dst.raw>
    rqem img check <path>

OPTIONS:
    --bios <path>        Legacy BIOS image (default: firmware/bios-256k.bin).
                         Loaded at the top of the 1 MiB window, reset at F000:FFF0.
    --uefi               Boot with UEFI firmware (default: firmware/edk2-x86_64-code.fd).
    --uefi-code <path>   Custom UEFI CODE flash image (mapped below 4 GiB).
    --uefi-vars <path>   Writable UEFI VARS NVRAM image (mapped below CODE, saved on exit).
    --disk <path>        Disk image (qcow2/vdi/vmdk/vhd/vhdx/raw).
    --cdrom <path>       CD-ROM ISO image (read-only).
    --ahci               Attach Boot Disk via Intel ICH9 AHCI SATA (/dev/sda) instead of VirtIO-Blk.
    --tpm                Enable Software TPM 2.0 (CRB MMIO at 0xFED40000).
    --share <dir>        Share a host directory via VirtIO-9p (mount tag: rqem-share).
    --kernel <path>      Linux bzImage: direct protected-mode boot (protocol >= 2.06),
                         bypassing BIOS. See rqem-core::linux_boot.
    --initrd <path>      Initramfs image (cpio.gz), loaded at top of RAM.
    --append <string>    Kernel command line (default:
                         console=ttyS0 earlyprintk=serial,ttyS0,115200).
    --nographic          Headless serial-only mode (no GUI window).
    --net <mode>         user (default): virtio-net + SLIRP NAT (10.0.2.15 guest).
                         none: no network device.
    --audio <mode>       on (default): AC97 + host output via cpal, null-sink
                         fallback. none: no audio device.
    --usb <mode>         on (default): UHCI controller + USB Tablet. none: disabled.
    --version            Print version and exit.
    --memory-mib <n>     Guest RAM in MiB (default: 128).
    --cpus <n>           Virtual CPU count (1..=16, default: 1).
    --cpu-cap <1..100>   CPU execution cap percentage (default: 100 = unthrottled).
    --hostfwd <h:g>      Forward host TCP 127.0.0.1:<h> to guest 10.0.2.15:<g>.
    --accel <name>       auto (default) | whpx | tcg
    --max-exits <n>      Stop after n exits (whpx) / instructions (tcg). For smoke tests.
    -v, --verbose        Log early VM exits and device traffic.
    --log-level <lvl>    Set log verbosity (info | debug).
    -h, --help           This text.
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    pub bios: Option<PathBuf>,
    pub uefi: bool,
    pub uefi_code: Option<PathBuf>,
    pub uefi_vars: Option<PathBuf>,
    pub ahci: bool,
    pub tpm: bool,
    pub share: Option<PathBuf>,
    pub disk: Option<PathBuf>,
    pub cdrom: Option<PathBuf>,
    pub kernel: Option<PathBuf>,
    pub initrd: Option<PathBuf>,
    pub append: Option<String>,
    pub memory_mib: u64,
    pub cpus: u8,
    pub cpu_cap_pct: u8,
    pub accel: String,
    pub max_exits: Option<u64>,
    pub verbose: bool,
    pub debug_ahci: bool,
    pub nographic: bool,
    pub net: String,
    pub port_forwards: Vec<rqem_net::PortForwardRule>,
    pub audio: bool,
    pub usb: bool,
}

pub const DEFAULT_CMDLINE: &str = "console=ttyS0 earlyprintk=serial,ttyS0,115200";

impl RunConfig {
    pub fn cmdline(&self) -> String {
        self.append
            .clone()
            .unwrap_or_else(|| DEFAULT_CMDLINE.to_string())
    }
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            bios: None,
            uefi: false,
            uefi_code: None,
            uefi_vars: None,
            ahci: false,
            tpm: false,
            share: None,
            disk: None,
            cdrom: None,
            kernel: None,
            initrd: None,
            append: None,
            memory_mib: 128,
            cpus: 1,
            cpu_cap_pct: 100,
            accel: "auto".to_string(),
            max_exits: None,
            verbose: false,
            debug_ahci: false,
            nographic: false,
            net: "user".to_string(),
            port_forwards: Vec::new(),
            audio: true,
            usb: true,
        }
    }
}

pub fn parse_args(args: &[String]) -> Result<RunConfig, String> {
    // args[0] is the binary name in test harnesses; CLI passes env::args skip(1)-style vec.
    let mut cfg = RunConfig::default();
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        let take_value = |i: &mut usize, flag: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match a.as_str() {
            "--bios" => cfg.bios = Some(PathBuf::from(take_value(&mut i, "--bios")?)),
            "--uefi" => cfg.uefi = true,
            "--ahci" => cfg.ahci = true,
            "--tpm" => cfg.tpm = true,
            "--share" => cfg.share = Some(PathBuf::from(take_value(&mut i, "--share")?)),
            "--uefi-code" => {
                cfg.uefi = true;
                cfg.uefi_code = Some(PathBuf::from(take_value(&mut i, "--uefi-code")?));
            }
            "--uefi-vars" => {
                cfg.uefi = true;
                cfg.uefi_vars = Some(PathBuf::from(take_value(&mut i, "--uefi-vars")?));
            }
            "--disk" => cfg.disk = Some(PathBuf::from(take_value(&mut i, "--disk")?)),
            "--cdrom" => cfg.cdrom = Some(PathBuf::from(take_value(&mut i, "--cdrom")?)),
            "--kernel" => cfg.kernel = Some(PathBuf::from(take_value(&mut i, "--kernel")?)),
            "--initrd" => cfg.initrd = Some(PathBuf::from(take_value(&mut i, "--initrd")?)),
            "--append" => cfg.append = Some(take_value(&mut i, "--append")?),
            "--accel" => cfg.accel = take_value(&mut i, "--accel")?,
            "--memory-mib" => {
                let v = take_value(&mut i, "--memory-mib")?;
                cfg.memory_mib = v.parse().map_err(|_| format!("bad --memory-mib '{v}'"))?;
            }
            "--cpus" => {
                let v = take_value(&mut i, "--cpus")?;
                let n: u8 = v.parse().map_err(|_| format!("bad --cpus '{v}'"))?;
                if !(1..=16).contains(&n) {
                    return Err(format!("--cpus must be between 1 and 16 (got {n})"));
                }
                cfg.cpus = n;
            }
            "--max-exits" => {
                let v = take_value(&mut i, "--max-exits")?;
                cfg.max_exits = Some(v.parse().map_err(|_| format!("bad --max-exits '{v}'"))?);
            }
            "--cpu-cap" => {
                let v = take_value(&mut i, "--cpu-cap")?;
                let n: u8 = v.parse().map_err(|_| format!("bad --cpu-cap '{v}'"))?;
                if !(1..=100).contains(&n) {
                    return Err(format!("--cpu-cap must be between 1 and 100 (got {n})"));
                }
                cfg.cpu_cap_pct = n;
            }
            "--hostfwd" => {
                let v = take_value(&mut i, "--hostfwd")?;
                let rule = rqem_net::PortForwardRule::parse(&v).ok_or_else(|| {
                    format!("bad --hostfwd '{v}' (expected <host_port>:<guest_port>)")
                })?;
                cfg.port_forwards.push(rule);
            }
            "-v" | "--verbose" => cfg.verbose = true,
            "--log-level" => {
                let lvl = take_value(&mut i, "--log-level")?;
                if lvl.eq_ignore_ascii_case("debug") {
                    cfg.debug_ahci = true;
                }
            }
            "--nographic" => cfg.nographic = true,
            "--net" => {
                let v = take_value(&mut i, "--net")?;
                if v != "user" && v != "none" {
                    return Err(format!("bad --net '{v}' (expected user or none)"));
                }
                cfg.net = v;
            }
            "--audio" => {
                let v = take_value(&mut i, "--audio")?;
                cfg.audio = match v.as_str() {
                    "on" => true,
                    "none" | "off" => false,
                    _ => return Err(format!("bad --audio '{v}' (expected on or none)")),
                };
            }
            "--usb" => {
                let v = take_value(&mut i, "--usb")?;
                cfg.usb = match v.as_str() {
                    "on" => true,
                    "none" | "off" => false,
                    _ => return Err(format!("bad --usb '{v}' (expected on or none)")),
                };
            }
            "-h" | "--help" => return Err("help".to_string()),
            other if other.starts_with("--") => return Err(format!("unknown option '{other}'")),
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }
    Ok(cfg)
}

fn run_img_cli(args: &[String]) -> ExitCode {
    let sub = args.first().map(String::as_str).unwrap_or("");
    match sub {
        "info" => {
            let Some(path) = args.get(1) else {
                eprintln!("usage: rqem img info <path>");
                return ExitCode::from(2);
            };
            let p = std::path::Path::new(path);
            let file_size = match std::fs::metadata(p) {
                Ok(m) => m.len(),
                Err(e) => {
                    eprintln!("error: cannot stat {}: {e}", p.display());
                    return ExitCode::from(1);
                }
            };
            match rqem_block::open_image_readonly(p) {
                Ok(dev) => {
                    let vbytes = dev.size_bytes();
                    println!("file:         {}", p.display());
                    println!(
                        "virtual_size: {} bytes ({:.2} MiB)",
                        vbytes,
                        vbytes as f64 / (1024.0 * 1024.0)
                    );
                    println!(
                        "disk_size:    {} bytes ({:.2} MiB)",
                        file_size,
                        file_size as f64 / (1024.0 * 1024.0)
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: cannot open {}: {e}", p.display());
                    ExitCode::from(1)
                }
            }
        }
        "create" => {
            let (Some(path), Some(mib_str)) = (args.get(1), args.get(2)) else {
                eprintln!("usage: rqem img create <path> <size_mib>");
                return ExitCode::from(2);
            };
            let Ok(mib) = mib_str.parse::<u64>() else {
                eprintln!("error: invalid size_mib '{mib_str}'");
                return ExitCode::from(2);
            };
            if mib == 0 {
                eprintln!("error: size_mib must be > 0");
                return ExitCode::from(2);
            }
            let bytes = match mib.checked_mul(1024 * 1024) {
                Some(b) => b,
                None => {
                    eprintln!("error: size_mib overflow");
                    return ExitCode::from(2);
                }
            };
            match std::fs::File::create_new(path).and_then(|f| f.set_len(bytes)) {
                Ok(()) => {
                    println!("created raw disk image {} ({mib} MiB)", path);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: cannot create {path}: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "resize" => {
            let (Some(path), Some(mib_str)) = (args.get(1), args.get(2)) else {
                eprintln!("usage: rqem img resize <path> <new_size_mib>");
                return ExitCode::from(2);
            };
            let Ok(mib) = mib_str.parse::<u64>() else {
                eprintln!("error: invalid new_size_mib '{mib_str}'");
                return ExitCode::from(2);
            };
            let p = std::path::Path::new(path);
            let mut f = match std::fs::OpenOptions::new().read(true).write(true).open(p) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("error: cannot open {path}: {e}");
                    return ExitCode::from(1);
                }
            };
            let mut magic = [0u8; 4];
            use std::io::Read;
            let n = f.read(&mut magic).unwrap_or(0);
            if n == 4 && (&magic == b"QFI\xfb" || &magic == b"KDMV") {
                eprintln!("error: resize is currently supported for raw disk images only");
                return ExitCode::from(1);
            }
            let bytes = match mib.checked_mul(1024 * 1024) {
                Some(b) => b,
                None => {
                    eprintln!("error: new_size_mib overflow");
                    return ExitCode::from(2);
                }
            };
            match f.set_len(bytes) {
                Ok(()) => {
                    println!("resized raw disk image {path} to {mib} MiB");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("error: resize failed: {e}");
                    ExitCode::from(1)
                }
            }
        }
        "convert" => {
            let (Some(src), Some(dst)) = (args.get(1), args.get(2)) else {
                eprintln!("usage: rqem img convert <src> <dst.raw>");
                return ExitCode::from(2);
            };
            let src_path = std::path::Path::new(src);
            let dev = match rqem_block::open_image_readonly(src_path) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("error: cannot open source {src}: {e}");
                    return ExitCode::from(1);
                }
            };
            let total = dev.size_bytes();
            let mut out = match std::fs::File::create_new(dst) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("error: cannot create destination {dst}: {e}");
                    return ExitCode::from(1);
                }
            };
            use std::io::Write;
            let mut buf = vec![0u8; 1024 * 1024];
            let mut off = 0u64;
            while off < total {
                let take = ((total - off) as usize).min(buf.len());
                if let Err(e) = dev.read_at(off, &mut buf[..take]) {
                    eprintln!("error: read failed at offset {off:#x}: {e}");
                    let _ = std::fs::remove_file(dst);
                    return ExitCode::from(1);
                }
                if let Err(e) = out.write_all(&buf[..take]) {
                    eprintln!("error: write failed at offset {off:#x}: {e}");
                    let _ = std::fs::remove_file(dst);
                    return ExitCode::from(1);
                }
                off += take as u64;
            }
            println!(
                "converted {src} -> {dst} ({total} bytes, {:.2} MiB)",
                total as f64 / (1024.0 * 1024.0)
            );
            ExitCode::SUCCESS
        }
        "check" => {
            let Some(path) = args.get(1) else {
                eprintln!("usage: rqem img check <path>");
                return ExitCode::from(2);
            };
            let p = std::path::Path::new(path);
            let dev = match rqem_block::open_image_readonly(p) {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("FAILED: cannot open {}: {e}", p.display());
                    return ExitCode::from(1);
                }
            };
            let total = dev.size_bytes();
            let mut sector = [0u8; 512];
            let probes = if total >= 512 {
                vec![0u64, (total / 2) & !511, total - 512]
            } else {
                vec![]
            };
            for off in probes {
                if let Err(e) = dev.read_at(off, &mut sector) {
                    eprintln!("FAILED: read error at offset {off:#x}: {e}");
                    return ExitCode::from(1);
                }
            }
            println!(
                "OK: {} ({total} bytes, {:.2} MiB)",
                p.display(),
                total as f64 / (1024.0 * 1024.0)
            );
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("usage:\n  rqem img info <path>\n  rqem img create <path> <size_mib>\n  rqem img resize <path> <new_size_mib>\n  rqem img convert <src> <dst.raw>\n  rqem img check <path>");
            ExitCode::from(2)
        }
    }
}

fn save_uefi_vars(machine: &rqem_core::Machine, path: Option<&std::path::Path>) {
    let (Some(vars), Some(path)) = (&machine.uefi_vars, path) else {
        return;
    };
    let mut buf = vec![0u8; vars.data.size() as usize];
    if vars.data.read_bytes(0, &mut buf).is_ok() {
        if let Err(e) = std::fs::write(path, &buf) {
            eprintln!(
                "[rqem] warning: failed to save UEFI vars to {}: {e}",
                path.display()
            );
        }
    }
}

fn default_firmware_path(filename: &str) -> Option<PathBuf> {
    let rel = format!("firmware/{filename}");
    let mut candidates = vec![PathBuf::from(&rel)];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(&rel));
            candidates.push(dir.join("..").join(&rel));
            // Release layout: <root>/target/release/rqem.exe -> <root>/firmware/
            candidates.push(dir.join("../..").join(&rel));
        }
    }
    candidates.push(PathBuf::from("pc-bios").join(filename));
    candidates.into_iter().find(|p| p.exists())
}

fn default_bios_path() -> Option<PathBuf> {
    default_firmware_path("bios-256k.bin")
}

fn default_uefi_path() -> Option<PathBuf> {
    default_firmware_path("edk2-x86_64-code.fd")
}

struct BuiltMachine {
    machine: Machine,
    serial_input: InputQueue,
    entry: rqem_core::EntryPoint,
    slirp_join: Option<std::thread::JoinHandle<()>>,
}

fn build_machine(
    cfg: &RunConfig,
    gui: &rqem_ui::GuiResources,
    stop: &Arc<AtomicBool>,
) -> Result<BuiltMachine, String> {
    let ram_bytes = (cfg.memory_mib * 1024 * 1024) as usize;
    if ram_bytes < 1024 * 1024 {
        return Err("--memory-mib must be at least 1".into());
    }
    gui.vga.lock().unwrap_or_else(|e| e.into_inner()).reset();
    gui.ps2.lock().unwrap_or_else(|e| e.into_inner()).reset();
    let mut machine = Machine::new(ram_bytes);
    let extended_kb = ((ram_bytes - 1024 * 1024) / 1024) as u32;

    // Serial COM1 -> stdout; keep the input handle for the stdin pump.
    let serial = rqem_devices::Serial16550::new(Box::new(io::stdout()));
    let serial_input = serial.input_handle();
    machine.register_pio(0x3F8, 8, Box::new(serial));

    // SeaBIOS debugcon (0x402 in the QEMU-shipped bios-256k.bin) -> stdout.
    machine.register_pio(
        rqem_devices::DEBUGCON_PORT,
        1,
        Box::new(rqem_devices::DebugCon::new(Box::new(io::stdout()))),
    );
    // Bochs/E9 debug port, also to stdout.
    machine.register_pio(
        0xE9,
        1,
        Box::new(rqem_devices::DebugCon::new(Box::new(io::stdout()))),
    );

    let mut pit = rqem_devices::Pit8253::new();
    pit.set_debug(cfg.debug_ahci);
    machine.register_pio(0x61, 1, Box::new(pit.speaker_port()));
    machine.register_pio(0x40, 4, Box::new(pit));
    let pic = Arc::new(Mutex::new(rqem_devices::Pic8259Pair::default()));
    machine.register_pio(0x20, 2, Box::new(rqem_devices::SharedPic(Arc::clone(&pic))));
    machine.register_pio(0xA0, 2, Box::new(rqem_devices::SharedPic(pic)));
    machine.register_pio(0x70, 2, Box::new(rqem_devices::CmosRtc::new(extended_kb)));
    // One 8042 controller spanning 0x60..0x64 (speaker port 0x61 above is
    // registered first, so Machine's first-match dispatch keeps it PIT's).
    let ps2 = rqem_devices::Ps2Controller::from_handle(Arc::clone(&gui.ps2));
    machine.register_pio(0x60, 5, Box::new(ps2));

    // VGA: shared state comes from the caller (GUI creates it up front so
    // the launcher can render before any machine exists).
    let vga_state = Arc::clone(&gui.vga);
    machine.add_memory_hole(0xA_0000, 0x2_0000);
    machine.register_mmio(
        0xA_0000,
        0x2_0000,
        Box::new(rqem_devices::VgaLegacyWindow {
            state: Arc::clone(&vga_state),
        }),
    );
    machine.register_pio(
        0x1CE,
        2,
        Box::new(rqem_devices::VgaDevice::new(Arc::clone(&vga_state))),
    );
    machine.register_pio(
        0x3B0,
        0x30,
        Box::new(rqem_devices::VgaDevice::new(Arc::clone(&vga_state))),
    );
    // One PCI bus behind CF8/CFC, ECAM, and the MMIO aperture router.
    let pci_bus = Arc::new(Mutex::new(rqem_devices::PciBus::new()));
    // PIIX4 PM (00:01.3), ACPI PM timer (0x600..0x640), and QEMU fw_cfg
    // (with e820 + ACPI table-loader) are exposed for both SeaBIOS and UEFI.
    pci_bus.lock().unwrap().add_piix4_pm();
    if cfg.usb {
        let _ = pci_bus.lock().unwrap().add_uhci();
        let mut uhci_inner = rqem_devices::UhciPci::new(Arc::clone(&gui.usb_tablet));
        uhci_inner.set_debug(cfg.debug_ahci);
        let uhci = Arc::new(Mutex::new(uhci_inner));
        struct UhciPortAlias {
            inner: Arc<Mutex<rqem_devices::UhciPci>>,
            base: u16,
            do_tick: bool,
        }
        impl rqem_core::PioDevice for UhciPortAlias {
            fn tick(&mut self, ctx: &mut rqem_core::BusCtx<'_>) {
                if self.do_tick {
                    self.inner.lock().unwrap().tick(ctx);
                }
            }
            fn pio_read(&mut self, port: u16, size: u8, ctx: &mut rqem_core::BusCtx<'_>) -> u64 {
                let mapped = rqem_devices::usb::UHCI_IO_BAR_ADDR + port.saturating_sub(self.base);
                self.inner.lock().unwrap().pio_read(mapped, size, ctx)
            }
            fn pio_write(
                &mut self,
                port: u16,
                size: u8,
                val: u64,
                ctx: &mut rqem_core::BusCtx<'_>,
            ) {
                let mapped = rqem_devices::usb::UHCI_IO_BAR_ADDR + port.saturating_sub(self.base);
                self.inner.lock().unwrap().pio_write(mapped, size, val, ctx);
            }
        }
        machine.register_pio(
            rqem_devices::usb::UHCI_IO_BAR_ADDR,
            0x20,
            Box::new(UhciPortAlias {
                inner: Arc::clone(&uhci),
                base: rqem_devices::usb::UHCI_IO_BAR_ADDR,
                do_tick: true,
            }),
        );
        machine.register_pio(
            0xC100,
            0x20,
            Box::new(UhciPortAlias {
                inner: uhci,
                base: 0xC100,
                do_tick: false,
            }),
        );
    }
    if cfg.tpm {
        machine.register_mmio(
            rqem_devices::tpm::TPM_CRB_BASE,
            rqem_devices::tpm::TPM_CRB_SIZE,
            Box::new(rqem_devices::Tpm2Crb::new()),
        );
    }
    if let Some(share_dir) = &cfg.share {
        if !share_dir.is_dir() {
            return Err(format!(
                "--share '{}' is not a directory",
                share_dir.display()
            ));
        }
        let _ = pci_bus
            .lock()
            .unwrap()
            .add_virtio_9p(share_dir.clone(), "rqem-share");
    }
    let _ = pci_bus
        .lock()
        .unwrap()
        .add_virtio_serial(Arc::new(Mutex::new(
            rqem_devices::VirtioSerialChannel::default(),
        )));
    machine.register_pio(
        0x600,
        0x40,
        Box::new(rqem_devices::pci::AcpiPmIo::default()),
    );
    // Stub APM/SMI command ports (0xB2/0xB3): SeaBIOS writes 0x01 to 0xB3, then
    // 0x00 to 0xB2 and polls `inb(0xB3) == 0`. Clear 0xB3 on 0xB2 write so
    // smm_setup() completes instead of spinning forever without SMM emulation.
    struct ApmPort([u8; 2]);
    impl rqem_core::PioDevice for ApmPort {
        fn pio_read(&mut self, port: u16, _size: u8, _ctx: &mut rqem_core::BusCtx<'_>) -> u64 {
            self.0.get((port - 0xB2) as usize).copied().unwrap_or(0) as u64
        }
        fn pio_write(
            &mut self,
            port: u16,
            _size: u8,
            value: u64,
            _ctx: &mut rqem_core::BusCtx<'_>,
        ) {
            if port == 0xB2 {
                self.0[0] = value as u8;
                self.0[1] = 0; // Acknowledge SMI handshake
            } else if port == 0xB3 {
                self.0[1] = value as u8;
            }
        }
    }
    machine.register_pio(0xB2, 2, Box::new(ApmPort([0, 0])));
    // PCI Reset Control Register (0xCF9): intercept before PciHostBridge
    // (0xCF8..0xCFF) so guest hard resets trigger a clean stop instead of
    // falling through to `int3` at 0xf05fb in SeaBIOS.
    struct ResetPort {
        val: u8,
        stop: Arc<AtomicBool>,
    }
    impl rqem_core::PioDevice for ResetPort {
        fn pio_read(&mut self, _port: u16, _size: u8, _ctx: &mut rqem_core::BusCtx<'_>) -> u64 {
            self.val as u64
        }
        fn pio_write(
            &mut self,
            _port: u16,
            _size: u8,
            value: u64,
            _ctx: &mut rqem_core::BusCtx<'_>,
        ) {
            self.val = value as u8;
            if value & 0x04 != 0 {
                eprintln!("[rqem] guest requested system reset via 0xCF9");
                self.stop.store(true, Ordering::Release);
            }
        }
    }
    machine.register_pio(
        0xCF9,
        1,
        Box::new(ResetPort {
            val: 0,
            stop: Arc::clone(stop),
        }),
    );
    machine.register_pio(
        0x510,
        12,
        Box::new(rqem_devices::FwCfg::new_with_cpus(
            ram_bytes as u64,
            cfg.cpus,
        )),
    );
    machine.register_pio(
        0xCF8,
        8,
        Box::new(rqem_devices::PciHostBridge::with_bus(Arc::clone(&pci_bus))),
    );
    machine.register_mmio(
        rqem_devices::pci::PCI_MMIO_APERTURE_BASE,
        rqem_devices::pci::PCI_MMIO_APERTURE_SIZE,
        Box::new(rqem_devices::PciMmioRouter::new(Arc::clone(&pci_bus))),
    );
    // Upper 32-bit PCI MMIO window above ECAM (0xF000_0000..0xFEC0_0000):
    // SeaBIOS allocates PCI BARs downward from 0xFEC0_0000 (e.g. 0xFD00_0000,
    // 0xFE00_0000, 0xFE01_0000). Without this window, all VirtIO/VGA MMIO
    // reads returned 0 ("modern device without virtio_1 feature bit").
    machine.register_mmio(
        0xF000_0000,
        0x0EC0_0000,
        Box::new(rqem_devices::PciMmioRouter::new(Arc::clone(&pci_bus))),
    );
    // 64-bit PCI MMIO window used by EDK II PciBusDxe for mem64 BARs (VGA/VirtIO).
    machine.register_mmio(
        0x8_0000_0000,
        0x8_0000_0000,
        Box::new(rqem_devices::PciMmioRouter::new(Arc::clone(&pci_bus))),
    );
    machine.register_mmio(
        rqem_devices::pci::PCI_ECAM_BASE,
        0x1000_0000,
        Box::new(rqem_devices::PcieRootComplex::with_bus(
            rqem_devices::pci::PCI_ECAM_BASE,
            Arc::clone(&pci_bus),
        )),
    );
    let mut ioapic = rqem_devices::IoApic::new();
    ioapic.set_debug(cfg.debug_ahci);
    machine.register_mmio(rqem_devices::ioapic::IOAPIC_BASE, 0x1000, Box::new(ioapic));
    {
        let (dev, fb_bar, reg_bar) = pci_bus
            .lock()
            .unwrap()
            .add_vga(Arc::clone(&vga_state))
            .map_err(|e| format!("adding VGA: {e}"))?;
        eprintln!("[rqem] vga-pci at 00:{dev:02x}.0 FB BAR0={fb_bar:#x} REGS BAR2={reg_bar:#x}");
        if cfg.nographic {
            // In headless mode, map the 16 MiB VGA LFB directly into WHPX GPA space
            // to eliminate ~2M MMIO VM exits during EDK II GOP rendering.
            let _ = machine.enable_vga_fb(fb_bar, rqem_devices::vga::VGA_FB_SIZE);
        }
    }
    struct SlirpCleanupGuard {
        join: Option<std::thread::JoinHandle<()>>,
        stop: Arc<AtomicBool>,
    }
    impl Drop for SlirpCleanupGuard {
        fn drop(&mut self) {
            if let Some(j) = self.join.take() {
                self.stop.store(true, Ordering::Release);
                let _ = j.join();
            }
        }
    }
    let mut slirp_guard = SlirpCleanupGuard {
        join: None,
        stop: Arc::clone(stop),
    };
    if cfg.net == "user" {
        let (mut slirp, _unused) = rqem_net::Slirp::new(rqem_net::DEFAULT_GUEST_MAC);
        gui.net_tx.store(0, Ordering::Relaxed);
        gui.net_rx.store(0, Ordering::Relaxed);
        slirp.set_counters(Arc::clone(&gui.net_tx), Arc::clone(&gui.net_rx));
        if !cfg.port_forwards.is_empty() {
            let errs = slirp.set_port_forwards(&cfg.port_forwards);
            for err in errs {
                eprintln!("[rqem] warning: port forward failed: {err}");
            }
        }
        let (handle, join) = slirp.spawn_stoppable(Arc::clone(stop));
        slirp_guard.join = Some(join);
        let (dev, bar) = pci_bus
            .lock()
            .unwrap()
            .add_virtio_net(handle, rqem_net::DEFAULT_GUEST_MAC)
            .map_err(|e| format!("adding virtio-net: {e}"))?;
        eprintln!(
            "[rqem] virtio-net-pci at 00:{dev:02x}.0 BAR0={bar:#x} mac=52:54:00:12:34:56 (SLIRP gateway 10.0.2.2, guest 10.0.2.15)"
        );
    }
    if cfg.audio {
        let sink: rqem_devices::SharedSink = match rqem_devices::CpalSink::try_new() {
            Ok(s) => {
                eprintln!("[rqem] audio: cpal ({})", rqem_devices::AudioSink::name(&s));
                Arc::new(Mutex::new(s))
            }
            Err(e) => {
                eprintln!("[rqem] audio: cpal unavailable ({e}), using null sink");
                Arc::new(Mutex::new(rqem_devices::NullSink::new()))
            }
        };
        let ac97_state = Arc::new(Mutex::new(rqem_devices::Ac97State::new(sink)));
        machine.register_pio(
            rqem_devices::ac97::AC97_IO_BAR_ADDR,
            0x100,
            Box::new(rqem_devices::Ac97MixerPort {
                state: Arc::clone(&ac97_state),
                base: rqem_devices::ac97::AC97_IO_BAR_ADDR,
            }),
        );
        let (dev, bar) = pci_bus
            .lock()
            .unwrap()
            .add_ac97(ac97_state)
            .map_err(|e| format!("adding AC97: {e}"))?;
        eprintln!(
            "[rqem] ac97 at 00:{dev:02x}.0 BM BAR1={bar:#x} MIXER IO={:#x}",
            rqem_devices::ac97::AC97_IO_BAR_ADDR
        );
    }
    // Entry point: direct Linux bzImage boot if --kernel, UEFI flash if --uefi, else BIOS reset.
    let entry = if let Some(kernel_path) = &cfg.kernel {
        if cfg.uefi || cfg.uefi_code.is_some() {
            return Err("--uefi cannot be combined with --kernel".to_string());
        }
        if cfg.bios.is_some() {
            return Err("--bios cannot be combined with --kernel".to_string());
        }
        let kernel = std::fs::read(kernel_path)
            .map_err(|e| format!("cannot read kernel {}: {e}", kernel_path.display()))?;
        let initrd = match &cfg.initrd {
            Some(p) => Some(
                std::fs::read(p).map_err(|e| format!("cannot read initrd {}: {e}", p.display()))?,
            ),
            None => None,
        };
        let cmdline = cfg.cmdline();
        let loaded =
            rqem_core::linux_boot::load_linux(&mut machine, &kernel, initrd.as_deref(), &cmdline)
                .map_err(|e| format!("loading kernel {}: {e}", kernel_path.display()))?;
        {
            eprintln!(
                "[rqem] linux bzImage {} (protocol {:#x}): payload {} bytes at {:#x}, boot_params at {:#x}, cmdline {:?}, initrd {:?}",
                kernel_path.display(),
                loaded.header.protocol,
                loaded.kernel_len,
                loaded.kernel_addr,
                loaded.entry.boot_params,
                cmdline,
                loaded.initrd_addr,
            );
        }
        // Place ACPI tables in the BIOS scan window (0xE0000..0xFFFFF) for
        // direct --kernel boot where no firmware loader runs.
        let acpi = rqem_core::acpi::build_acpi_bundle_with_cpus(0x000E_1000, cfg.cpus);
        machine
            .write_ram(rqem_core::acpi::ACPI_RSDP_BIOS_GPA, &acpi.rsdp)
            .map_err(|e| format!("writing ACPI RSDP: {e}"))?;
        machine
            .write_ram(0x000E_1000, &acpi.tables)
            .map_err(|e| format!("writing ACPI tables: {e}"))?;
        rqem_core::EntryPoint::Linux(loaded.entry)
    } else {
        if cfg.initrd.is_some() {
            return Err("--initrd requires --kernel".to_string());
        }
        if cfg.append.is_some() {
            eprintln!("[rqem] warning: --append ignored without --kernel");
        }
        if cfg.uefi || cfg.uefi_code.is_some() {
            if cfg.bios.is_some() {
                return Err("--uefi cannot be combined with --bios".to_string());
            }
            let uefi_path = match &cfg.uefi_code {
                Some(p) => p.clone(),
                None => default_uefi_path().ok_or_else(|| {
                    "no UEFI firmware found: pass --uefi-code <path> or place edk2-x86_64-code.fd in ./firmware/"
                        .to_string()
                })?,
            };
            let image = std::fs::read(&uefi_path)
                .map_err(|e| format!("cannot read UEFI firmware {}: {e}", uefi_path.display()))?;
            let gpa = machine
                .load_uefi_code(&image)
                .map_err(|e| format!("loading UEFI firmware {}: {e}", uefi_path.display()))?;
            eprintln!(
                "[rqem] loaded UEFI {} ({} bytes) at GPA {gpa:#x}..0x100000000",
                uefi_path.display(),
                image.len(),
            );
            if let Some(vars_path) = &cfg.uefi_vars {
                let vars_image = std::fs::read(vars_path)
                    .map_err(|e| format!("cannot read UEFI vars {}: {e}", vars_path.display()))?;
                let vgpa = machine
                    .load_uefi_vars(&vars_image)
                    .map_err(|e| format!("loading UEFI vars {}: {e}", vars_path.display()))?;
                eprintln!(
                    "[rqem] loaded UEFI vars {} ({} bytes) at GPA {vgpa:#x}..{gpa:#x}",
                    vars_path.display(),
                    vars_image.len(),
                );
            }
            rqem_core::EntryPoint::BiosReset
        } else {
            let bios_path = match &cfg.bios {
                Some(p) => p.clone(),
                None => default_bios_path().ok_or_else(|| {
                    "no BIOS found: pass --bios <path> or place bios-256k.bin in ./firmware/"
                        .to_string()
                })?,
            };
            let image = std::fs::read(&bios_path)
                .map_err(|e| format!("cannot read BIOS {}: {e}", bios_path.display()))?;
            let gpa = machine
                .load_legacy_bios(&image)
                .map_err(|e| format!("loading BIOS {}: {e}", bios_path.display()))?;
            if cfg.verbose {
                eprintln!(
                    "[rqem] loaded BIOS {} ({} bytes) at GPA {gpa:#x}, reset vector {:#x}",
                    bios_path.display(),
                    image.len(),
                    rqem_core::vcpu::RESET_VECTOR_LINEAR
                );
            }
            rqem_core::EntryPoint::BiosReset
        }
    };

    // Attach virtio-blk PCI devices (BARs pre-assigned in the aperture;
    // guests may reprogram them via config space).
    let mut ahci_ports: Vec<rqem_devices::AhciPortConfig> = Vec::new();
    if let Some(disk_path) = &cfg.disk {
        let backend = rqem_block::open_image(disk_path)
            .map_err(|e| format!("opening disk {}: {e}", disk_path.display()))?;
        eprintln!(
            "[rqem] disk {} opened ({} bytes)",
            disk_path.display(),
            backend.size_bytes()
        );
        if cfg.ahci {
            ahci_ports.push(rqem_devices::AhciPortConfig {
                backend,
                is_cdrom: false,
                serial: "RQEM-SATA-0001".to_string(),
            });
        } else {
            let (dev, bar) = pci_bus
                .lock()
                .unwrap()
                .add_virtio_blk(backend, false, "RQEM-HDD-0001")
                .map_err(|e| format!("adding virtio-blk for {}: {e}", disk_path.display()))?;
            eprintln!("[rqem] virtio-blk-pci at 00:{dev:02x}.0 BAR0={bar:#x}");
        }
    }
    if let Some(cdrom_path) = &cfg.cdrom {
        let backend = rqem_block::open_image_readonly(cdrom_path)
            .map_err(|e| format!("opening cdrom {}: {e}", cdrom_path.display()))?;
        eprintln!(
            "[rqem] cdrom {} opened read-only ({} bytes)",
            cdrom_path.display(),
            backend.size_bytes()
        );
        if cfg.ahci {
            ahci_ports.push(rqem_devices::AhciPortConfig {
                backend,
                is_cdrom: true,
                serial: "RQEM-CDROM-0001".to_string(),
            });
        } else {
            let (dev, bar) = pci_bus
                .lock()
                .unwrap()
                .add_virtio_blk(backend, true, "RQEM-CDROM-0001")
                .map_err(|e| format!("adding virtio-blk cdrom {}: {e}", cdrom_path.display()))?;
            eprintln!("[rqem] virtio-blk-pci (cdrom) at 00:{dev:02x}.0 BAR0={bar:#x}");
        }
    }
    if !ahci_ports.is_empty() {
        let n_ports = ahci_ports.len();
        let (dev, abar) = pci_bus
            .lock()
            .unwrap()
            .add_ahci_ports(ahci_ports, cfg.debug_ahci)
            .map_err(|e| format!("adding ahci controller: {e}"))?;
        eprintln!("[rqem] ahci-pci at 00:{dev:02x}.0 ABAR={abar:#x} ({n_ports} port(s))");
    }

    Ok(BuiltMachine {
        machine,
        serial_input,
        entry,
        slirp_join: slirp_guard.join.take(),
    })
}

fn pick_backend(kind: &str, cpus: u8) -> Result<Box<dyn HypervisorBackend>, String> {
    match kind {
        "auto" => {
            let (available, diag) = whpx_available();
            if available {
                if let Ok(b) = create_backend_with_cpus("whpx", cpus) {
                    return Ok(b);
                }
            }
            eprintln!("[rqem] WHPX unavailable ({diag}); falling back to TCG interpreter");
            Ok(Box::new(InterpreterBackend))
        }
        other => create_backend_with_cpus(other, cpus),
    }
}

/// Show the graphical launcher when launched with no boot arguments
/// (double-click, bare `run`): no explicit disk/cdrom/kernel/nographic.
fn should_show_launcher(args: &[String]) -> bool {
    if args.is_empty() {
        return true;
    }
    if args[0] != "run" {
        return false;
    }
    !args[1..].iter().any(|a| {
        matches!(
            a.as_str(),
            "--disk" | "--cdrom" | "--kernel" | "--nographic"
        )
    })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Write panics to %APPDATA%\RQEM\crash.log so GUI-subsystem release builds
    // never vanish silently if a panic occurs.
    std::panic::set_hook(Box::new(|info| {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("RQEM");
        let _ = std::fs::create_dir_all(&base);
        let msg = format!("{info}\n");
        let _ = std::fs::write(base.join("crash.log"), &msg);
        eprintln!("[rqem] PANIC: {msg}");
    }));
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // Release builds are GUI-subsystem (no console): re-attach to the
    // parent console (PowerShell/terminal) when console flags are used,
    // before anything prints. No-op/fails silently when there is none.
    #[cfg(windows)]
    if argv.iter().any(|a| {
        matches!(
            a.as_str(),
            "--nographic" | "--help" | "--version" | "-h" | "-V" | "img"
        )
    }) {
        // ATTACH_PARENT_PROCESS = 0xFFFF_FFFF
        #[allow(unsafe_code)]
        unsafe {
            // SAFETY: Win32 AttachConsole(ATTACH_PARENT_PROCESS) is safe to call
            // at startup before stdout/stderr are used.
            let _ = windows::Win32::System::Console::AttachConsole(u32::MAX);
        }
    }
    if argv.iter().any(|a| a == "--version" || a == "-V") {
        println!("rqem {}", env!("CARGO_PKG_VERSION"));
        println!("Developed by Jojin John");
        return ExitCode::SUCCESS;
    }
    if matches!(argv.first().map(String::as_str), Some("-h" | "--help")) {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    if argv.first().map(String::as_str) == Some("img") {
        return run_img_cli(&argv[1..]);
    }
    let launcher = should_show_launcher(&argv);
    if !launcher && matches!(argv.first().map(String::as_str), Some(s) if s != "run") {
        eprintln!("unknown subcommand '{}'\n\n{USAGE}", argv[0]);
        return ExitCode::from(2);
    }
    let cfg = if launcher {
        RunConfig::default()
    } else {
        match parse_args(&argv[1..]) {
            Ok(c) => c,
            Err(e) if e == "help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("error: {e}\n\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    };

    // Shared peripherals exist before any machine: the launcher renders
    // into this framebuffer and queues input into this PS/2 state; the
    // machine built later (directly or from the launcher) adopts them.
    let gui = rqem_ui::GuiResources {
        framebuffer: Arc::new(std::sync::RwLock::new(rqem_devices::Framebuffer::new(
            640, 400,
        ))),
        vga: Arc::new(Mutex::new(rqem_devices::VgaState::new())),
        ps2: Arc::new(Mutex::new(rqem_devices::Ps2State::default())),
        usb_tablet: Arc::new(Mutex::new(rqem_devices::UsbTabletState::default())),
        net_tx: Arc::new(AtomicU64::new(0)),
        net_rx: Arc::new(AtomicU64::new(0)),
    };

    if launcher {
        let (tx, rx) = std::sync::mpsc::channel::<rqem_ui::VmConfig>();
        let (ev_tx, ev_rx) = std::sync::mpsc::channel::<rqem_ui::VmEvent>();
        let gui_waiter = gui.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel_handle = Arc::new(AtomicU64::new(0));
        let slirp_join = Arc::new(Mutex::new(None));
        let stop_bg = Arc::clone(&stop);
        let cancel_bg = Arc::clone(&cancel_handle);
        let slirp_bg = Arc::clone(&slirp_join);
        let (whpx_ok, _) = whpx_available();
        let accel_label = if whpx_ok {
            "Windows Hypervisor Platform (WHPX)".to_string()
        } else {
            "TCG Interpreter (Software)".to_string()
        };
        let launcher_thread = std::thread::spawn(move || {
            while let Ok(vm) = rx.recv() {
                stop_bg.store(false, Ordering::Relaxed);
                let cfg2 = RunConfig {
                    disk: vm.disk,
                    cdrom: vm.cdrom,
                    memory_mib: vm.memory_mib,
                    cpus: vm.cpus.clamp(1, 16),
                    cpu_cap_pct: vm.cpu_cap_pct.clamp(1, 100),
                    net: if vm.net { "user".into() } else { "none".into() },
                    port_forwards: vm
                        .port_forwards
                        .iter()
                        .filter_map(|s| rqem_net::PortForwardRule::parse(s))
                        .collect(),
                    audio: vm.audio,
                    accel: vm.accel,
                    uefi: vm.uefi,
                    uefi_vars: vm.uefi_vars,
                    ahci: vm.ahci,
                    tpm: vm.tpm,
                    verbose: vm.verbose,
                    ..Default::default()
                };
                let mut vcpu_thread: Option<
                    std::thread::JoinHandle<Result<rqem_accel::RunStats, String>>,
                > = None;
                let built = build_machine(&cfg2, &gui_waiter, &stop_bg).and_then(|bm| {
                    let BuiltMachine {
                        machine,
                        serial_input: _,
                        entry,
                        slirp_join: s_join,
                    } = bm;
                    *slirp_bg.lock().unwrap() = s_join;
                    if stop_bg.load(Ordering::Acquire) {
                        stop_bg.store(true, Ordering::Release);
                        if let Some(j) = slirp_bg.lock().unwrap().take() {
                            let _ = j.join();
                        }
                        return Ok(());
                    }
                    let mut backend = pick_backend(&cfg2.accel, cfg2.cpus)?;
                    eprintln!("[rqem] backend: {}", backend.name());
                    cancel_bg.store(backend.cancel_handle(), Ordering::Release);
                    let opts = RunOptions {
                        entry,
                        stop: Arc::clone(&stop_bg),
                        cpu_cap_pct: cfg2.cpu_cap_pct,
                        ..Default::default()
                    };
                    let cancel_clear = Arc::clone(&cancel_bg);
                    let t = std::thread::spawn(move || {
                        struct ClearOnDrop(Arc<AtomicU64>);
                        impl Drop for ClearOnDrop {
                            fn drop(&mut self) {
                                self.0.store(0, Ordering::Release);
                            }
                        }
                        let _clear = ClearOnDrop(cancel_clear);
                        let mut machine = machine;
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            backend.run(&mut machine, &opts)
                        }));
                        match res {
                            Ok(r) => r,
                            Err(payload) => {
                                let msg = payload
                                    .downcast_ref::<&str>()
                                    .copied()
                                    .or_else(|| {
                                        payload.downcast_ref::<String>().map(|s| s.as_str())
                                    })
                                    .unwrap_or("unknown panic");
                                Err(format!("internal vCPU panic: {msg}"))
                            }
                        }
                    });
                    vcpu_thread = Some(t);
                    let _ = ev_tx.send(rqem_ui::VmEvent::Running);
                    Ok(())
                });
                let mut had_error = false;
                if let Err(e) = built {
                    eprintln!("[rqem] launcher VM failed to start: {e}");
                    let _ = ev_tx.send(rqem_ui::VmEvent::Error(e));
                    had_error = true;
                }
                if let Some(t) = vcpu_thread {
                    match t.join() {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => {
                            eprintln!("[rqem] launcher VM exited with error: {e}");
                            let _ = ev_tx.send(rqem_ui::VmEvent::Error(e));
                            had_error = true;
                        }
                        Err(_) => {
                            let _ = ev_tx
                                .send(rqem_ui::VmEvent::Error("vCPU thread panicked".to_string()));
                            had_error = true;
                        }
                    }
                }
                let slirp_handle = slirp_bg.lock().unwrap().take();
                if let Some(j) = slirp_handle {
                    let _ = j.join();
                }
                if !had_error {
                    let _ = ev_tx.send(rqem_ui::VmEvent::Stopped);
                }
            }
        });
        rqem_ui::run_gui(
            gui,
            rqem_ui::GuiMode::Launcher {
                defaults: rqem_ui::LauncherDefaults::default(),
                tx,
                stop_vm: Arc::clone(&stop),
                events: ev_rx,
                accel_label,
            },
        );
        stop.store(true, Ordering::Relaxed);
        let ch = cancel_handle.load(Ordering::Relaxed);
        if ch != 0 {
            #[cfg(target_os = "windows")]
            rqem_accel::whpx::cancel_partition(ch);
        }
        let _ = launcher_thread.join();
        let slirp_handle = slirp_join.lock().unwrap().take();
        if let Some(j) = slirp_handle {
            let _ = j.join();
        }
        std::process::exit(0);
    }

    let stop = Arc::new(AtomicBool::new(false));
    let BuiltMachine {
        machine,
        serial_input,
        entry,
        slirp_join,
    } = match build_machine(&cfg, &gui, &stop) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut backend = match pick_backend(&cfg.accel, cfg.cpus) {
        Ok(b) => b,
        Err(e) => {
            stop.store(true, Ordering::Relaxed);
            if let Some(j) = slirp_join {
                let _ = j.join();
            }
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("[rqem] backend: {}", backend.name());

    let opts = RunOptions {
        max_exits: cfg.max_exits,
        stop: Arc::clone(&stop),
        verbose: cfg.verbose,
        entry,
        cpu_cap_pct: cfg.cpu_cap_pct,
    };
    let cancel_handle = Arc::new(AtomicU64::new(backend.cancel_handle()));

    if !cfg.nographic {
        // GUI mode: vCPU on a blocking thread, eframe event loop on main thread.
        let cancel_clear = Arc::clone(&cancel_handle);
        let run_join = tokio::task::spawn_blocking(move || {
            struct ClearOnDrop(Arc<AtomicU64>);
            impl Drop for ClearOnDrop {
                fn drop(&mut self) {
                    self.0.store(0, Ordering::Release);
                }
            }
            let _clear = ClearOnDrop(cancel_clear);
            let mut machine = machine;
            let res = backend.run(&mut machine, &opts);
            save_uefi_vars(&machine, cfg.uefi_vars.as_deref());
            res
        });
        eprintln!("[rqem] GUI mode (close the window to quit, --nographic for headless)");
        rqem_ui::run_gui(gui, rqem_ui::GuiMode::Direct);
        stop.store(true, Ordering::Release);
        let ch = cancel_handle.load(Ordering::Acquire);
        if ch != 0 {
            #[cfg(target_os = "windows")]
            rqem_accel::whpx::cancel_partition(ch);
        }
        let _ = run_join.await;
        if let Some(j) = slirp_join {
            let _ = j.join();
        }
        std::process::exit(0);
    }

    // stdin -> serial RX queue (never blocks the vCPU thread).
    let stdin_task = {
        let queue = Arc::clone(&serial_input);
        tokio::spawn(async move {
            let mut stdin = tokio::io::stdin();
            let mut buf = [0u8; 256];
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut q = queue.lock().unwrap();
                        q.extend(buf[..n].iter().copied());
                    }
                }
            }
        })
    };

    // Ctrl-C -> cooperative stop (+ WHPX cancel so a long VM run unwraps).
    let ctrlc_task = {
        let stop = Arc::clone(&stop);
        let cancel_ctrlc = Arc::clone(&cancel_handle);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                stop.store(true, Ordering::Release);
                let ch = cancel_ctrlc.load(Ordering::Acquire);
                if ch != 0 {
                    #[cfg(target_os = "windows")]
                    rqem_accel::whpx::cancel_partition(ch);
                }
                eprintln!("\n[rqem] Ctrl-C: stopping guest...");
            }
        })
    };

    let cancel_clear = Arc::clone(&cancel_handle);
    let run_result = tokio::task::spawn_blocking(move || {
        struct ClearOnDrop(Arc<AtomicU64>);
        impl Drop for ClearOnDrop {
            fn drop(&mut self) {
                self.0.store(0, Ordering::Release);
            }
        }
        let _clear = ClearOnDrop(cancel_clear);
        let mut machine = machine;
        let res = backend.run(&mut machine, &opts);
        save_uefi_vars(&machine, cfg.uefi_vars.as_deref());
        res
    })
    .await;

    stdin_task.abort();
    ctrlc_task.abort();
    stop.store(true, Ordering::Relaxed);
    if let Some(j) = slirp_join {
        let _ = j.join();
    }

    let code = match run_result {
        Ok(Ok(stats)) => {
            eprintln!(
                "[rqem] stopped: {} (exits={}, io={}, mmio={}, cpuid={}, msr={}, instructions={})",
                stats.end_reason,
                stats.exits,
                stats.io_exits,
                stats.mmio_exits,
                stats.cpuid_exits,
                stats.msr_exits,
                stats.instructions
            );
            0
        }
        Ok(Err(e)) => {
            eprintln!("error: guest run failed: {e}");
            1
        }
        Err(e) => {
            eprintln!("error: backend task panicked/failed to join: {e}");
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_defaults_and_flags() {
        let cfg = parse_args(&[]).unwrap();
        assert_eq!(cfg.memory_mib, 128);
        assert_eq!(cfg.accel, "auto");
        assert_eq!(cfg.net, "user");
        assert!(cfg.audio);
        assert!(!cfg.nographic);

        let cfg = parse_args(&[
            "--bios".into(),
            "firmware/bios-256k.bin".into(),
            "--memory-mib".into(),
            "512".into(),
            "--accel".into(),
            "whpx".into(),
            "--max-exits".into(),
            "1000".into(),
            "--kernel".into(),
            "bzImage".into(),
            "--initrd".into(),
            "initramfs.cpio.gz".into(),
            "--append".into(),
            "console=ttyS0 panic=-1".into(),
            "--net".into(),
            "none".into(),
            "--audio".into(),
            "none".into(),
            "-v".into(),
        ])
        .unwrap();
        assert_eq!(cfg.memory_mib, 512);
        assert_eq!(cfg.accel, "whpx");
        assert_eq!(cfg.max_exits, Some(1000));
        assert!(cfg.verbose);
        assert_eq!(cfg.cmdline(), "console=ttyS0 panic=-1");
        assert_eq!(cfg.net, "none");
        assert!(!cfg.audio);
        assert_eq!(cfg.initrd.unwrap().to_string_lossy(), "initramfs.cpio.gz");

        // Default cmdline when --append omitted.
        let cfg = parse_args(&["--kernel".into(), "bzImage".into()]).unwrap();
        assert_eq!(cfg.cmdline(), DEFAULT_CMDLINE);
    }

    #[test]
    fn parse_errors_on_unknown() {
        assert!(parse_args(&["--nope".into()]).is_err());
        assert!(parse_args(&["--bios".into()]).is_err());
    }

    #[test]
    fn launcher_decision() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(should_show_launcher(&v(&[])), "no args -> launcher");
        assert!(should_show_launcher(&v(&["run"])), "bare run -> launcher");
        assert!(!should_show_launcher(&v(&["run", "--disk", "a.img"])));
        assert!(!should_show_launcher(&v(&["run", "--cdrom", "a.iso"])));
        assert!(!should_show_launcher(&v(&["run", "--kernel", "bz"])));
        assert!(!should_show_launcher(&v(&["run", "--nographic"])));
        assert!(!should_show_launcher(&v(&["bogus"])));
        assert!(!should_show_launcher(&v(&["--help"])));
    }

    #[test]
    fn failed_build_machine_stops_and_joins_slirp_without_leaking() {
        let cfg = RunConfig {
            memory_mib: 16,
            net: "user".into(),
            audio: false,
            kernel: Some(PathBuf::from("nonexistent_kernel_for_test.bin")),
            ..Default::default()
        };
        let gui = rqem_ui::GuiResources {
            framebuffer: Arc::new(std::sync::RwLock::new(rqem_devices::Framebuffer::new(
                640, 400,
            ))),
            vga: Arc::new(Mutex::new(rqem_devices::VgaState::new())),
            ps2: Arc::new(Mutex::new(rqem_devices::Ps2State::default())),
            usb_tablet: Arc::new(Mutex::new(rqem_devices::UsbTabletState::default())),
            net_tx: Arc::new(AtomicU64::new(0)),
            net_rx: Arc::new(AtomicU64::new(0)),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let res = build_machine(&cfg, &gui, &stop);
        assert!(res.is_err());
        assert!(
            stop.load(Ordering::Acquire),
            "SLIRP stop flag must be set when build_machine fails midway"
        );
    }

    #[test]
    fn parse_uefi_flags_and_reject_conflicts() {
        let cfg = parse_args(&["--uefi".into(), "--nographic".into()]).unwrap();
        assert!(cfg.uefi);
        assert!(cfg.uefi_code.is_none());

        let cfg2 = parse_args(&["--uefi-code".into(), "OVMF.fd".into()]).unwrap();
        assert!(cfg2.uefi);
        assert_eq!(cfg2.uefi_code.unwrap().to_string_lossy(), "OVMF.fd");

        let gui = rqem_ui::GuiResources {
            framebuffer: Arc::new(std::sync::RwLock::new(rqem_devices::Framebuffer::new(
                640, 400,
            ))),
            vga: Arc::new(Mutex::new(rqem_devices::VgaState::new())),
            ps2: Arc::new(Mutex::new(rqem_devices::Ps2State::default())),
            usb_tablet: Arc::new(Mutex::new(rqem_devices::UsbTabletState::default())),
            net_tx: Arc::new(AtomicU64::new(0)),
            net_rx: Arc::new(AtomicU64::new(0)),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let conflict_bios = RunConfig {
            uefi: true,
            bios: Some(PathBuf::from("bios.bin")),
            net: "none".into(),
            audio: false,
            ..Default::default()
        };
        assert!(build_machine(&conflict_bios, &gui, &stop).is_err());
        let conflict_kernel = RunConfig {
            uefi: true,
            kernel: Some(PathBuf::from("bzImage")),
            net: "none".into(),
            audio: false,
            ..Default::default()
        };
        assert!(build_machine(&conflict_kernel, &gui, &stop).is_err());
    }
}
