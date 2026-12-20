# RQEM 0.7.0 — Phase 6: ACPI Tables & Real IOAPIC Interrupt Delivery

This document describes the pure-Rust ACPI table generator, functional Intel 82093AA IOAPIC, and interrupt routing implemented in **RQEM 0.7.0 (`phase-6-acpi-ioapic`)**.

---

## 1. ACPI Architecture & Table Layout

`rqem-core/src/acpi.rs` generates spec-compliant ACPI 2.0+ tables in pure Rust:

- **RSDP (36 bytes, rev 2):** `"RSD PTR "`, OEM ID `"RQEM  "`, v1 checksum (bytes `0..20`) and extended v2 checksum (bytes `0..36`), pointing to both `RSDT` (32-bit) and `XSDT` (64-bit).
- **RSDT / XSDT:** Point to `FADT` and `MADT`.
- **FACS (64 bytes):** `"FACS"` signature, version `1`.
- **DSDT (36 bytes):** Minimal `"DSDT"` header with valid checksum.
- **FADT (`"FACP"`, 244 bytes, rev 3):** Points to `FACS` and `DSDT` (both 32-bit and 64-bit fields), sets `SCI_INT = 9`, `PM1a_EVT_BLK = 0x600`, `PM1a_CNT_BLK = 0x604`, `PM_TMR_BLK = 0x608`, `IA_PC_BOOT_ARCH = LEGACY_DEVICES | 8042`, `P_LVL2_LAT = 101`, `P_LVL3_LAT = 1001`.
- **MADT (`"APIC"`):**
  - Local APIC address `0xFEE0_0000`, `PCAT_COMPAT = 1` (dual 8259 PIC present).
  - Type 0 (Local APIC): 1 enabled vCPU (`Processor UID = 0`, `APIC ID = 0`).
  - Type 1 (I/O APIC): `ID = 0`, `Address = 0xFEC0_0000`, `GSI Base = 0`.
  - Type 2 (Interrupt Source Overrides):
    - `IRQ 0 -> GSI 2` (ISA bus default)
    - `IRQ 9 -> GSI 9` (active-high, level-triggered)
    - `IRQ 10 -> GSI 10` (VirtIO-blk PCI INTx, active-high, level-triggered)
    - `IRQ 11 -> GSI 11` (VirtIO-net PCI INTx, active-high, level-triggered)

### Firmware & Direct-Boot Discovery
- **SeaBIOS & EDK II UEFI:** `FwCfg` (`0x510..0x51C`), `AcpiPmIo` (`0x600..0x640`), and PIIX4 PM (`00:01.3`) are registered for both SeaBIOS and UEFI. `FwCfg` exposes `etc/acpi/rsdp`, `etc/acpi/tables`, and `etc/table-loader` (`ALLOCATE`, `ADD_POINTER`, `ADD_CHECKSUM`).
- **Direct `--kernel` boot:** `build_machine()` places RSDP at `0x000E_0000` (`ACPI_RSDP_BIOS_GPA`) and packed tables at `0x000E_1000`.

---

## 2. IOAPIC Architecture & Interrupt Routing

- **`IoApicState` (`rqem-core/src/irq.rs`) & `IoApic` (`rqem-devices/src/ioapic.rs`):**
  - `IOREGSEL` (`0xFEC0_0000`) and `IOWIN` (`0xFEC0_0010`) with 24 Redirection Table Entries (`0x10..=0x3F`, masked at reset).
  - Writable `IOAPICID` (bits `27:24`), read-only `IOAPICVER` (`0x0017_0020`), `IOAPICARB`, and read-only `Delivery Status` (bit 12) / `Remote IRR` (bit 14).
  - Supports edge-triggered (bit 15 = `0`) and level-triggered (bit 15 = `1`) modes, active-high/active-low polarity (bit 13), Fixed/LowestPriority delivery modes, destination APIC ID (`0` or broadcast `0xFF`), mask bit (bit 16), Remote IRR blocking, and EOI re-assertion when a level-triggered pin remains active.
- **PIC + IOAPIC Coexistence (`IrqRouter`):**
  - ISA `raise(irq)` / `lower(irq)` updates both the 8259 PIC pending bitmap and `IoApicState` pin level (mapping `IRQ 0 -> GSI 2`).
  - `IrqRouter::acknowledge()` delivers via IOAPIC when an IOAPIC GSI is unmasked and deliverable, and suppresses the corresponding 8259 PIC line so the same interrupt is never delivered twice.
  - On `WHvRunVpExitReasonX64ApicEoi`, `WhpxBackend` calls `machine.irq.eoi_vector(vector)`, clearing both IOAPIC Remote IRR (re-triggering if level-active) and PIC `in_service`.
- **Device Level/Edge Hygiene:**
  - `Pit8254::tick` pulses `lower(0); raise(0)` so edge-triggered `GSI 2` receives a rising edge on every timer tick.
  - `Serial16550` syncs `IRQ 4` (`raise`/`lower`) on `RBR`/`IIR`/`IER`/`FCR` and `tick()`.
  - `VirtioBlkPci` and `VirtioNetPci` call `ctx.irq.lower(self.irq_line)` when their `ISR` register is read.

---

## 3. Known Limitations

1. **Single vCPU (`APIC ID 0`):** SMP (`INIT`/`SIPI` and >1 Local APIC in MADT) is not implemented.
2. **AML / DSDT:** DSDT is a minimal 36-byte header without full AML device/PRT methods; PCI interrupts rely on MADT ISOs (`IRQ 10`/`11`) and legacy PIC/IOAPIC routing.
3. **MSI / MSI-X:** VirtIO devices still use legacy `INTx` routed through PIC/IOAPIC; MSI/MSI-X delivery is not implemented.
4. **ACPI Fixed Events:** `PM1a_TMR` (`0x608`) is functional, while `PM1a_EVT`/`PM1a_CNT` ACPI sleep/RTC events are minimal stubs (Linux logs a non-fatal warning on RTC fixed event enable).

---

## 4. Testing Instructions & Results

Run workspace formatting, Clippy, and unit tests:
```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Run WHPX integration tests (requires Windows WHPX, `firmware/edk2-x86_64-code.fd`, `RQEM_LINUX_KERNEL`, and `RQEM_LINUX_INITRD`):
```powershell
cargo test --release -p rqem-cli --test linux_boot_whpx -- --ignored --test-threads=1
```
