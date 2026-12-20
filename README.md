<p align="center">
  <img src="docs/assets/logo.png" width="120" height="120" alt="RQEM Logo" />
</p>

<h1 align="center">RQEM</h1>

<p align="center"><em>Rust Quick Emulator — pure-Rust x86_64 virtual machine monitor.</em></p>

<p align="center"><em>Native Windows WHPX acceleration, eframe/egui VM Launcher, SeaBIOS + EDK II UEFI, ACPI/IOAPIC, VirtIO 1.0, pure-Rust SLIRP NAT, and Intel AC97 audio — zero C, zero MSYS2, zero GLib.</em></p>

<p align="center">
  <a href="https://github.com/jojin1709/rqem/releases/latest"><img src="https://img.shields.io/github/v/release/jojin1709/rqem?style=flat-square&color=5aa2ff" alt="Latest Release"></a>
  <a href="https://github.com/jojin1709/rqem/actions/workflows/release.yml"><img src="https://img.shields.io/github/actions/workflow/status/jojin1709/rqem/release.yml?branch=main&style=flat-square&label=build" alt="Build"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-GPL--2.0--or--later-30363d?style=flat-square" alt="License"></a>
  <a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/Made%20with-Rust-dea584?style=flat-square&logo=rust&logoColor=white" alt="Made with Rust"></a>
  <br>
  <a href="https://github.com/jojin1709/rqem"><img src="https://img.shields.io/github/stars/jojin1709/rqem?style=social" alt="GitHub stars"></a>
  <a href="https://github.com/sponsors/jojin1709"><img src="https://img.shields.io/github/sponsors/jojin1709?style=social&label=Sponsor" alt="GitHub Sponsors"></a>
</p>

<p align="center">100% Pure Rust · 8-crate workspace · Windows WHPX + TCG interpreter · No TAP driver needed</p>

<p align="center">
  <a href="https://jojin1709.github.io/rqem/">Website</a> ·
  <a href="https://github.com/jojin1709/rqem/releases/latest">Download</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="https://github.com/jojin1709/rqem/issues">Issues</a> ·
  <a href="THIRD_PARTY_NOTICES.md">Third-Party Notices</a> ·
  <a href="LICENSE">License</a>
</p>

<p align="center">Made in India 🇮🇳 by <a href="https://github.com/jojin1709">JOJIN JOHN</a> · <a href="https://github.com/sponsors/jojin1709">❤️ Sponsor me</a> · <a href="https://www.linkedin.com/in/jojin-john/">LinkedIn</a></p>

<sub>RQEM ships SeaBIOS, VGABIOS, and TianoCore EDK II UEFI firmware binaries under their respective open-source licenses — see <a href="THIRD_PARTY_NOTICES.md">THIRD_PARTY_NOTICES.md</a>.</sub>

---

## Why RQEM

- **100% Pure-Rust, 8-Crate Workspace** — Builds with a stock Windows Rust toolchain (`cargo build`). No C compiler, Meson, MSYS2, GLib, or Pixman.
- **Native Windows Acceleration** — Windows Hypervisor Platform (`WHPX`) for near-native guest execution, direct GPA mapping for the 16 MiB Bochs VGA framebuffer, and a portable TCG-style IR interpreter fallback (`--accel tcg`).
- **eframe/egui VM Launcher** — Double-click `rqem.exe` (release builds are GUI-subsystem: *no console window*). Starts with a clean `Default VM`, supports `+ New VM` / `Remove Selected VM`, disk/ISO file pickers & drag-and-drop, centered **Settings** & **About** modals, and a non-blocking **GitHub Releases** update checker.
- **SeaBIOS + EDK II UEFI & Standard VGA** — Legacy SeaBIOS boot plus EDK II UEFI (`--uefi`, `--uefi-code`, optional writable `--uefi-vars` NVRAM), Bochs/QEMU standard VGA (80×25 text mode and VBE linear framebuffer), and PS/2 keyboard/mouse input.
- **ACPI 2.0+ & Functional 82093AA IOAPIC** — Pure-Rust `RSDP`, `RSDT`, `XSDT`, `FADT`, `FACS`, `DSDT`, `MADT`, and `SPCR` tables exposed via `FwCfg` and reserved RAM, plus functional IOAPIC redirection/masking/EOI and a bounded MSI vector queue.
- **Direct Linux Boot** — `--kernel bzImage` (`--initrd`, `--append`) using the Linux x86 boot protocol (zero page, E820 map, protected-mode entry), verified with Alpine Linux 6.12 reaching a serial shell and discovering ACPI + IOAPIC under WHPX.
- **Modern VirtIO 1.0 & Hardened `.qcow2`** — VirtIO-Blk and VirtIO-Net over PCI with scatter-gather DMA and bounds checking, plus `.qcow2` copy-on-write with refcount table growth, cluster reuse, read-only backing-file chains (`MAX_BACKING_DEPTH = 16`), raw images, and read-only `--cdrom` media.
- **Pure-Rust SLIRP NAT & Intel AC97 Audio** — Guest gets DHCP `10.0.2.15`, gateway/DNS at `10.0.2.2`/`10.0.2.3`, ARP/ICMP, and TCP/UDP NAT proxying over `smoltcp` (no TAP driver), plus AC97 PCM DMA playback via `cpal`/WASAPI with null-sink fallback.

