//! Pure-Rust ACPI table generation (RSDP, RSDT, XSDT, FADT, FACS, DSDT, MADT).
//!
//! Produces spec-compliant ACPI 2.0+ tables for:
//! 1. Direct guest RAM placement (e.g. `0x000E_0000` RSDP + reserved high RAM) for direct
//!    Linux `--kernel` boot.
//! 2. QEMU `fw_cfg` (`etc/acpi/rsdp`, `etc/acpi/tables`, `etc/table-loader`) for both SeaBIOS
//!    and EDK II (`QemuFwCfgAcpiPlatform.efi`).

pub const ACPI_RSDP_BIOS_GPA: u64 = 0x000E_0000;
pub const ACPI_LAPIC_ADDR: u32 = 0xFEE0_0000;
pub const ACPI_IOAPIC_ADDR: u32 = 0xFEC0_0000;
pub const ACPI_PM1A_EVT_BLK: u32 = 0x0600;
pub const ACPI_PM1A_CNT_BLK: u32 = 0x0604;
pub const ACPI_PM_TMR_BLK: u32 = 0x0608;
pub const ACPI_COM1_PORT: u64 = 0x03F8;
pub const ACPI_COM1_GSI: u32 = 4;

const OEM_ID: &[u8; 6] = b"RQEM  ";
const OEM_TABLE_ID: &[u8; 8] = b"RQEMACPI";
const CREATOR_ID: &[u8; 4] = b"RQEM";

// QEMU table-loader constants (128-byte entries).
const LOADER_CMD_ALLOCATE: u32 = 1;
const LOADER_CMD_ADD_POINTER: u32 = 2;
const LOADER_CMD_ADD_CHECKSUM: u32 = 3;
const LOADER_ZONE_HIGH: u8 = 1;
const LOADER_ZONE_FSEG: u8 = 2;

/// Offsets of each sub-table inside the packed `tables` blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcpiTableOffsets {
    pub facs: usize,
    pub dsdt: usize,
    pub fadt: usize,
    pub madt: usize,
    pub spcr: usize,
    pub rsdt: usize,
    pub xsdt: usize,
}

/// Complete packed ACPI tables (`rsdp` + `tables` blob) plus `fw_cfg` loader script.
#[derive(Debug, Clone)]
pub struct AcpiBundle {
    pub rsdp: Vec<u8>,
    pub tables: Vec<u8>,
    pub table_loader: Vec<u8>,
    pub offsets: AcpiTableOffsets,
}

/// Compute the 8-bit ACPI checksum byte such that `sum(slice) % 256 == 0`.
pub fn acpi_checksum(data: &[u8]) -> u8 {
    let sum = data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    0u8.wrapping_sub(sum)
}

/// Verify that all bytes in `data` sum to `0 mod 256`.
pub fn verify_acpi_checksum(data: &[u8]) -> bool {
    data.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)) == 0
}

fn write_sdt_header(buf: &mut [u8], sig: &[u8; 4], len: u32, revision: u8) {
    buf[0..4].copy_from_slice(sig);
    buf[4..8].copy_from_slice(&len.to_le_bytes());
    buf[8] = revision;
    buf[9] = 0; // checksum (filled last)
    buf[10..16].copy_from_slice(OEM_ID);
    buf[16..24].copy_from_slice(OEM_TABLE_ID);
    buf[24..28].copy_from_slice(&1u32.to_le_bytes()); // OEM revision
    buf[28..32].copy_from_slice(CREATOR_ID);
    buf[32..36].copy_from_slice(&1u32.to_le_bytes()); // Creator revision
}

fn write_gas(
    buf: &mut [u8],
    space_id: u8,
    bit_width: u8,
    bit_offset: u8,
    access_size: u8,
    addr: u64,
) {
    buf[0] = space_id;
    buf[1] = bit_width;
    buf[2] = bit_offset;
    buf[3] = access_size;
    buf[4..12].copy_from_slice(&addr.to_le_bytes());
}

fn build_facs() -> Vec<u8> {
    let mut b = vec![0u8; 64];
    b[0..4].copy_from_slice(b"FACS");
    b[4..8].copy_from_slice(&64u32.to_le_bytes());
    b[32] = 1; // version
    b
}

fn aml_pkg_len(body_len: usize) -> Vec<u8> {
    // ACPI Spec §20.2.4 PkgLength encoding.
    if body_len + 1 < 64 {
        vec![(body_len + 1) as u8]
    } else {
        let total = body_len + 2;
        vec![0x40 | ((total & 0x0F) as u8), (total >> 4) as u8]
    }
}

