# RQEM Phase 6 — Stage 1: ACPI & IOAPIC Architecture Audit

This document records the pre-implementation architecture audit for **RQEM Phase 6 (`phase-6-acpi-ioapic`)**.

---

## 1. Current Interrupt Architecture

### 1.1 Device Interrupt Generation
Devices currently raise legacy ISA/PCI IRQ lines directly on `IrqRouter` (`rqem-core/src/irq.rs`) via `ctx.irq.raise(irq)`:
- `IRQ0`: 8254 PIT (`rqem-devices/src/pit.rs`)
- `IRQ1`: 8042 PS/2 keyboard (`rqem-devices/src/ps2.rs`)
- `IRQ4`: 16550 UART COM1 (`rqem-devices/src/serial.rs`)
- `IRQ5`: Intel AC97 audio (`rqem-devices/src/ac97.rs`)
- `IRQ10`: `virtio-blk-pci` (`rqem-devices/src/pci.rs`, `rqem-devices/src/virtio.rs`)
- `IRQ11`: `virtio-net-pci` (`rqem-devices/src/pci.rs`, `rqem-devices/src/virtio.rs`)
- `IRQ12`: 8042 PS/2 mouse (`rqem-devices/src/ps2.rs`)

**Gap:** Devices call `ctx.irq.raise(line)` but never call `ctx.irq.lower(line)` when their interrupt status register (e.g., VirtIO `ISR` read or UART `IIR`/data clear) is acknowledged. For edge-triggered PIC this worked, but real level-triggered IOAPIC routing requires explicit line assertion (`raise`) and deassertion (`lower`).

### 1.2 PIC Routing & Acknowledgement
- `Pic8259Pair` (`rqem-devices/src/pic.rs`, shared across `0x20..0x22` and `0xA0..0xA2` via `SharedPic`) implements ICW1..ICW4, OCW1 (IMR), OCW2 (generic & specific EOI), and OCW3 (IRR/ISR read).
- `IrqRouter` (`rqem-core/src/irq.rs`) stores `pending: u16`, `in_service: u16`, `mask: u16`, `master_offset`, `slave_offset`, and rotating `last_acked` priority.

### 1.3 WHPX Local APIC & Interrupt Delivery
- `WhpxBackend` (`rqem-accel/src/whpx.rs`) enables `WHvX64LocalApicEmulationModeXApic` (in-kernel xAPIC).
- External interrupts are injected at vCPU entry via `WHvRegisterPendingInterruption` (`InterruptionPending = 1`, `Type = 0` external interrupt, `InterruptionVector = vector`) when `RFLAGS.IF = 1`, `!exec_interrupt_shadow`, and `!exec_interruption_pending`.
- Note: `WHvRequestInterrupt` previously returned `HV_STATUS_INVALID_PARAMETER`, so `WHvRegisterPendingInterruption` + `WHvRunVpExitReasonX64ApicEoi` is the verified WHPX injection/EOI mechanism on this host.
- On guest writes to LAPIC EOI (`0xFEE000B0`), WHPX exits with `WHvRunVpExitReasonX64ApicEoi { InterruptVector }`, which currently calls `machine.irq.eoi_vector(vector)`.

### 1.4 Existing IOAPIC Stub
- `IoApic` (`rqem-devices/src/ioapic.rs`) at `0xFEC0_0000` stores `index` and 24 Redirection Table Entries (`rte_lo`, `rte_hi`, masked by default at reset), returning `ID = 0`, `VER = 0x0017_0020`, `ARB = 0x0100_0000`.
- **Gap:** It has no connection to `IrqRouter`, no trigger mode / polarity / destination / delivery mode / Remote IRR / EOI handling, and never injects interrupts.

### 1.5 Existing ACPI & `fw_cfg` Support
- **ACPI tables:** None exist yet.
- **`fw_cfg` (`rqem-devices/src/fw_cfg.rs`):** Currently registered only in UEFI mode (`rqem-cli/src/main.rs`), exposing `etc/e820`. `QemuFwCfgAcpiPlatform.efi` in EDK II logs `OnRootBridgesConnected: InstallAcpiTables: Not Found` because `etc/acpi/tables`, `etc/acpi/rsdp`, and `etc/table-loader` are absent.
- **`AcpiPmIo` (`rqem-devices/src/pci.rs`):** Exposes `PM1a_TMR` at `0x608` (3.579545 MHz) in UEFI mode only.