---

## Quick Start

### GUI (Recommended)

1. Download **`RQEM-Setup.exe`** (installer — includes Start Menu/Desktop shortcuts & optional `PATH` setup) or **`rqem-<version>-windows-x86_64.zip`** (portable) from **[GitHub Releases](https://github.com/jojin1709/rqem/releases/latest)** (or build with `cargo build --release -p rqem-cli`).
2. Launch **`RQEM`** (or double-click `rqem.exe`) — the dark-mode VM Launcher opens with a clean `Default VM` (use **`+ New VM`** or **`Settings`** to configure additional VMs, firmware, memory, networking, audio, or check for updates).
3. Pick or drag-and-drop a `.qcow2`/`.raw` disk and/or `.iso`, choose RAM, leave Networking/Audio on, and click **Power On VM**.
4. Close the window to shut down cleanly.

### CLI

```powershell
# SeaBIOS boot with a virtual disk (GUI window)
rqem run --disk vm.qcow2

# With a CD-ROM ISO attached (read-only)
rqem run --disk vm.qcow2 --cdrom install.iso

# UEFI boot with EDK II (optional writable NVRAM vars)
rqem run --uefi --disk vm.qcow2
rqem run --uefi --uefi-code firmware/edk2-x86_64-code.fd --uefi-vars vm-vars.fd --disk vm.qcow2

# Direct Linux kernel boot (serial console, 1 vCPU)
rqem run --cpus 1 --kernel bzImage --initrd initramfs.cpio.gz `
         --append "console=ttyS0 earlyprintk=serial,ttyS0,115200"

# Headless serial-only session (attaches to your terminal)
rqem run --nographic --kernel bzImage --disk vm.qcow2

# Disable network and audio devices
rqem run --net none --audio none --disk vm.qcow2
```

> Release builds attach to the parent console automatically for `--nographic`, `--help`, and `--version`, so PowerShell output works while double-click launches remain console-free.

### Build from Source

Requires **Rust 1.85+** on Windows (`x86_64-pc-windows-gnu` or `msvc`). WHPX requires the *Hypervisor Platform* Windows feature (RQEM probes it and falls back to `--accel tcg` when unavailable).

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # 74 unit tests
cargo test --release -p rqem-cli --test linux_boot_whpx -- --ignored --test-threads=1 # 5 WHPX integration tests
cargo build --release -p rqem-cli # -> target\release\rqem.exe
```

---

## Architecture

No Big-QEMU-Lock: the `Machine` is owned by the vCPU thread, while host producers (stdin, SLIRP, audio, UI) communicate through shared queues and channels.

```mermaid
flowchart LR
    CLI["rqem-cli"] --> UI["rqem-ui (eframe / egui)"]
    CLI --> ACC["rqem-accel (WHPX / TCG)"]
    ACC --> CORE["rqem-core (RAM + ACPI + Bus + IRQ)"]
    ACC --> TCG["rqem-tcg (IR + Interpreter)"]
    CORE --> DEV["rqem-devices (PCI + VGA + VirtIO + IOAPIC + AC97)"]
    DEV --> BLK["rqem-block (raw + qcow2)"]
    DEV --> NET["rqem-net (smoltcp SLIRP)"]
```

| Crate | Responsibility |
| --- | --- |
| [`rqem-core`](rqem-core) | Page-aligned guest RAM (WHPX-mappable), MMIO/PIO bus routing, `IrqRouter` + `IoApicState` + bounded MSI vector queue, ACPI 2.0+ tables (`RSDP`/`RSDT`/`XSDT`/`FADT`/`FACS`/`DSDT`/`MADT`/`SPCR`), `FwCfg`, Linux `bzImage` loader. Zero external dependencies. |
| [`rqem-accel`](rqem-accel) | `HypervisorBackend` trait, Windows Hypervisor Platform (`WHPX`) driver with direct `VgaFbBar` GPA mapping, and TCG IR interpreter fallback. |
| [`rqem-devices`](rqem-devices) | PCI bus (CF8/ECAM/MMIO aperture), standard VGA + Bochs VBE, 16550 UART, PIT, dual 8259 PIC, functional 82093AA IOAPIC, CMOS RTC, 8042 PS/2, VirtIO 1.0 Blk/Net, AC97 audio, and deterministic VirtIO fuzz tests. |
| [`rqem-block`](rqem-block) | Raw and hardened `.qcow2` disk images (v2/v3 validation, L1/L2 lookup, COW allocation, refcount table growth, cluster reuse, read-only backing-file chains, `OFLAG_ZERO`, `FLUSH`, and deterministic header fuzz tests). |
| [`rqem-net`](rqem-net) | Pure-Rust SLIRP NAT on `smoltcp`: gateway `10.0.2.2`, DHCP (`10.0.2.15`), DNS proxy `10.0.2.3`, TCP/UDP NAT over `std::net`. |
| [`rqem-tcg`](rqem-tcg) | Target-independent IR, x86-64 translator subset, and IR interpreter behind `JitBackend`. |
| [`rqem-ui`](rqem-ui) | Native `eframe`/`egui` desktop UI: clean `Default VM` launcher, `+ New VM` / remove, drag-and-drop & file pickers, centered **Settings** & **About** modals, GitHub Releases update checker, and live framebuffer display with PS/2 input. |
| [`rqem-cli`](rqem-cli) | `rqem` binary: CLI parsing (`--uefi`, `--uefi-code`, `--uefi-vars`, `--cpus`), machine assembly, backend selection, GUI/headless loop, clean shutdown, and 5 WHPX integration tests. |

---

## Firmware & Status

`firmware/` ships pre-built binaries (see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for upstream licenses):

- `bios-256k.bin` — SeaBIOS (default boot firmware)
- `vgabios-stdvga.bin` — Standard VGA BIOS
- `edk2-x86_64-code.fd` — TianoCore EDK II UEFI firmware (`--uefi`, supports GOP + VirtIO-Blk `BOOTX64.EFI` execution and optional writable `--uefi-vars`)

**v0.12.0 scope (verified):**
- **74 unit tests** pass (`cargo test --workspace`) plus **5 ignored WHPX integration tests** (`cargo test --release -p rqem-cli --test linux_boot_whpx -- --ignored --test-threads=1`):
  - `alpine_linux_boots_to_serial_shell_whpx` — Alpine Linux 6.12 reaches serial shell under WHPX
  - `repeated_whpx_vm_boot_shutdown_cycles` — repeated boot/shutdown lifecycle stability
  - `edk2_uefi_boots_to_dxe_bds_whpx` — EDK II reaches DXE/BDS with direct GPA framebuffer mapping
  - `edk2_uefi_executes_bootx64_from_virtio_blk_whpx` — EDK II binds `00:05.0` VirtIO-Blk and executes `\EFI\BOOT\BOOTX64.EFI`
  - `alpine_linux_discovers_acpi_and_uses_ioapic_whpx` — guest discovers ACPI tables and routes interrupts through IOAPIC
- **Deferred / known limitations:** SMP `>1` vCPU (`--cpus` accepts `1`), full AML `_PRT` PCI routing, PCI MSI-X capability wiring on VirtIO devices (uses legacy INTx; bounded MSI queue exists in `rqem-core`), compressed/encrypted QCOW2 clusters, nightly `cargo-fuzz` harness (deterministic unit fuzz tests exist today), and full Debian/Ubuntu ISO boot testing.
- `rqem-tcg` currently executes via the IR interpreter behind `JitBackend` (`dynasm`/`cranelift` native emitter is future work).

---

## Credits & Acknowledgments

RQEM stands on the shoulders of open source — see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for full attributions.

- **QEMU** (Fabrice Bellard & contributors) — architectural blueprint for WHPX, TCG, boot protocol, VGA/VirtIO/qcow2 formats, and SLIRP addressing. *No QEMU source code is included.*
- **SeaBIOS** & **TianoCore EDK II** — firmware images.
- **Rust ecosystem** — `eframe`, `egui`, `smoltcp`, `cpal`, `rfd`, `windows-rs`, and `tokio`.

---

## Sponsors

<p align="center">
  <strong>RQEM</strong> is free and open-source software. If it helped you or saved you time, please consider sponsoring development.
</p>

<p align="center">
  <a href="https://github.com/sponsors/jojin1709"><img src="https://img.shields.io/badge/Sponsor_on_GitHub-%E2%9D%A4-db61a2?style=for-the-badge&logo=githubsponsors&logoColor=white" alt="Sponsor on GitHub"></a>
  <a href="https://buymeacoffee.com/jojin1709"><img src="https://img.shields.io/badge/Buy_me_a_coffee-%E2%98%95-FFDD00?style=for-the-badge&logo=buymeacoffee&logoColor=black" alt="Buy me a coffee"></a>
</p>

---

## License & Copyright

RQEM is free software licensed under the **GNU General Public License v2.0 or later** ([`LICENSE`](LICENSE)).  
Anyone who redistributes, modifies, or builds upon RQEM must keep it open source under the same license and **preserve the author's copyright notices**.

- [`LICENSE`](LICENSE) · [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) · [`PRIVACY.md`](PRIVACY.md) · [`TERMS.md`](TERMS.md) · [`SECURITY.md`](SECURITY.md) · [`CONTRIBUTING.md`](CONTRIBUTING.md) · [`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) · [`CHANGELOG.md`](CHANGELOG.md)

<p align="center">
  <sub>Developed by <strong>JOJIN JOHN</strong> · © 2026 Jojin John · GPL-2.0-or-later</sub>
</p>