fn aml_wrap(prefix: &[u8], body: &[u8]) -> Vec<u8> {
    let len_bytes = aml_pkg_len(body.len());
    let mut out = Vec::with_capacity(prefix.len() + len_bytes.len() + body.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(&len_bytes);
    out.extend_from_slice(body);
    out
}

fn aml_dword(v: u32) -> [u8; 5] {
    let b = v.to_le_bytes();
    [0x0C, b[0], b[1], b[2], b[3]]
}

fn aml_byte(v: u8) -> Vec<u8> {
    match v {
        0 => vec![0x00],
        1 => vec![0x01],
        _ => vec![0x0A, v],
    }
}

fn build_dsdt() -> Vec<u8> {
    // 1. Name(_S5_, Package(4){ 5, 5, 0, 0 })
    let s5_pkg = aml_wrap(&[0x12], &[0x04, 0x0A, 0x05, 0x0A, 0x05, 0x00, 0x00]);
    let mut aml = Vec::new();
    aml.extend_from_slice(b"\x08_S5_");
    aml.extend_from_slice(&s5_pkg);

    // 2. Scope(\_SB_) { Device(PCI0) { _HID=PNP0A03, _UID=0, _PRT={ slots 1..=10 }, Device(LPCB) { KBD, MOU, RTC, COM1 } } }
    let mut prt_body = vec![10u8]; // 10 entries (PCI devs 1..=10)
    for dev in 1u32..=10 {
        let gsi = if dev % 2 == 0 { 10u8 } else { 11u8 };
        let mut ent = vec![4u8]; // Package(4): { Addr, Pin, Source=0, SourceIndex=GSI }
        ent.extend_from_slice(&aml_dword((dev << 16) | 0xFFFF));
        ent.push(0x00); // Pin A (0)
        ent.push(0x00); // Source = 0 (hardwired GSI)
        ent.extend_from_slice(&aml_byte(gsi));
        prt_body.extend_from_slice(&aml_wrap(&[0x12], &ent));
    }
    let prt_pkg = aml_wrap(&[0x12], &prt_body);

    // Helper for simple ISA device: Device(NAME) { Name(_HID, EISAID(id)) [Name(_UID, uid)] Name(_CRS, Buffer(...)) }
    let build_isa_dev = |name: &[u8; 4], eisa_id: u32, uid: Option<u8>, crs: &[u8]| -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(name);
        body.extend_from_slice(b"\x08_HID");
        body.extend_from_slice(&aml_dword(eisa_id));
        if let Some(u) = uid {
            body.extend_from_slice(b"\x08_UID");
            body.extend_from_slice(&aml_byte(u));
        }
        body.extend_from_slice(b"\x08_CRS");
        // BufferOp (0x11): PkgLen + ByteList(len) + bytes + EndTag(0x79, 0x00)
        let mut crs_full = crs.to_vec();
        crs_full.extend_from_slice(&[0x79, 0x00]); // EndTag
        let mut buf_inner = aml_byte(crs_full.len() as u8);
        buf_inner.extend_from_slice(&crs_full);
        body.extend_from_slice(&aml_wrap(&[0x11], &buf_inner));
        aml_wrap(&[0x5B, 0x82], &body)
    };

    // PNP0303 (PS/2 Keyboard): IO 0x60, IO 0x64, IRQ 1
    let kbd_dev = build_isa_dev(
        b"KBD_",
        0x0303_D041,
        None,
        &[
            0x47, 0x01, 0x60, 0x00, 0x60, 0x00, 0x01, 0x01, // IO 0x60, len 1
            0x47, 0x01, 0x64, 0x00, 0x64, 0x00, 0x01, 0x01, // IO 0x64, len 1
            0x22, 0x02, 0x00, // IRQNoFlags { 1 }
        ],
    );
    // PNP0F13 (PS/2 Mouse): IRQ 12
    let mou_dev = build_isa_dev(b"MOU_", 0x130F_D041, None, &[0x22, 0x00, 0x10]);
    // PNP0B00 (CMOS RTC): IO 0x70..0x71, IRQ 8
    let rtc_dev = build_isa_dev(
        b"RTC_",
        0x000B_D041,
        None,
        &[
            0x47, 0x01, 0x70, 0x00, 0x70, 0x00, 0x01, 0x02, // IO 0x70, len 2
            0x22, 0x00, 0x01, // IRQNoFlags { 8 }
        ],
    );
    // PNP0501 (COM1 16550 UART): IO 0x3F8..0x3FF, IRQ 4
    let com1_dev = build_isa_dev(
        b"COM1",
        0x0105_D041,
        Some(1),
        &[
            0x47, 0x01, 0xF8, 0x03, 0xF8, 0x03, 0x01, 0x08, // IO 0x3F8, len 8
            0x22, 0x10, 0x00, // IRQNoFlags { 4 }
        ],
    );

    let mut lpcb_body = Vec::new();
    lpcb_body.extend_from_slice(b"LPCB");
    lpcb_body.extend_from_slice(b"\x08_ADR");
    lpcb_body.extend_from_slice(&aml_dword(0x0001_0000)); // PIIX4 ISA bridge 00:01.0
    lpcb_body.extend_from_slice(&kbd_dev);
    lpcb_body.extend_from_slice(&mou_dev);
    lpcb_body.extend_from_slice(&rtc_dev);
    lpcb_body.extend_from_slice(&com1_dev);
    let lpcb_dev = aml_wrap(&[0x5B, 0x82], &lpcb_body);

    let mut pci_body = Vec::new();
    pci_body.extend_from_slice(b"PCI0");
    pci_body.extend_from_slice(b"\x08_HID");
    pci_body.extend_from_slice(&aml_dword(0x030A_D041)); // EISAID("PNP0A03")
    pci_body.extend_from_slice(b"\x08_UID\x00");
    pci_body.extend_from_slice(b"\x08_PRT");
    pci_body.extend_from_slice(&prt_pkg);
    pci_body.extend_from_slice(&lpcb_dev);

    let pci_dev = aml_wrap(&[0x5B, 0x82], &pci_body); // DeviceOp
    let mut sb_body = Vec::new();
    sb_body.extend_from_slice(b"_SB_");
    sb_body.extend_from_slice(&pci_dev);
    let sb_scope = aml_wrap(&[0x10], &sb_body); // ScopeOp
    aml.extend_from_slice(&sb_scope);

    let len = 36 + aml.len();
    let mut b = vec![0u8; len];
    write_sdt_header(&mut b, b"DSDT", len as u32, 2);
    b[36..].copy_from_slice(&aml);
    b[9] = acpi_checksum(&b);
    b
}

