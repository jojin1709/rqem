<p align="center">
  <img src="docs/assets/logo.png" width="120" height="120" alt="RQEM Logo" />
</p>

<h1 align="center">RQEM</h1>

<p align="center"><em>Rust Quick Emulator — pure-Rust x86_64 virtual machine monitor.</em></p>

<p align="center"><em>Native Windows WHPX acceleration, dark-mode GUI VM Launcher, VirtIO devices, pure-Rust SLIRP NAT, and Intel AC97 audio — zero C, zero MSYS2, zero GLib.</em></p>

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
  <a href="https://github.com/jojin1709/rqem/releases/latest">Download</a> ·
  <a href="CHANGELOG.md">Changelog</a> ·
  <a href="https://github.com/jojin1709/rqem/issues">Issues</a> ·
  <a href="THIRD_PARTY_NOTICES.md">Third-Party Notices</a> ·
  <a href="LICENSE">License</a>
</p>

<p align="center">Made in India 🇮🇳 by <a href="https://github.com/jojin1709">JOJIN JOHN</a> · <a href="https://github.com/sponsors/jojin1709">❤️ Sponsor me</a> · <a href="https://www.linkedin.com/in/jojin-john/">LinkedIn</a></p>

<sub>RQEM ships SeaBIOS and VGABIOS firmware binaries under their respective open-source licenses — see <a href="THIRD_PARTY_NOTICES.md">THIRD_PARTY_NOTICES.md</a>.</sub>

---

## Why RQEM

- **100% Pure-Rust, 8-Crate Workspace** — Builds with a stock Windows Rust toolchain (`cargo build`). No C compiler, Meson, MSYS2, GLib, or Pixman.
- **Native Windows Acceleration** — Windows Hypervisor Platform (`WHPX`) for near-native guest execution, with a portable TCG-style IR interpreter fallback (`--accel tcg`).
- **Standalone GUI VM Launcher** — Double-click `rqem.exe` (release builds are GUI-subsystem: *no console window*). Pick a disk image / CD-ROM ISO via file dialog or drag-and-drop, choose RAM (`512 MB`–`4 GB`), toggle networking/audio, and click **Start**.
- **SeaBIOS + Standard VGA Display** — Bochs/QEMU standard VGA with 80×25 text mode (embedded CP437 font) and VBE linear-framebuffer modes, rendered at ~60 FPS with PS/2 keyboard and mouse input.
- **Direct Linux Boot** — `--kernel bzImage` (`--initrd`, `--append`) using the Linux x86 boot protocol (zero page, E820 map, protected-mode entry), bypassing BIOS entirely.
- **Modern VirtIO 1.0 & `.qcow2` Copy-on-Write** — VirtIO-Blk and VirtIO-Net over PCI with scatter-gather DMA, plus `.qcow2` allocation-on-write with refcount maintenance, raw images, and read-only `--cdrom` media.
- **Pure-Rust SLIRP NAT & Intel AC97 Audio** — Guest gets DHCP `10.0.2.15`, gateway/DNS at `10.0.2.2`/`10.0.2.3`, ARP/ICMP, and TCP/UDP NAT proxying over `smoltcp` (no TAP driver), plus AC97 PCM DMA playback via `cpal`/WASAPI with null-sink fallback.

---

## Quick Start

### GUI (Recommended)

