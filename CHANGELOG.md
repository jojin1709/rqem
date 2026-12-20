# Changelog

All notable changes to **RQEM** will be documented in this file.

## [0.14.0] - 2026-12-20

### Added
- **Compressed QCOW2 & Split VMDK (`rqem-block`):** Added pure-Rust `flate2` (`miniz_oxide`) DEFLATE decompression for compressed QCOW2 clusters (`OFLAG_COMPRESSED`) and `VmdkDescriptorImage` for multi-extent text-descriptor VMware VMDKs (`SPARSE` / `FLAT`).
- **Disk Management CLI (`rqem img`):** `info`, `create`, `resize`, `convert` (any supported format → raw), and `check`.
- **Guided `Create New Virtual Machine` Wizard (`rqem-ui`):** Auto-detects Kali, Ubuntu, Debian, Arch, Alpine, Fedora, Windows 11, and Windows from `.iso`/disk filenames and pre-fills RAM, badge, and SeaBIOS/UEFI firmware.
- **Running VM Toolbar Controls (`rqem-ui`):** `Ctrl+Alt+Del` (PS/2 Set-2 injection) and `Fullscreen` toggle.
- **Live SLIRP Networking (`rqem-net` & `rqem-ui`):** TCP & UDP port forwarding (`2222:22`, `tcp:2222:22`, `udp:5353:53`), lock-free live `Net TX / RX` status bar stats, and automatic reaping of unused secondary IPs (removes the 64-IP cap leak).
- **CPU Execution Cap & Port Forwarding CLI:** `--cpu-cap <1..100>` and `--hostfwd <host:guest>`.
- **Byte-MMIO TCG Opcodes (`rqem-tcg`):** Added `0x88`, `0x8A`, and `0xC6 /0` for 8-bit MMIO interpreter fallback.
- **Clean `0xCF9` PCI Reset Handling & Crash Log Hook:** Guest resets stop cleanly instead of hitting `int3` at `rip=0xf05fb`; panics log to `%APPDATA%\RQEM\crash.log` and vCPU panics are isolated with `catch_unwind`.

### Fixed
- **SeaBIOS PCI MMIO window (`0xF000_0000..0xFEC0_0000`):** SeaBIOS now detects and boots VirtIO-Blk `00:05.0` in modern VirtIO 1.0 mode.
- **SeaBIOS APM/SMI handshake (`0xB2`/`0xB3`):** Unblocked `smm_setup()` so SeaBIOS reaches the VGA text-mode console cleanly.
- **ACPI DSDT `_S5_` AML package:** Fixed SeaBIOS `parse_termlist: overrun: 37/36`.
- **VGA MMIO slice-copy bounds hardening** (`VgaFbBar`, `VgaLegacyWindow`) and **removed Tokio `block_on`** from the GUI launcher thread.

## [0.13.0] - 2026-12-20

### Added
- **Multi-format disk image support (`rqem-block`):**
  - VirtualBox `.vdi` (v1.1 fixed and dynamic images, read/write with on-write block allocation).
  - VMware `.vmdk` (`monolithicSparse` `KDMV` images, read/write with two-level GD/GT lookup and on-write grain allocation; split text-descriptor VMDKs return a clear error).
  - Microsoft `.vhd` (fixed and dynamic images, read/write with on-write block allocation, sector bitmap updates, and trailing footer preservation).
  - Microsoft `.vhdx` (region/metadata/BAT parser for reading fixed & dynamic images and writing to already-allocated payload blocks).
- **Categorized Settings modal (`rqem-ui`):** VirtualBox-style left sidebar (General, System, Storage, Display, Audio, Network, Serial & Logs, Updates) with a **Search settings...** filter and draft **OK / Cancel / Help** controls.
- **VM sidebar right-click context menu & shortcuts (`rqem-ui`):** Settings (`Ctrl+S`), Clone (`Ctrl+O`), Remove (`Del`), Start, Stop, Show Disk/ISO in Explorer, Sort VMs (A–Z), plus a VM filter box when multiple VMs exist.

### Fixed
- Hidden flashing console windows on Windows (`CREATE_NO_WINDOW`) when running `curl.exe` update checks, opening links, or revealing files in Explorer.
- Triggered periodic repaint while checking for updates so results appear immediately without moving the mouse.

## [0.12.0] - 2026-12-20