fn build_fadt(facs_addr: u64, dsdt_addr: u64) -> Vec<u8> {
    // ACPI 2.0+ FADT (244 bytes, revision 3).
    let mut b = vec![0u8; 244];
    write_sdt_header(&mut b, b"FACP", 244, 3);
    b[36..40].copy_from_slice(&(facs_addr as u32).to_le_bytes()); // FIRMWARE_CTRL
    b[40..44].copy_from_slice(&(dsdt_addr as u32).to_le_bytes()); // DSDT
    b[45] = 1; // Preferred_PM_Profile = Desktop
    b[46..48].copy_from_slice(&9u16.to_le_bytes()); // SCI_INT = 9
    b[56..60].copy_from_slice(&ACPI_PM1A_EVT_BLK.to_le_bytes()); // PM1a_EVT_BLK
    b[64..68].copy_from_slice(&ACPI_PM1A_CNT_BLK.to_le_bytes()); // PM1a_CNT_BLK
    b[76..80].copy_from_slice(&ACPI_PM_TMR_BLK.to_le_bytes()); // PM_TMR_BLK
    b[88] = 4; // PM1_EVT_LEN
    b[89] = 2; // PM1_CNT_LEN
    b[91] = 4; // PM_TMR_LEN
    b[96..98].copy_from_slice(&101u16.to_le_bytes()); // P_LVL2_LAT (>100 = C2 unsupported)
    b[98..100].copy_from_slice(&1001u16.to_le_bytes()); // P_LVL3_LAT (>1000 = C3 unsupported)
    b[109..111].copy_from_slice(&0x0003u16.to_le_bytes()); // IA_PC_BOOT_ARCH: LEGACY_DEVICES | 8042
    let flags: u32 = (1 << 0) | (1 << 2) | (1 << 4); // WBINVD | PROC_C1 | PWR_BUTTON (control method)
    b[112..116].copy_from_slice(&flags.to_le_bytes());
    b[132..140].copy_from_slice(&facs_addr.to_le_bytes()); // X_FIRMWARE_CTRL
    b[140..148].copy_from_slice(&dsdt_addr.to_le_bytes()); // X_DSDT
    write_gas(&mut b[148..160], 1, 32, 0, 3, ACPI_PM1A_EVT_BLK as u64); // X_PM1a_EVT_BLK
    write_gas(&mut b[172..184], 1, 16, 0, 2, ACPI_PM1A_CNT_BLK as u64); // X_PM1a_CNT_BLK
    write_gas(&mut b[208..220], 1, 32, 0, 3, ACPI_PM_TMR_BLK as u64); // X_PM_TMR_BLK
    b[9] = acpi_checksum(&b);
    b
}

