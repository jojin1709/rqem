# RQEM — Rust Quick Emulator

**Developed by [Jojin John](https://github.com)** · © 2026 Jojin John · GPL-2.0-or-later

<p align="center">
  <b>A full x86_64 virtual machine monitor written in pure Rust.</b><br/>
  Native Windows WHPX acceleration, dark-mode GUI VM Launcher, VirtIO devices,
  a pure-Rust SLIRP network stack, and Intel AC97 audio — zero C, zero MSYS2,
  zero GLib. No installer, no TAP driver, no toolchain archaeology.
</p>

---

## Highlights

- **100% pure-Rust, 8-crate workspace** — builds with a stock Windows Rust
  toolchain (`cargo build`). No C compiler, Meson, MSYS2, GLib, or Pixman.
- **Native Windows acceleration** — Windows Hypervisor Platform (WHPX) for
  near-native guest execution, with a portable TCG-style IR interpreter
  fallback (`--accel tcg`).
- **Standalone GUI app** — double-click `rqem.exe` (release builds are
  GUI-subsystem: *no console window*). A dark-mode **VM Launcher** lets you
  pick a disk image / CD-ROM ISO (file dialog **or drag-and-drop**), choose
  RAM (512 MB–4 GB), toggle networking/audio, and click **Start**.
- **SeaBIOS + VGA display** — Bochs/QEMU standard VGA with 80×25 text mode
  (embedded CP437 font) and VBE linear-framebuffer modes, rendered into a
  native window at ~60 FPS with full PS/2 keyboard + mouse input.
- **Direct Linux boot** — `--kernel bzImage` (+ `--initrd`, `--append`)
  using the Linux x86 boot protocol (zero page, E820 map, protected-mode
  entry), bypassing BIOS entirely.
- **Modern VirtIO-Blk over PCI** — VirtIO 1.0 capabilities
  (COMMON/NOTIFY/ISR/DEVICE_CFG), scatter-gather DMA, FLUSH/GET_ID.
- **`.qcow2` copy-on-write** — allocation-on-write for data clusters and
  L2 tables with refcount maintenance, plus raw images. `--cdrom` attaches
  read-only media.
- **VirtIO-Net + pure-Rust SLIRP NAT** — guest gets DHCP `10.0.2.15`,
  gateway/DNS at `10.0.2.2`/`10.0.2.3`, ARP/ICMP, and TCP/UDP NAT proxying
  over host sockets via `smoltcp`. No TAP driver needed.
- **Intel AC97 audio** — guest PCM DMA ring played through `cpal`/WASAPI,
  with a null-sink fallback when no device is present.

## Quick Start

### GUI (recommended)

1. Download/extract the release zip (or build: `cargo build --release`).
2. Double-click **`rqem.exe`** — the VM Launcher opens.
3. Pick a `.qcow2`/`.raw` disk and/or `.iso`, choose RAM, leave
   Networking/Audio on, and click **START VIRTUAL MACHINE**
   (or drag a disk/ISO file onto the window, then Start).
4. Close the window to quit.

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

# No network / no audio devices
rqem run --net none --audio none --disk vm.qcow2
```

Release builds attach to the parent console automatically for
`--nographic`, `--help`, and `--version`, so terminal output keeps working
from PowerShell while double-click launches stay console-free.

### Build from source

Requires only **Rust 1.85+** on Windows (developed on 1.100,
`x86_64-pc-windows-gnu`). WHPX needs the *Hypervisor Platform* Windows
feature (the app probes it and falls back to the TCG interpreter with a
warning when unavailable).

```powershell
cargo test --workspace            # 49 tests
cargo build --release -p rqem-cli # -> target\release\rqem.exe
```

## Architecture

An 8-crate Cargo workspace. No Big-QEMU-Lock: the machine is owned by the
vCPU thread; host producers (stdin, SLIRP, audio) communicate through
shared queues.

| Crate | Role |
|---|---|
| `rqem-core` | Guest RAM (page-aligned, WHPX-mappable), MMIO/PIO bus routing, IRQ router, vCPU state, Linux bzImage boot loader (zero-page/E820/GDT). Zero dependencies. |
| `rqem-accel` | Execution backends behind one trait: Windows Hypervisor Platform (WHPX) and the TCG IR interpreter fallback; watchdog-cancel + HLT handling and PendingInterruption IRQ injection. |
| `rqem-devices` | PCI bus (CF8/ECAM/MMIO aperture, dynamic BARs), standard VGA + Bochs VBE, 16550 UART, PIT + speaker gate, dual 8259 PIC, IOAPIC, CMOS RTC, full 8042 PS/2 keyboard/mouse, virtio-blk-pci, virtio-net-pci, AC97 audio (cpal sink + null sink). |
| `rqem-block` | Disk images: raw and qcow2 (header/L1/L2, allocation-on-write with refcounts, read-only mode, FLUSH). |
| `rqem-net` | Pure-Rust SLIRP NAT on `smoltcp`: gateway `10.0.2.2`, DHCP server (guest `10.0.2.15`), DNS proxy `10.0.2.3`, TCP/UDP NAT proxying over `std::net`. |
| `rqem-tcg` | Target-independent IR (modelled on QEMU TCG ops), x86-64 translator subset, IR interpreter behind a `JitBackend` trait. |
| `rqem-ui` | Native window (winit + softbuffer): VM Launcher (rfd pickers, drag-and-drop, RAM/net/audio controls) and live framebuffer presentation with PS/2 input forwarding. |
| `rqem-cli` | `rqem` binary: CLI parsing, machine assembly, backend selection, GUI/headless driving, WHPX watchdog, console attach for terminal use. |

## Firmware

`firmware/` ships pre-built binaries (from the QEMU reference tree,
under their own licenses — see `THIRD_PARTY_NOTICES.md`):

- `bios-256k.bin` — SeaBIOS (default boot firmware)
- `vgabios-stdvga.bin` — VGA BIOS
- `edk2-x86_64-code.fd` — TianoCore EDK II UEFI firmware (support in progress)

## Status & Limitations

v0.1.0 scope, honestly:

- SeaBIOS boots to its boot menu under WHPX and in the GUI; direct Linux
  `bzImage` entry is verified with a stub kernel (boot_params/E820/cmdline/
  initrd all guest-checked). A full real-Linux boot to shell is the next
  milestone — it will surface next-layer device expectations.
- VirtIO devices use legacy INTx interrupts (no MSI-X yet); qcow2 refcount
  *table* growth is rejected; SLIRP secondary IPs accumulate (≤64).
- The `rqem-tcg` JIT is currently an interpreter behind a trait
  (dynasm/cranelift emitter is future work).

## Credits & Acknowledgments

RQEM stands on the shoulders of open source. See
[`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) for full attributions.

