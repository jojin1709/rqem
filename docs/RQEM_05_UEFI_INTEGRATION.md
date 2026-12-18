# RQEM 0.5.0 — Phase 4: UEFI Firmware Integration

This document records the UEFI firmware (`firmware/edk2-x86_64-code.fd`) integration implemented for **RQEM 0.5.0 (Phase 4)**, preserving the existing SeaBIOS (`--bios`) and direct Linux (`--kernel`) boot paths.

---

## 1. Memory Map & Firmware Loading

- **`Machine::load_uefi_code` (`rqem-core/src/machine.rs`):**
  - Validates that the image is non-empty, 4 KiB-aligned, and `<= 16 MiB`.
  - Places the read-only flash image in a dedicated `FlashRegion` (`GuestMemory`-backed, 4 KiB-aligned) at `base_gpa = 0x1_0000_0000 - image.len()` (`0xFFC8_4000..0x1_0000_0000` for the 3,653,632-byte `edk2-x86_64-code.fd`).
  - `Machine::mmio_read` serves flash reads; `Machine::mmio_write` ignores writes cleanly so EDK II CFI flash probes fall back to `EmuVariableFvbRuntimeDxe` without faulting.
- **WHPX Mapping (`rqem-accel/src/whpx.rs`):**
  - `map_guest_memory` maps `uefi_flash` (`Read | Execute`) at `base_gpa`, and `GpaMapGuard` unmaps it on exit.
  - `seed_reset_registers` sets `CS.Base = 0xFFFF_0000`, `RIP = 0xFFF0` (`0xFFFF_FFF0` reset vector) when `uefi_flash` is loaded, while keeping `RESET_CS_BASE = 0xF_0000` for SeaBIOS.
  - Fixed `WHV_EMULATOR_STATUS` checks (`(AsUINT32 & 1) != 0` = `EmulationSuccessful`) so string I/O (`rep outsb` to `0x402` and `fw_cfg` PIO) works under WHPX.

---

## 2. Platform Devices Added / Fixed for EDK II

1. **QEMU `fw_cfg` (`rqem-devices/src/fw_cfg.rs`):**
   - PIO selector (`0x510`), data (`0x511`), and 64-bit big-endian DMA (`0x514..0x51B`).
   - Exposes `FW_CFG_SIGNATURE` (`"QEMU"`), `FW_CFG_ID` (`3`), `FW_CFG_RAM_SIZE`, `FW_CFG_NB_CPUS` (`1`), `FW_CFG_IRQ0_OVERRIDE`, and `etc/e820` (`[0, ram_bytes)` below 4 GiB).
2. **PIIX3/PIIX4 PM + ACPI PM Timer (`rqem-devices/src/pci.rs`):**
   - `PciBus::add_piix4_pm()` adds `00:01.0` (`8086:7000`) and `00:01.3` (`8086:7113`, `PMBA = 0x601`, `PMREGMISC = 0x01`) in UEFI mode.
   - `AcpiPmIo` (`0x600..0x640`) exposes the 24-bit 3.579545 MHz PM timer at `0x608` (`PM1a_TMR`) required by EDK II `AcpiTimerLib`.
3. **Debug Console & CMOS (`rqem-devices/src/debugcon.rs`, `cmos.rs`):**
   - `DebugCon::pio_read(0x402)` returns `0xE9` so EDK II `PlatformDebugLibIoPort` enables debug output.
   - `CmosRtc` populates `0x34/0x35` (>16 MiB RAM in 64 KiB blocks) and enforces read-only `0x0D` (`VRT = 1`) and `0x0A` bit 7 (`UIP = 0`) so `PcRtc.efi` initializes without `EFI_DEVICE_ERROR`.
