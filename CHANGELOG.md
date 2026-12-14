# Changelog

All notable changes to **RQEM** will be documented in this file.

## [0.1.0] - 2026-12-14

### Added
- 8-crate pure-Rust x86_64 VMM workspace (`rqem-core`, `rqem-accel`, `rqem-tcg`, `rqem-devices`, `rqem-block`, `rqem-net`, `rqem-ui`, `rqem-cli`).
- Windows Hypervisor Platform (`WHPX`) backend with paging GVA translation (`WHvTranslateGva`), watchdog thread join, and `rqem-tcg` IR interpreter fallback.
- Dark-mode native GUI VM Launcher (`winit` + `softbuffer`) with `rfd` file pickers, drag-and-drop, RAM/net/audio controls, and clean shutdown.
- VirtIO 1.0 Blk & Net PCI devices, standard VGA + Bochs VBE, 16550 UART, PIT, shared 8259 PIC, IOAPIC, CMOS RTC, 8042 PS/2, and Intel AC97 audio (`cpal`/WASAPI).
- `.qcow2` copy-on-write cluster/L2 allocation with refcounts and raw disk support.
- Pure-Rust SLIRP user-mode NAT stack on `smoltcp` with DHCP, DNS proxy, and TCP/UDP session reaping.
- Inno Setup installer (`RQEM-Setup.exe`) with `PATH` integration, `PRIVACY.md`, `TERMS.md`, and custom `rqem.ico` icon.
