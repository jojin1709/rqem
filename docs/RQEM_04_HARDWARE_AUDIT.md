# RQEM 0.4.0 — Phase 3: Virtual Hardware & Interrupt Audit

This document records the hardware and interrupt audit conducted for **RQEM 0.4.0 (Phase 3)**, distinguishing implemented, partially implemented, simulated/stubbed, and missing functionality across the workspace.

---

## 1. Existing Hardware Architecture

RQEM emulates a single-vCPU x86_64 i440FX-style PC platform (`Machine` in `rqem-core`):

| Subsystem | Status | Implementation |
| --- | --- | --- |
| **Dual 8259A PIC** (`0x20/0x21`, `0xA0/0xA1`) | **Implemented** | `Pic8259Pair` + `SharedPic` (`rqem-devices/src/pic.rs`) backed by `IrqRouter` (`rqem-core/src/irq.rs`). Supports ICW1–ICW4, OCW1 IMR, OCW2 (Non-Specific, Specific, Rotate EOI), and OCW3 (IRR/ISR read). |
| **8254 PIT** (`0x40..0x43`, `0x61`) | **Implemented** | `Pit8253` + `SpeakerGate` (`rqem-devices/src/pit.rs`). Host-clock-backed Channel 0 (IRQ0) and Channel 2 calibration gate/OUT2. |
| **Local APIC** (`0xFEE0_0000`) | **Implemented (WHPX in-kernel)** | Enabled via `WHvX64LocalApicEmulationModeXApic` (`rqem-accel/src/whpx.rs`); `IA32_APIC_BASE` MSR returns `0xFEE0_0800`; `WHvRunVpExitReasonX64ApicEoi` forwards EOI to `IrqRouter::eoi_vector`. |
| **IOAPIC** (`0xFEC0_0000`) | **Simulated / Stubbed** | `IoApic` (`rqem-devices/src/ioapic.rs`) answers `IOAPICID` (`0`), `IOAPICVER` (`0x0017_0020`, 24 entries), `IOAPICARB`, and stores RTE writes, but does not route interrupts into WHPX LAPIC. |
| **ACPI Tables & PM** | **Missing** | No RSDP, RSDT/XSDT, FADT, MADT, or ACPI PM timer/power-button exists in guest RAM. Linux logs `A valid RSDP was not found` and `ACPI MADT or MP tables are not detected`, falling back to virtual-wire PIC mode. |
| **PCI Bus & ECAM** (`0xCF8/0xCFC`, `0xE000_0000`) | **Implemented (Type 0)** | `PciBus`, `PciHostBridge`, `PcieRootComplex`, `PciMmioRouter` (`rqem-devices/src/pci.rs`) with 32/64-bit BAR sizing and MMIO aperture (`0x8000_0000..0xE000_0000`). |
| **VirtIO 1.0 Block & Net** | **Implemented (Modern PCI, INTx)** | `VirtioBlkPci` (`1AF4:1042`) and `VirtioNetPci` (`1AF4:1041`) (`rqem-devices/src/virtio.rs`) with `COMMON_CFG`, `NOTIFY_CFG`, `ISR_CFG`, `DEVICE_CFG`, descriptor bounds checks, and INTx (`IRQ10` / `IRQ11`). |
| **MSI / MSI-X** | **Stubbed (registers only)** | `msix_config` and `queue_msix_vector` are readable/writable in VirtIO `common_cfg`, but there is no PCI MSI/MSI-X capability (`0x11`), table/PBA BAR, or hypervisor MSI injection. |
| **Other PC Devices** | **Implemented** | `Serial16550` (`COM1` `0x3F8`, `IRQ4`), `CmosRtc` (`0x70/0x71`, including `0x34/0x35` >16 MiB RAM and read-only `0x0D` VRT), `Ps2Controller` (`0x60/0x64`, `IRQ1`/`IRQ12`), `VgaDevice` (Bochs VBE + `0x500` MMIO + `DISPI_VIDEO_MEMORY_64K`), `Ac97` (`8086:2415` + `cpal`), `DebugCon` (`0x402`, `0xE9` readback), `FwCfg` (`0x510..0x51C` PIO+DMA), and `PIIX4 PM` (`00:01.3` + `0x608` ACPI PM Timer in UEFI mode). |
| **UEFI Firmware** (`edk2-x86_64-code.fd`) | **Implemented (SEC/PEI/DXE/BDS)** | Loaded at `0xFFC8_4000..0x1_0000_0000` (`Machine::load_uefi_code`) via `--uefi` / `--uefi-code`; boots through SEC, PEI, DXE, QemuVideo GOP, and BDS under WHPX. SeaBIOS (`--bios`) preserved unchanged. |

---

## 2. Confirmed Bugs & Severity

1. **High — `PciFunction::new` wrote `revision` into PCI Command (`0x04`) and shifted Class Code (`rqem-devices/src/pci.rs`):**
   - `space[0x04] = revision` corrupted the PCI Command register at reset, while `class` was written to `0x08..0x0A` instead of `0x09..0x0B`, leaving Base Class (`0x0B`) as `0x00` on every PCI device.
2. **High — Missing `PCI_STATUS_CAP_LIST` (`0x10`) on VirtIO PCI devices (`rqem-devices/src/pci.rs`):**
   - `add_virtio_blk` and `add_virtio_net` wrote the capability pointer at `0x34 = 0x40` without setting bit 4 (`0x10`) in PCI Status (`0x06`). Linux's `pci_find_capability()` requires `PCI_STATUS_CAP_LIST` and previously ignored the VirtIO 1.0 capability chain (`virtio_pci: leaving for legacy driver`).