4. **PCI BARs, Capabilities & VGA MMIO (`rqem-devices/src/pci.rs`, `vga.rs`, `rqem-cli/src/main.rs`):**
   - Unimplemented PCI BARs read `0x0000_0000` (per PCI spec) instead of `0xFFFF_FFFF`.
   - Fixed `VgaDevice` `add_vga` (`mem32` `BAR0` so it does not overlap `BAR1`), `VgaRegBar` `0x500` 2-byte stride, and `DISPI_VIDEO_MEMORY_64K` (`256` = 16 MiB) so `QemuVideoDxe` initializes GOP (`AvailableFbSize=0x1000000`).
   - Fixed `write_virtio_caps_at` to match VirtIO 1.0 PCI spec §4.1.4 (`cap_len` at `+2`, `cfg_type` at `+3`, `bar` at `+4`, `offset` at `+8`, `length` at `+12`, non-overlapping `0x40->0x50->0x64->0x74`).
   - Registered the 64-bit PCI MMIO window (`0x8_0000_0000..0x10_0000_0000`) in `build_machine()` for `mem64` BAR assignments.
  - Fixed VirtIO 1.0 PCI Subsystem Device ID (`0x2E`) in `add_virtio_blk` and `add_virtio_net` to `0x1100` (`>= 0x40` per VirtIO 1.0 §4.1.2.1; previously `0x0002` / `0x0001`, which OVMF `Virtio10.efi` rejected with `EFI_UNSUPPORTED`).

---

## 3. CLI Usage (SeaBIOS Preserved)

- **Legacy SeaBIOS (default, unchanged):** `rqem run --disk <img|iso>` or `--bios <path>`
- **UEFI (EDK II):** `rqem run --uefi` (uses `firmware/edk2-x86_64-code.fd`) or `--uefi-code <path>`
- Conflicting combinations (`--uefi` with `--kernel` or `--bios`) are rejected cleanly by `build_machine()`.

---

## 4. Verification Results

- `cargo fmt --check`: **passed**
- `cargo clippy --workspace --all-targets -- -D warnings`: **passed** (0 warnings)
- `cargo test --workspace`: **passed** (`58 passed; 0 failed; 4 ignored`), including:
  - `rqem_core::machine::tests::load_uefi_code_places_at_top_of_4gib_and_maps_mmio`
  - `rqem_devices::fw_cfg::tests::fw_cfg_signature_and_dma_e820`
  - `rqem_devices::pci::tests::virtio_blk_pci_end_to_end` (verified VirtIO 1.0 `Subsystem Device ID >= 0x40` at `0x2E`)
  - `rqem_cli::tests::parse_uefi_flags_and_reject_conflicts`
- `cargo test --release -p rqem-cli --test linux_boot_whpx -- --ignored --nocapture`: **passed** (`4 passed; 0 failed`):
  - `alpine_linux_boots_to_serial_shell_whpx`: **passed**
  - `repeated_whpx_vm_boot_shutdown_cycles`: **passed**
  - `edk2_uefi_boots_to_dxe_bds_whpx`: **passed** (`SecCoreStartupWithStack`, `QemuFwCfgProbe: Supported 1, DMA 1`, `[Bds] Entry...`)
  - `edk2_uefi_executes_bootx64_from_virtio_blk_whpx`: **passed** (`Virtio10.efi` + `VirtioBlkDxe.efi` bound `00:05.0`, mounted the MBR FAT16 ESP, loaded `\EFI\BOOT\BOOTX64.EFI`, and executed it to print `RQEM_UEFI_DISK_OK` on COM1)

---

## 5. Remaining Limitations

1. **Linux EFI-stub serial output without bootloader cmdline:** EDK II loads and starts Alpine's `vmlinuz-virt` as `\EFI\BOOT\BOOTX64.EFI` (`Loading driver at 0x0001C74D000 EntryPoint=0x0001D27A23D` / `BdsDxe: starting Boot0002`), but without a bootloader (e.g., GRUB/systemd-boot) passing `console=ttyS0` or an ACPI SPCR table, Linux does not emit serial output to COM1 by default.
2. **Non-volatile UEFI variables (`OVMF_VARS`):** Writable `pflash` NVRAM storage is not yet implemented; EDK II falls back to volatile RAM-backed variables.
3. **GOP framebuffer exit rate:** `VgaFbBar` is handled via MMIO exits rather than direct WHPX GPA mapping, making full-screen GOP logo rendering slow (~2M MMIO exits).