fn push_madt_iso(out: &mut Vec<u8>, source_irq: u8, gsi: u32, flags: u16) {
    out.push(2); // Type 2 = Interrupt Source Override
    out.push(10); // Length
    out.push(0); // Bus = ISA
    out.push(source_irq);
    out.extend_from_slice(&gsi.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
}

fn build_spcr() -> Vec<u8> {
    // Microsoft Serial Port Console Redirection Table (80 bytes, rev 2).
    let mut b = vec![0u8; 80];
    write_sdt_header(&mut b, b"SPCR", 80, 2);
    b[36] = 0x00; // Interface Type: full 16550-compatible
    write_gas(&mut b[40..52], 1, 8, 0, 1, ACPI_COM1_PORT); // System I/O, byte access, 0x3F8
    b[52] = 0x03; // Interrupt Type: dual-8259 + IOAPIC
    b[53] = ACPI_COM1_GSI as u8; // IRQ 4
    b[54..58].copy_from_slice(&ACPI_COM1_GSI.to_le_bytes()); // GSI 4
    b[58] = 7; // Baud Rate: 115200
    b[59] = 0; // Parity: none
    b[60] = 1; // Stop Bits: 1
    b[61] = 0; // Flow Control: none
    b[62] = 0; // Terminal Type: VT100
    b[9] = acpi_checksum(&b);
    b
}

/// Build a MADT describing `cpu_count` enabled Local APICs (`APIC ID 0..cpu_count`).
/// Callers must only advertise `cpu_count` matching the actual vCPUs executed by the backend.
pub fn build_madt_with_cpus(cpu_count: u8) -> Vec<u8> {
    let mut b = vec![0u8; 44];
    b[36..40].copy_from_slice(&ACPI_LAPIC_ADDR.to_le_bytes());
    b[40..44].copy_from_slice(&1u32.to_le_bytes()); // Flags: PCAT_COMPAT (dual 8259 present)

    // Type 0: Processor Local APIC entries (Processor UID = id, APIC ID = id, Enabled).
    for id in 0..cpu_count.max(1) {
        b.extend_from_slice(&[0, 8, id, id]);
        b.extend_from_slice(&1u32.to_le_bytes());
    }

    // Type 1: I/O APIC (ID 0, Address 0xFEC0_0000, GSI Base 0).
    b.push(1);
    b.push(12);
    b.push(0); // IOAPIC ID
    b.push(0); // Reserved
    b.extend_from_slice(&ACPI_IOAPIC_ADDR.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // GSI base = 0

    // Type 2: Interrupt Source Overrides:
    // - IRQ0 (PIT) -> GSI 2 (bus default: edge-triggered, active-high)
    push_madt_iso(&mut b, 0, 2, 0x0000);
    // - IRQ9 (SCI) -> GSI 9 (active-high, level-triggered = 0x000D)
    push_madt_iso(&mut b, 9, 9, 0x000D);
    // - IRQ10 (VirtIO-blk PCI INTx) -> GSI 10 (active-high, level-triggered = 0x000D)
    push_madt_iso(&mut b, 10, 10, 0x000D);
    // - IRQ11 (VirtIO-net PCI INTx) -> GSI 11 (active-high, level-triggered = 0x000D)
    push_madt_iso(&mut b, 11, 11, 0x000D);

    let len = b.len() as u32;
    write_sdt_header(&mut b, b"APIC", len, 3);
    b[9] = acpi_checksum(&b);
    b
}

fn build_rsdt(entries: &[u32]) -> Vec<u8> {
    let len = 36 + entries.len() * 4;
    let mut b = vec![0u8; len];
    write_sdt_header(&mut b, b"RSDT", len as u32, 1);
    for (i, &addr) in entries.iter().enumerate() {
        b[36 + i * 4..40 + i * 4].copy_from_slice(&addr.to_le_bytes());
    }
    b[9] = acpi_checksum(&b);
    b
}

fn build_xsdt(entries: &[u64]) -> Vec<u8> {
    let len = 36 + entries.len() * 8;
    let mut b = vec![0u8; len];
    write_sdt_header(&mut b, b"XSDT", len as u32, 1);
    for (i, &addr) in entries.iter().enumerate() {
        b[36 + i * 8..44 + i * 8].copy_from_slice(&addr.to_le_bytes());
    }
    b[9] = acpi_checksum(&b);
    b
}

fn build_rsdp(rsdt_addr: u32, xsdt_addr: u64) -> Vec<u8> {
    let mut b = vec![0u8; 36];
    b[0..8].copy_from_slice(b"RSD PTR ");
    b[9..15].copy_from_slice(OEM_ID);
    b[15] = 2; // ACPI 2.0+
    b[16..20].copy_from_slice(&rsdt_addr.to_le_bytes());
    b[20..24].copy_from_slice(&36u32.to_le_bytes());
    b[24..32].copy_from_slice(&xsdt_addr.to_le_bytes());
    b[8] = acpi_checksum(&b[..20]);
    b[32] = acpi_checksum(&b[..36]);
    b
}

fn loader_entry_allocate(file: &str, align: u32, zone: u8) -> [u8; 128] {
    let mut e = [0u8; 128];
    e[0..4].copy_from_slice(&LOADER_CMD_ALLOCATE.to_le_bytes());
    let fb = file.as_bytes();
    e[4..4 + fb.len()].copy_from_slice(fb);
    e[60..64].copy_from_slice(&align.to_le_bytes());
    e[64] = zone;
    e
}

fn loader_entry_add_pointer(dst_file: &str, src_file: &str, offset: u32, size: u8) -> [u8; 128] {
    let mut e = [0u8; 128];
    e[0..4].copy_from_slice(&LOADER_CMD_ADD_POINTER.to_le_bytes());
    let db = dst_file.as_bytes();
    e[4..4 + db.len()].copy_from_slice(db);
    let sb = src_file.as_bytes();
    e[60..60 + sb.len()].copy_from_slice(sb);
    e[116..120].copy_from_slice(&offset.to_le_bytes());
    e[120] = size;
    e
}

fn loader_entry_add_checksum(file: &str, result_off: u32, start: u32, length: u32) -> [u8; 128] {
    let mut e = [0u8; 128];
    e[0..4].copy_from_slice(&LOADER_CMD_ADD_CHECKSUM.to_le_bytes());
    let fb = file.as_bytes();
    e[4..4 + fb.len()].copy_from_slice(fb);
    e[60..64].copy_from_slice(&result_off.to_le_bytes());
    e[64..68].copy_from_slice(&start.to_le_bytes());
    e[68..72].copy_from_slice(&length.to_le_bytes());
    e
}

/// Build the complete ACPI bundle relocated at `tables_base_gpa` (for direct RAM placement)
/// and with a QEMU `etc/table-loader` script (for SeaBIOS and EDK II `QemuFwCfgAcpiPlatform`).
pub fn build_acpi_bundle(tables_base_gpa: u64) -> AcpiBundle {
    build_acpi_bundle_with_cpus(tables_base_gpa, 1)
}

/// Build the complete ACPI bundle for `cpu_count` vCPUs relocated at `tables_base_gpa`.
pub fn build_acpi_bundle_with_cpus(tables_base_gpa: u64, cpu_count: u8) -> AcpiBundle {
    let facs = build_facs();
    let dsdt = build_dsdt();
    let madt = build_madt_with_cpus(cpu_count.max(1));
    let spcr = build_spcr();

    let align16 = |v: usize| (v + 15) & !15;

    let facs_off = 0usize; // 64-byte aligned when tables_base_gpa is >= 64B aligned
    let dsdt_off = align16(facs_off + facs.len());
    let fadt_off = align16(dsdt_off + dsdt.len());
    let fadt_len = 244usize;
    let madt_off = align16(fadt_off + fadt_len);
    let spcr_off = align16(madt_off + madt.len());
    let rsdt_off = align16(spcr_off + spcr.len());
    let rsdt_len = 36 + 3 * 4;
    let xsdt_off = align16(rsdt_off + rsdt_len);
    let xsdt_len = 36 + 3 * 8;
    let total_len = xsdt_off + xsdt_len;

    let offsets = AcpiTableOffsets {
        facs: facs_off,
        dsdt: dsdt_off,
        fadt: fadt_off,
        madt: madt_off,
        spcr: spcr_off,
        rsdt: rsdt_off,
        xsdt: xsdt_off,
    };

    // Build firmware-relocatable tables (with relative offsets for table-loader) AND
    // RAM-relocated tables at `tables_base_gpa`.
    let build_tables_blob = |base: u64| -> Vec<u8> {
        let mut blob = vec![0u8; total_len];
        blob[facs_off..facs_off + facs.len()].copy_from_slice(&facs);
        blob[dsdt_off..dsdt_off + dsdt.len()].copy_from_slice(&dsdt);
        let fadt = build_fadt(base + facs_off as u64, base + dsdt_off as u64);
        blob[fadt_off..fadt_off + fadt.len()].copy_from_slice(&fadt);
        blob[madt_off..madt_off + madt.len()].copy_from_slice(&madt);
        blob[spcr_off..spcr_off + spcr.len()].copy_from_slice(&spcr);
        let rsdt = build_rsdt(&[
            (base + fadt_off as u64) as u32,
            (base + madt_off as u64) as u32,
            (base + spcr_off as u64) as u32,
        ]);
        blob[rsdt_off..rsdt_off + rsdt.len()].copy_from_slice(&rsdt);
        let xsdt = build_xsdt(&[
            base + fadt_off as u64,
            base + madt_off as u64,
            base + spcr_off as u64,
        ]);
        blob[xsdt_off..xsdt_off + xsdt.len()].copy_from_slice(&xsdt);
        blob
    };

    let tables = build_tables_blob(tables_base_gpa);
    let rsdp = build_rsdp(
        (tables_base_gpa + rsdt_off as u64) as u32,
        tables_base_gpa + xsdt_off as u64,
    );

    // Build fw_cfg table-loader script.
    // Firmware allocates `etc/acpi/tables` and `etc/acpi/rsdp` and adds base GPAs to the
    // relative offsets stored in the fw_cfg copies (when base=0).
    let mut loader = Vec::new();
    loader.extend_from_slice(&loader_entry_allocate(
        "etc/acpi/tables",
        64,
        LOADER_ZONE_HIGH,
    ));
    loader.extend_from_slice(&loader_entry_allocate(
        "etc/acpi/rsdp",
        16,
        LOADER_ZONE_FSEG,
    ));

    // Patch FADT -> FACS & DSDT (both 32-bit and 64-bit fields), then FADT checksum.
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (fadt_off + 36) as u32,
        4,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (fadt_off + 40) as u32,
        4,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (fadt_off + 132) as u32,
        8,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (fadt_off + 140) as u32,
        8,
    ));
    loader.extend_from_slice(&loader_entry_add_checksum(
        "etc/acpi/tables",
        (fadt_off + 9) as u32,
        fadt_off as u32,
        fadt_len as u32,
    ));

    // Patch RSDT entries -> FADT, MADT, SPCR, then RSDT checksum.
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (rsdt_off + 36) as u32,
        4,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (rsdt_off + 40) as u32,
        4,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (rsdt_off + 44) as u32,
        4,
    ));
    loader.extend_from_slice(&loader_entry_add_checksum(
        "etc/acpi/tables",
        (rsdt_off + 9) as u32,
        rsdt_off as u32,
        rsdt_len as u32,
    ));

    // Patch XSDT entries -> FADT, MADT, SPCR, then XSDT checksum.
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (xsdt_off + 36) as u32,
        8,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (xsdt_off + 44) as u32,
        8,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/tables",
        "etc/acpi/tables",
        (xsdt_off + 52) as u32,
        8,
    ));
    loader.extend_from_slice(&loader_entry_add_checksum(
        "etc/acpi/tables",
        (xsdt_off + 9) as u32,
        xsdt_off as u32,
        xsdt_len as u32,
    ));

    // Patch RSDP -> RSDT (u32 at 16) and XSDT (u64 at 24), then RSDP v1 + v2 checksums.
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/rsdp",
        "etc/acpi/tables",
        16,
        4,
    ));
    loader.extend_from_slice(&loader_entry_add_pointer(
        "etc/acpi/rsdp",
        "etc/acpi/tables",
        24,
        8,
    ));
    loader.extend_from_slice(&loader_entry_add_checksum("etc/acpi/rsdp", 8, 0, 20));
    loader.extend_from_slice(&loader_entry_add_checksum("etc/acpi/rsdp", 32, 0, 36));

    AcpiBundle {
        rsdp,
        tables,
        table_loader: loader,
        offsets,
    }
}