---

## 2. Proposed Phase 6 Architecture

```
Devices (PIT, UART, PS/2, AC97, VirtIO-blk/net)
   │  raise_irq(line) / lower_irq(line)
   ▼
IrqRouter (rqem-core) + IoApicState (0xFEC0_0000)
   ├── PIC Mode (line unmasked in 8259 IMR) ──► PIC vector (ICW2 + line)
   └── IOAPIC Mode (GSI unmasked in RTE, !RemoteIRR) ──► RTE vector
          │
          ▼
WhpxBackend vCPU loop
   ├── Pre-entry: WHvRegisterPendingInterruption(vector)
   └── Exit (WHvRunVpExitReasonX64ApicEoi) ──► clear PIC ISR / IOAPIC Remote IRR
```

### 2.1 ACPI Tables (Pure Rust, `rqem-core/src/acpi.rs`)
- Generate **RSDP** (v2.0, 36B), **RSDT**, **XSDT**, **FADT** (rev 3+, pointing to FACS and PM1a_EVT/CNT/TMR at `0x600..0x60C`), **FACS** (64B), and **MADT** (LAPIC `0xFEE0_0000`, 1 CPU `APIC ID = 0`, IOAPIC `id = 0` at `0xFEC0_0000` `GSI base = 0`, and Interrupt Source Override `IRQ0 -> GSI 2` + PCI level-triggered overrides where appropriate).
- **Discovery across all boot paths:**
  1. Register `FwCfg` (`0x510..0x51C`) and `AcpiPmIo` (`0x600..0x640`) + PIIX4 PM (`00:01.3`) for both BIOS and UEFI, and expose `etc/acpi/rsdp`, `etc/acpi/tables`, and `etc/table-loader` so both **SeaBIOS** and **EDK II (`QemuFwCfgAcpiPlatform.efi`)** install the tables natively.
  2. For direct `--kernel` boot (no firmware loader), also write the ACPI tables into reserved guest RAM and place RSDP in `0xE0000..0xFFFFF` (EBDA/BIOS scan window).

### 2.2 Functional IOAPIC (`rqem-devices/src/ioapic.rs` + `rqem-core/src/irq.rs`)
- Support MMIO `IOREGSEL` (`0x00`) and `IOWIN` (`0x10`) with proper size validation, `IOAPICID` (writable bits 27:24), `IOAPICVER` (`0x0017_0020`), `IOAPICARB`, and 24 64-bit RTEs (`0x10..=0x3F`).
- Track per-GSI input level (`line_level`), edge-latch (`irr`), Remote IRR (`bit 14`, read-only to guest), mask (`bit 16`), trigger mode (`bit 15`: 0=edge, 1=level), polarity (`bit 13`), delivery mode (`bits 10:8`), and destination (`rte_hi` bits 31:24).
- Prevent duplicate delivery: when a GSI is unmasked in IOAPIC (and not blocked by Remote IRR), deliver via IOAPIC; when masked in IOAPIC and unmasked in 8259 PIC, deliver via PIC. On `WHvRunVpExitReasonX64ApicEoi`, clear IOAPIC Remote IRR (and re-deliver if level-triggered input is still asserted) as well as PIC `in_service`.

### 2.3 Risks & Mitigations
1. **Duplicate PIC + IOAPIC delivery:** Mitigated by routing each line through IOAPIC when its IOAPIC RTE is unmasked (or PIC is masked), and through PIC only when PIC has the line unmasked and IOAPIC RTE is masked.
2. **Level-triggered interrupt storm:** Mitigated by setting Remote IRR (`bit 14`) on level-triggered delivery and having devices (`VirtioBlkPci`, `VirtioNetPci`) call `ctx.irq.lower(irq_line)` when their ISR is read.
3. **ACPI checksum / pointer errors:** Mitigated by strict unit tests verifying every signature, length, checksum, and physical pointer alignment.