### Changed
- Removed the 3 hardcoded placeholder VM presets (`Linux Workstation`, `Custom ISO Boot`, `Quick BIOS Session`); the launcher now starts with 1 clean `Default VM` plus `+ New VM` and `Remove Selected VM`.
- Replaced the tiny static `Settings` popup with a centered workstation **Settings** modal wired to real VM launch options: VM Name, Acceleration (`auto`/`whpx`/`tcg`), Firmware (`SeaBIOS`/`UEFI`), writable UEFI NVRAM (`VARS`) picker, Memory (`512`/`1024`/`2048`/`4096` MB), Networking (`VirtIO-Net + SLIRP NAT`), Audio (`Intel AC97`), Verbose logging, and an **Updates** checker (GitHub Releases API + download link).
- Redesigned the centered **About RQEM** modal with the real workspace version (`env!("CARGO_PKG_VERSION")`), capability summary, and links to GitHub, Website, Releases, and Update Check.
- Fixed header and About dialogs showing stale hardcoded `v0.1.0` instead of the current version.

## [0.11.0] - 2026-12-20

### Added
- Deterministic adversarial/fuzz regression tests for QCOW2 header/table mutations (`qcow2_fuzz_random_header_mutations_never_panic`) and VirtIO Block descriptor chains (`virtio_blk_handles_adversarial_descriptor_chains_safely`).

## [0.10.0] - 2026-12-20

### Added
- Direct WHPX GPA mapping for the 16 MiB VGA linear framebuffer (`Machine::enable_vga_fb`) in headless mode, eliminating per-pixel MMIO VM exits during EDK II GOP rendering.

## [0.9.0] - 2026-12-20

### Added
- Bounded MSI/MSI-X vector injection queue (`IrqRouter::raise_msi`) delivered ahead of IOAPIC/PIC lines with exception-vector filtering (`>= 0x10`).
- Multi-CPU MADT builder (`acpi::build_madt_with_cpus`) and `--cpus` CLI flag validation (defaulting to `1`; rejecting unsupported `>1` honestly until multi-vCPU AP threads are implemented).

## [0.8.0] - 2026-12-20

### Added
- ACPI `SPCR` table (`rqem-core/src/acpi.rs`) describing COM1 (`0x3F8`, GSI `4`, 115200 8N1) for automatic serial console redirection in UEFI/ACPI guests.
- Optional writable UEFI NVRAM support (`--uefi-vars <path>`) mapped directly below UEFI `CODE` flash and persisted back to disk on VM exit.

## [0.7.0] - 2026-12-18

### Added
- Pure-Rust ACPI 2.0+ table generation (`rqem-core/src/acpi.rs`): **RSDP**, **RSDT**, **XSDT**, **FADT**, **FACS**, **DSDT**, and **MADT** (1 LAPIC ID 0, 1 IOAPIC at `0xFEC0_0000` GSI base 0, ISOs for `IRQ0->GSI2` and level-triggered `IRQ9/10/11`).
- ACPI discovery across all boot paths: `etc/acpi/rsdp`, `etc/acpi/tables`, and `etc/table-loader` in `FwCfg` (`0x510..0x51C`) plus `AcpiPmIo` (`0x600..0x640`) for SeaBIOS & EDK II, and direct BIOS-window placement (`0x000E_0000` / `0x000E_1000`) for `--kernel` boot.
- Functional Intel 82093AA IOAPIC (`IoApicState` in `rqem-core/src/irq.rs` + `IoApic` in `rqem-devices/src/ioapic.rs`) with 24 RTEs, edge/level trigger modes, polarity, destination APIC ID (`0` / `0xFF`), delivery mode, Remote IRR, and EOI re-delivery.
- WHPX integration test `alpine_linux_discovers_acpi_and_uses_ioapic_whpx` verifying Linux ACPI MADT/IOAPIC discovery and `IO-APIC` routed interrupts in `/proc/interrupts`.

### Fixed
- PIT `IRQ0` (`Pit8254::tick`) now pulses `lower(0); raise(0)` so edge-triggered IOAPIC (`GSI 2`) sees a rising edge on every timer tick.
- `Serial16550` (`IRQ4`) now syncs pin level (`raise(4)` / `lower(4)`) on `RBR`/`IIR`/`IER`/`FCR` and `tick()` so edge-triggered IOAPIC (`GSI 4`) delivers serial RX interrupts reliably.
- `VirtioBlkPci` and `VirtioNetPci` now deassert their `INTx` lines (`lower(irq_line)`) on `ISR` reads for level-triggered IOAPIC compatibility.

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
