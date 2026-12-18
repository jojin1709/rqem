# Changelog

All notable changes to **RQEM** will be documented in this file.

## [0.6.0] - 2026-12-18

### Added
- QCOW2 refcount table growth (`grow_refcount_table`) with contiguous cluster allocation, metadata self-refcounting, and freeing of old table clusters.
- QCOW2 cluster reuse (`refcount == 0` scan), `increment_refcount` / `decrement_refcount`, and shared-cluster copy-on-write (`OFLAG_COPIED == 0` / `refcount > 1`).
- Read-only QCOW2 backing-file chains with relative path resolution, `MAX_BACKING_DEPTH = 16` cycle protection, `OFLAG_ZERO` precedence, and COW prefill on partial writes.
- `BlockError::InvalidMetadata` and strict header/table bounds and alignment validation for v2 and v3 QCOW2 images.

### Fixed
- Newly allocated QCOW2 refcount block clusters now receive self-refcount `1` on allocation.
- Minimal 72-byte QCOW2 v2 headers no longer fail the 128-byte header read.

## [0.5.1] - 2026-12-18

### Added
- UEFI firmware integration (`--uefi`, `--uefi-code`) booting `edk2-x86_64-code.fd` through SEC, PEI, DXE, GOP, and BDS while preserving SeaBIOS (`--bios`) and direct `--kernel` boot.
- QEMU `fw_cfg` PIO/DMA (`0x510..0x51B`), PIIX4 PM + 3.579545 MHz ACPI PM timer (`0x600..0x640`), debugcon `0x402`, and 64-bit PCI MMIO window (`0x8_0000_0000`).
- Automated WHPX integration tests `edk2_uefi_boots_to_dxe_bds_whpx` and `edk2_uefi_executes_bootx64_from_virtio_blk_whpx`.

### Fixed
- VirtIO 1.0 PCI capability offsets (`write_virtio_caps_at`) and non-transitional Subsystem Device ID (`0x1100 >= 0x40`) so EDK II `Virtio10.efi` + `VirtioBlkDxe.efi` bind `virtio-blk-pci` and execute `\EFI\BOOT\BOOTX64.EFI`.
- VGA `BAR0`/`BAR2` non-overlapping layout, `VgaRegBar` `0x500` stride, `CmosRtc` `0x34/0x35` RAM size + `0x0D`/`0x0A` read-only bits, and WHPX `WHV_EMULATOR_STATUS` string I/O check.

## [0.1.0] - 2026-12-14

### Added
- 8-crate pure-Rust x86_64 VMM workspace (`rqem-core`, `rqem-accel`, `rqem-tcg`, `rqem-devices`, `rqem-block`, `rqem-net`, `rqem-ui`, `rqem-cli`).
- Windows Hypervisor Platform (`WHPX`) backend with paging GVA translation (`WHvTranslateGva`), watchdog thread join, and `rqem-tcg` IR interpreter fallback.
- Dark-mode native GUI VM Launcher (`winit` + `softbuffer`) with `rfd` file pickers, drag-and-drop, RAM/net/audio controls, and clean shutdown.
- VirtIO 1.0 Blk & Net PCI devices, standard VGA + Bochs VBE, 16550 UART, PIT, shared 8259 PIC, IOAPIC, CMOS RTC, 8042 PS/2, and Intel AC97 audio (`cpal`/WASAPI).
- `.qcow2` copy-on-write cluster/L2 allocation with refcounts and raw disk support.
- Pure-Rust SLIRP user-mode NAT stack on `smoltcp` with DHCP, DNS proxy, and TCP/UDP session reaping.
- Inno Setup installer (`RQEM-Setup.exe`) with `PATH` integration, `PRIVACY.md`, `TERMS.md`, and custom `rqem.ico` icon.