1. Download **`RQEM-Setup.exe`** (installer — includes Start Menu/Desktop shortcuts & optional `PATH` setup) or **`rqem-<version>-windows-x86_64.zip`** (portable) from **[GitHub Releases](https://github.com/jojin1709/rqem/releases/latest)** (or build with `cargo build --release -p rqem-cli`).
2. Launch **`RQEM`** (or double-click `rqem.exe`) — the dark-mode VM Launcher opens.
3. Pick or drag-and-drop a `.qcow2`/`.raw` disk and/or `.iso`, choose RAM, leave Networking/Audio on, and click **START VIRTUAL MACHINE**.
4. Close the window to shut down cleanly.

### CLI

```powershell
# SeaBIOS boot with a virtual disk (GUI window)
rqem run --disk vm.qcow2

# With a CD-ROM ISO attached (read-only)
rqem run --disk vm.qcow2 --cdrom install.iso

# Direct Linux kernel boot (serial console)
rqem run --kernel bzImage --initrd initramfs.cpio.gz `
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
cargo test --workspace            # 50 unit tests
cargo build --release -p rqem-cli # -> target\release\rqem.exe
```

---

## Architecture

No Big-QEMU-Lock: the `Machine` is owned by the vCPU thread, while host producers (stdin, SLIRP, audio, UI) communicate through shared queues and channels.

```mermaid
flowchart LR
    CLI["rqem-cli"] --> UI["rqem-ui (winit + softbuffer)"]
    CLI --> ACC["rqem-accel (WHPX / TCG)"]
    ACC --> CORE["rqem-core (RAM + Bus + IRQ)"]
    ACC --> TCG["rqem-tcg (IR + Interpreter)"]
    CORE --> DEV["rqem-devices (PCI + VGA + VirtIO + AC97)"]
    DEV --> BLK["rqem-block (raw + qcow2)"]
    DEV --> NET["rqem-net (smoltcp SLIRP)"]
```

| Crate | Responsibility |
| --- | --- |
| [`rqem-core`](rqem-core) | Page-aligned guest RAM (WHPX-mappable), MMIO/PIO bus routing, IRQ router, vCPU state, Linux `bzImage` loader. Zero dependencies. |
| [`rqem-accel`](rqem-accel) | `HypervisorBackend` trait, Windows Hypervisor Platform (`WHPX`) driver, and TCG IR interpreter fallback. |
| [`rqem-devices`](rqem-devices) | PCI bus (CF8/ECAM/MMIO aperture), standard VGA + Bochs VBE, 16550 UART, PIT, dual 8259 PIC, IOAPIC, CMOS RTC, 8042 PS/2, VirtIO 1.0 Blk/Net, AC97 audio. |
| [`rqem-block`](rqem-block) | Raw and `.qcow2` disk images (L1/L2 lookup, copy-on-write cluster allocation with refcounts, read-only mode, `FLUSH`). |
| [`rqem-net`](rqem-net) | Pure-Rust SLIRP NAT on `smoltcp`: gateway `10.0.2.2`, DHCP (`10.0.2.15`), DNS proxy `10.0.2.3`, TCP/UDP NAT over `std::net`. |
| [`rqem-tcg`](rqem-tcg) | Target-independent IR, x86-64 translator subset, and IR interpreter behind `JitBackend`. |
| [`rqem-ui`](rqem-ui) | Native window (`winit` + `softbuffer`): dark-mode VM Launcher (file dialogs + drag-and-drop) and live framebuffer presentation with PS/2 input. |
| [`rqem-cli`](rqem-cli) | `rqem` binary: CLI parsing, machine assembly, backend selection, GUI/headless loop, and clean shutdown coordination. |

---

## Firmware & Status

`firmware/` ships pre-built binaries (see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for upstream licenses):

- `bios-256k.bin` — SeaBIOS (default boot firmware)
- `vgabios-stdvga.bin` — Standard VGA BIOS
- `edk2-x86_64-code.fd` — TianoCore EDK II UEFI firmware (UEFI boot support in progress; excluded from release zips until wired)

**v0.1.0 scope:**
- SeaBIOS boots to its boot menu under WHPX and in the GUI; direct Linux `bzImage` entry is verified with a stub kernel (`boot_params`/E820/cmdline/initrd).
- VirtIO devices use legacy INTx interrupts (no MSI-X yet); `qcow2` refcount *table* growth and backing files are rejected; SLIRP secondary IPs are capped at 64.
- `rqem-tcg` currently executes via the IR interpreter behind `JitBackend` (`dynasm`/`cranelift` native emitter is future work).

---

## Credits & Acknowledgments

RQEM stands on the shoulders of open source — see [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for full attributions.

- **QEMU** (Fabrice Bellard & contributors) — architectural blueprint for WHPX, TCG, boot protocol, VGA/VirtIO/qcow2 formats, and SLIRP addressing. *No QEMU source code is included.*
- **SeaBIOS** & **TianoCore EDK II** — firmware images.
- **Rust ecosystem** — `smoltcp`, `winit`, `softbuffer`, `cpal`, `rfd`, `windows-rs`, and `tokio`.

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