- **QEMU** (Fabrice Bellard & contributors) — architectural blueprint:
  WHPX driver structure, TCG, boot protocol, VGA/virtio/qcow2 formats,
  and the SLIRP addressing model. *No QEMU source code is included.*
- **SeaBIOS** — the BIOS firmware this emulator boots.
- **TianoCore EDK II** — UEFI firmware.
- **Rust ecosystem** — `smoltcp` (TCP/IP stack), `winit` + `softbuffer`
  (windowing/presentation), `cpal` (audio), `rfd` (file dialogs),
  `windows-rs` (Win32/WHPX bindings), `tokio` (CLI async glue).

## License & Copyright

```
RQEM (Rust Quick Emulator)
Copyright (C) 2026 Jojin John
```

RQEM is free software: you can redistribute it and/or modify it under the
terms of the **GNU General Public License v2.0 or later**
(`GPL-2.0-or-later`), as published by the Free Software Foundation — see
the `LICENSE` file for the full text.

That means anyone who redistributes, modifies, or builds upon RQEM must
keep it open source under the same license and **preserve the author's
copyright notices**. The firmware binaries in `firmware/` remain under
their own licenses (SeaBIOS/VGABIOS, EDK II) — see
`THIRD_PARTY_NOTICES.md`.

---

*Developed by [Jojin John](https://github.com) — © 2026 Jojin John.*