3. **Medium — Incomplete VirtIO 1.0 reset & zero-address queue enable (`rqem-devices/src/virtio.rs`):**
   - Writing `device_status = 0` did not clear `queue_desc`/`queue_avail`/`queue_used`, `msix_config`, or `queue_msix_vector`.
   - Writing `queue_enable = 1` did not check that `queue_desc`, `queue_avail`, and `queue_used` were non-zero.

---

## 3. Fixes Implemented

- **[rqem-devices/src/pci.rs](file:///c:/Users/jojin/Projects/rqem/rqem-devices/src/pci.rs):**
  - Fixed `PciFunction::new` to write `revision` at `0x08` and `(ProgIF, Subclass, BaseClass)` at `0x09..0x0B`, leaving PCI Command (`0x04..0x06`) at `0x0000`.
  - Set `PCI_STATUS_CAP_LIST` (`space[0x06] = 0x10`) and VirtIO Subsystem Vendor/Device IDs (`0x2C..0x30`) in `add_virtio_blk` and `add_virtio_net`.
- **[rqem-devices/src/virtio.rs](file:///c:/Users/jojin/Projects/rqem/rqem-devices/src/virtio.rs):**
  - Cleared `queue_desc`/`queue_avail`/`queue_used` (and `q_*`), `msix_config = 0xFFFF`, and `queue_msix_vector` (`0xFFFF`) on `device_status = 0` reset in both `VirtioBlkPci` and `VirtioNetPci`.
  - Required non-zero `queue_desc`, `queue_avail`, and `queue_used` before enabling a queue on `0x1C` writes.
- **Regression tests added:**
  - `rqem_devices::pci::tests::pci_class_revision_and_virtio_cap_list_status`
  - Extended `rqem_devices::virtio::tests::virtio_common_cfg_spec_offsets` to verify full reset cleanup and zero-address queue enable rejection.

---

## 4. Interrupt Architecture & Routing

- All guest device interrupts currently flow through `IrqRouter` (`rqem-core/src/irq.rs`) and are injected into WHPX via `WHvRegisterPendingInterruption` when `RFLAGS.IF = 1`, no interrupt shadow is active, and no interruption is already pending.
- `IrqRouter::acknowledge()` uses rotating priority past `last_acked` (added in Phase 2) so high-rate `IRQ0` (PIT) cannot starve `IRQ4` (UART) or PCI `INTx` lines (`IRQ10`/`IRQ11`).
- `Pic8259Pair` handles both Non-Specific (`0x20`) and Specific (`0x60 | irq`) / Rotate EOI commands so `in_service` clears reliably.

---

## 5. ACPI & VirtIO Status

- **ACPI:** Not yet implemented (`RSDP`/`RSDT`/`FADT`/`MADT` absent). Because MADT is absent, Linux uses 8259A virtual-wire PIC mode and skips IOAPIC setup.
- **VirtIO:** VirtIO 1.0 modern PCI discovery (`PCI_STATUS_CAP_LIST` + capability chain `0x40->0x50->0x64->0x74`, Subsystem Device ID `0x1100 >= 0x40`), `common_cfg` (`0x00..0x38`), `MAX_DESC_LEN` (16 MiB) descriptor bounds, checked sector arithmetic, device reset, and legacy INTx delivery are all verified by unit tests and EDK II `Virtio10.efi` / `VirtioBlkDxe.efi` binding. MSI-X remains unimplemented (register stubs only).

---

## 6. Verification Results

All checks ran after the final edit:

- `cargo fmt --check`: **passed**
- `cargo clippy --workspace --all-targets -- -D warnings`: **passed** (0 warnings)
- `cargo test --workspace`: **passed** (55 unit tests passed across workspace; 2 WHPX tests ignored by default)
  - `rqem-block`: 5 passed
  - `rqem-cli` unit tests: 4 passed
  - `rqem-core`: 10 passed
  - `rqem-devices`: 27 passed
  - `rqem-net`: 2 passed
  - `rqem-tcg`: 5 passed
  - `rqem-ui`: 2 passed
- `cargo test -p rqem-cli --test linux_boot_whpx -- --ignored --test-threads=1 --nocapture`: **passed** (`2 passed; 0 failed` in `19.30s`):
  - `alpine_linux_boots_to_serial_shell_whpx`: **passed**
  - `repeated_whpx_vm_boot_shutdown_cycles`: **passed**

---

## 7. Remaining Compatibility Limitations

1. **No ACPI tables (`RSDP`/`FADT`/`MADT`):** Guests that require ACPI (modern distro installers, UEFI/SMP, or IOAPIC-only kernels) will not find ACPI tables yet.
2. **IOAPIC interrupt delivery not wired:** `IoApic` stores RTEs for probes but does not inject interrupts into WHPX LAPIC.
3. **No MSI / MSI-X delivery:** VirtIO devices rely on legacy `INTx` (`IRQ10`/`IRQ11`).
4. **Single-vCPU only (`ProcessorCount = 1`):** SMP APIC startup (`INIT`/`SIPI`) is not implemented.
5. **Additional Linux distributions:** Only Alpine Linux 3.21 (`Linux 6.12.115-0-virt`) has been tested and verified in WHPX; Debian/Ubuntu remain untested.