/// Build the relocatable (`base = 0`) ACPI blobs for `fw_cfg` (`etc/acpi/rsdp`,
/// `etc/acpi/tables`, `etc/table-loader`).
pub fn build_fw_cfg_acpi() -> AcpiBundle {
    build_fw_cfg_acpi_with_cpus(1)
}

/// Build the relocatable (`base = 0`) ACPI blobs for `fw_cfg` with `cpu_count` vCPUs.
pub fn build_fw_cfg_acpi_with_cpus(cpu_count: u8) -> AcpiBundle {
    build_acpi_bundle_with_cpus(0, cpu_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acpi_rsdp_rsdt_xsdt_fadt_madt_checksums_and_entries() {
        let base = 0x000E_1000u64;
        let bundle = build_acpi_bundle(base);
        let t = &bundle.tables;
        let o = &bundle.offsets;

        // RSDP signature, length, pointers, v1 & v2 checksums.
        assert_eq!(&bundle.rsdp[0..8], b"RSD PTR ");
        assert_eq!(bundle.rsdp[15], 2);
        assert!(verify_acpi_checksum(&bundle.rsdp[..20]));
        assert!(verify_acpi_checksum(&bundle.rsdp[..36]));
        let rsdt_ptr = u32::from_le_bytes(bundle.rsdp[16..20].try_into().unwrap()) as u64;
        let xsdt_ptr = u64::from_le_bytes(bundle.rsdp[24..32].try_into().unwrap());
        assert_eq!(rsdt_ptr, base + o.rsdt as u64);
        assert_eq!(xsdt_ptr, base + o.xsdt as u64);

        // FACS
        assert_eq!(&t[o.facs..o.facs + 4], b"FACS");

        // DSDT
        let dsdt_len = u32::from_le_bytes(t[o.dsdt + 4..o.dsdt + 8].try_into().unwrap()) as usize;
        assert_eq!(&t[o.dsdt..o.dsdt + 4], b"DSDT");
        assert!(verify_acpi_checksum(&t[o.dsdt..o.dsdt + dsdt_len]));

        // FADT
        let fadt_len = u32::from_le_bytes(t[o.fadt + 4..o.fadt + 8].try_into().unwrap()) as usize;
        assert_eq!(&t[o.fadt..o.fadt + 4], b"FACP");
        assert_eq!(fadt_len, 244);
        assert!(verify_acpi_checksum(&t[o.fadt..o.fadt + fadt_len]));
        let fadt_facs = u32::from_le_bytes(t[o.fadt + 36..o.fadt + 40].try_into().unwrap()) as u64;
        let fadt_dsdt = u32::from_le_bytes(t[o.fadt + 40..o.fadt + 44].try_into().unwrap()) as u64;
        assert_eq!(fadt_facs, base + o.facs as u64);
        assert_eq!(fadt_dsdt, base + o.dsdt as u64);
        assert_eq!(
            u32::from_le_bytes(t[o.fadt + 76..o.fadt + 80].try_into().unwrap()),
            ACPI_PM_TMR_BLK
        );

        // MADT
        let madt_len = u32::from_le_bytes(t[o.madt + 4..o.madt + 8].try_into().unwrap()) as usize;
        assert_eq!(&t[o.madt..o.madt + 4], b"APIC");
        assert!(verify_acpi_checksum(&t[o.madt..o.madt + madt_len]));
        assert_eq!(
            u32::from_le_bytes(t[o.madt + 36..o.madt + 40].try_into().unwrap()),
            ACPI_LAPIC_ADDR
        );
        // Walk MADT sub-entries: 1 LAPIC (id 0), 1 IOAPIC (0xFEC0_0000, GSI 0), 4 ISOs.
        let mut pos = o.madt + 44;
        let mut lapics = 0;
        let mut ioapics = 0;
        let mut isos = Vec::new();
        while pos < o.madt + madt_len {
            let ty = t[pos];
            let elen = t[pos + 1] as usize;
            assert!(elen >= 2);
            match ty {
                0 => {
                    assert_eq!(t[pos + 3], 0); // APIC ID 0
                    lapics += 1;
                }
                1 => {
                    let addr = u32::from_le_bytes(t[pos + 4..pos + 8].try_into().unwrap());
                    let gsi_base = u32::from_le_bytes(t[pos + 8..pos + 12].try_into().unwrap());
                    assert_eq!(addr, ACPI_IOAPIC_ADDR);
                    assert_eq!(gsi_base, 0);
                    ioapics += 1;
                }
                2 => {
                    let src = t[pos + 3];
                    let gsi = u32::from_le_bytes(t[pos + 4..pos + 8].try_into().unwrap());
                    isos.push((src, gsi));
                }
                _ => {}
            }
            pos += elen;
        }
        assert_eq!(lapics, 1);
        assert_eq!(ioapics, 1);
        assert!(isos.contains(&(0, 2)));
        assert!(isos.contains(&(10, 10)));
        assert!(isos.contains(&(11, 11)));

        // SPCR
        let spcr_len = u32::from_le_bytes(t[o.spcr + 4..o.spcr + 8].try_into().unwrap()) as usize;
        assert_eq!(&t[o.spcr..o.spcr + 4], b"SPCR");
        assert_eq!(spcr_len, 80);
        assert!(verify_acpi_checksum(&t[o.spcr..o.spcr + spcr_len]));
        assert_eq!(
            u64::from_le_bytes(t[o.spcr + 44..o.spcr + 52].try_into().unwrap()),
            ACPI_COM1_PORT
        );
        assert_eq!(
            u32::from_le_bytes(t[o.spcr + 54..o.spcr + 58].try_into().unwrap()),
            ACPI_COM1_GSI
        );

        // RSDT & XSDT
        let rsdt_len = u32::from_le_bytes(t[o.rsdt + 4..o.rsdt + 8].try_into().unwrap()) as usize;
        assert_eq!(&t[o.rsdt..o.rsdt + 4], b"RSDT");
        assert!(verify_acpi_checksum(&t[o.rsdt..o.rsdt + rsdt_len]));
        let xsdt_len = u32::from_le_bytes(t[o.xsdt + 4..o.xsdt + 8].try_into().unwrap()) as usize;
        assert_eq!(&t[o.xsdt..o.xsdt + 4], b"XSDT");
        assert!(verify_acpi_checksum(&t[o.xsdt..o.xsdt + xsdt_len]));
    }

    #[test]
    fn fw_cfg_table_loader_relocates_and_checksums_cleanly() {
        let mut fw = build_fw_cfg_acpi();
        let tables_gpa = 0x1FFE_0000u64;
        let rsdp_gpa = 0x000F_0000u64;
        assert_eq!(fw.table_loader.len() % 128, 0);

        for chunk in fw.table_loader.as_chunks::<128>().0 {
            let cmd = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let dst_name = std::str::from_utf8(&chunk[4..60])
                .unwrap()
                .trim_end_matches('\0');
            match cmd {
                LOADER_CMD_ALLOCATE => {}
                LOADER_CMD_ADD_POINTER => {
                    let src_name = std::str::from_utf8(&chunk[60..116])
                        .unwrap()
                        .trim_end_matches('\0');
                    let off = u32::from_le_bytes(chunk[116..120].try_into().unwrap()) as usize;
                    let size = chunk[120];
                    let addend = match src_name {
                        "etc/acpi/tables" => tables_gpa,
                        "etc/acpi/rsdp" => rsdp_gpa,
                        _ => panic!("unexpected src {src_name}"),
                    };
                    let target = match dst_name {
                        "etc/acpi/tables" => &mut fw.tables,
                        "etc/acpi/rsdp" => &mut fw.rsdp,
                        _ => panic!("unexpected dst {dst_name}"),
                    };
                    if size == 4 {
                        let v = u32::from_le_bytes(target[off..off + 4].try_into().unwrap()) as u64;
                        target[off..off + 4].copy_from_slice(&((v + addend) as u32).to_le_bytes());
                    } else {
                        let v = u64::from_le_bytes(target[off..off + 8].try_into().unwrap());
                        target[off..off + 8].copy_from_slice(&(v + addend).to_le_bytes());
                    }
                }
                LOADER_CMD_ADD_CHECKSUM => {
                    let res = u32::from_le_bytes(chunk[60..64].try_into().unwrap()) as usize;
                    let start = u32::from_le_bytes(chunk[64..68].try_into().unwrap()) as usize;
                    let len = u32::from_le_bytes(chunk[68..72].try_into().unwrap()) as usize;
                    let target = match dst_name {
                        "etc/acpi/tables" => &mut fw.tables,
                        "etc/acpi/rsdp" => &mut fw.rsdp,
                        _ => panic!("unexpected dst {dst_name}"),
                    };
                    target[res] = 0;
                    target[res] = acpi_checksum(&target[start..start + len]);
                }
                _ => panic!("unknown loader cmd {cmd}"),
            }
        }

        // Compare relocated fw_cfg tables against direct-relocated bundle!
        let direct = build_acpi_bundle(tables_gpa);
        assert_eq!(fw.tables, direct.tables);
        assert_eq!(fw.rsdp, direct.rsdp);
    }

    #[test]
    fn madt_with_multiple_cpus_has_valid_checksum_and_entries() {
        let madt = build_madt_with_cpus(4);
        assert_eq!(&madt[0..4], b"APIC");
        let len = u32::from_le_bytes(madt[4..8].try_into().unwrap()) as usize;
        assert_eq!(len, madt.len());
        assert!(verify_acpi_checksum(&madt));
        let mut pos = 44;
        let mut ids = Vec::new();
        while pos < len {
            let ty = madt[pos];
            let elen = madt[pos + 1] as usize;
            if ty == 0 {
                ids.push(madt[pos + 3]);
            }
            pos += elen;
        }
        assert_eq!(ids, vec![0, 1, 2, 3]);
    }
}
