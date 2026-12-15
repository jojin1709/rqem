//! Direct Linux `bzImage` boot protocol loader (Phase 2A).
//!
//! Mirrors QEMU's `x86_load_linux` (`qemu-master/hw/i386/x86-common.c`)
//! address choices for protocol >= 0x202:
//! - setup/boot_params (zero page) at `0x10000`, expanded to a 4 KiB
//!   zero-page buffer patched in place (loader type `0xB0`, `CAN_USE_HEAP`,
//!   heap end, `cmd_line_ptr`, `ramdisk_image/size`, `code32_start`, E820);
//! - kernel command line at `0x20000`;
//! - protected-mode payload at `0x100000` (`code32_start`);
//! - initrd at the top of RAM (below `initrd_addr_max` and below 4 GiB),
//!   page-aligned down, exactly like QEMU's `(initrd_max - size) & ~4095`;
//! - a minimal flat GDT at `0x1000` (null + code32 + data32) for protected
//!   entry. The kernel's `startup_32` loads its own GDT immediately; this
//!   one only needs to be *valid* for the first instructions.
//!
//! Field offsets are the Linux x86 boot protocol ABI
//! (`arch/x86/include/uapi/asm/bootparam.h`): `e820_entries` @`0x1E8`,
//! `e820_table` @`0x2D0` (20-byte entries), setup header fields
//! `ramdisk_image` @`0x218`, `heap_end_ptr` @`0x224`, `cmd_line_ptr`
//! @`0x228`, `initrd_addr_max` @`0x22C`, `payload_offset` @`0x248`.
//!
//! Entry is direct protected-mode (no real-mode setup code execution):
//! CS/DS/ES/SS flat 32-bit, `ESI = boot_params`, `EIP = code32_start`,
//! `CR0.PE = 1` — applied by the backends from [`LinuxEntry`].

use crate::machine::Machine;
use std::fmt;

pub const BOOT_PARAMS_ADDR: u64 = 0x1_0000;
pub const CMDLINE_ADDR: u64 = 0x2_0000;
pub const CODE32_START: u64 = 0x10_0000;
pub const GDT_ADDR: u64 = 0x1000;
pub const STACK_TOP: u64 = 0x8_FFF0;

const MIN_PROTOCOL: u16 = 0x0206;
const XLF_CAN_BE_LOADED_ABOVE_4G: u16 = 1 << 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BzImageHeader {
    pub setup_sects: u8,
    pub protocol: u16,
    pub loadflags: u8,
    pub xloadflags: u16,
    pub code32_start: u32,
    pub kernel_alignment: u32,
    pub initrd_addr_max: u32,
    pub payload_offset: u32,
    pub payload_length: u32,
    pub sys_size_paragraphs: u32,
    /// Total setup bytes to copy: `(setup_sects+1)*512` (sects==0 means 4).
    pub setup_size: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxBootError {
    TooSmall { len: usize },
    BadMagic { found: u32 },
    ProtocolTooOld { protocol: u16 },
    SetupTooLarge { setup_size: usize },
    KernelDoesNotFit { prot_end: u64, ram_size: u64 },
    InitrdTooLarge { len: usize, max: u64 },
    InitrdOverlapsKernel { addr: u64 },
    GuestMemory(String),
}

impl fmt::Display for LinuxBootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinuxBootError::TooSmall { len } => {
                write!(f, "bzImage too small ({len} bytes, need at least 0x250)")
            }
            LinuxBootError::BadMagic { found } => {
                write!(
                    f,
                    "bad bzImage magic {found:#010x} (expected 'HdrS' 0x53726448)"
                )
            }
            LinuxBootError::ProtocolTooOld { protocol } => write!(
                f,
                "bzImage protocol {protocol:#06x} < 0x206 not supported by RQEM direct boot"
            ),
            LinuxBootError::SetupTooLarge { setup_size } => write!(
                f,
                "setup size {setup_size} does not fit below cmdline address {CMDLINE_ADDR:#x}"
            ),
            LinuxBootError::KernelDoesNotFit { prot_end, ram_size } => write!(
                f,
                "kernel payload ends at {prot_end:#x} beyond RAM size {ram_size:#x}"
            ),
            LinuxBootError::InitrdTooLarge { len, max } => {
                write!(f, "initrd of {len} bytes exceeds max {max:#x}")
            }
            LinuxBootError::InitrdOverlapsKernel { addr } => {
                write!(f, "initrd at {addr:#x} overlaps kernel payload")
            }
            LinuxBootError::GuestMemory(m) => write!(f, "guest memory error: {m}"),
        }
    }
}
impl std::error::Error for LinuxBootError {}

pub type LinuxBootResult<T> = Result<T, LinuxBootError>;

fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn wr_u16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}
fn wr_u32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn wr_u64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Parse and validate the bzImage setup header.
pub fn parse_header(bytes: &[u8]) -> LinuxBootResult<BzImageHeader> {
    if bytes.len() < 0x250 {
        return Err(LinuxBootError::TooSmall { len: bytes.len() });
    }
    let magic = rd_u32(bytes, 0x202);
    if magic != 0x5372_6448 {
        return Err(LinuxBootError::BadMagic { found: magic });
    }
    let protocol = rd_u16(bytes, 0x206);
    if protocol < MIN_PROTOCOL {
        return Err(LinuxBootError::ProtocolTooOld { protocol });
    }
    let setup_sects_raw = bytes[0x1F1];
    let setup_sects = if setup_sects_raw == 0 {
        4
    } else {
        setup_sects_raw
    };
    let setup_size = (setup_sects as usize + 1) * 512;
    Ok(BzImageHeader {
        setup_sects: setup_sects_raw,
        protocol,
        loadflags: bytes[0x211],
        xloadflags: rd_u16(bytes, 0x236),
        code32_start: rd_u32(bytes, 0x214),
        kernel_alignment: rd_u32(bytes, 0x230),
        initrd_addr_max: rd_u32(bytes, 0x22C),
        payload_offset: rd_u32(bytes, 0x248),
        payload_length: rd_u32(bytes, 0x24C),
        sys_size_paragraphs: rd_u32(bytes, 0x1F4),
        setup_size,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct E820Entry {
    pub addr: u64,
    pub size: u64,
    pub ty: u32,
}

pub const E820_RAM: u32 = 1;
pub const E820_RESERVED: u32 = 2;

/// E820 map for the RQEM PC machine (mirrors QEMU `pc.c` splitting the
/// below-4G RAM, with the EBDA/ROM hole carved out):
/// `[0, 0x9FC00)` RAM, `[0x9FC00, 0x100000)` reserved, `[1M, ram)` RAM.
pub fn build_e820(ram_size: u64) -> Vec<E820Entry> {
    let mut v = Vec::with_capacity(3);
    v.push(E820Entry {
        addr: 0,
        size: 0x9FC00,
        ty: E820_RAM,
    });
    v.push(E820Entry {
        addr: 0x9FC00,
        size: 0x100000 - 0x9FC00,
        ty: E820_RESERVED,
    });
    if ram_size > 0x100000 {
        v.push(E820Entry {
            addr: 0x100000,
            size: ram_size - 0x100000,
            ty: E820_RAM,
        });
    }
    v
}

/// Initial register state for direct protected-mode kernel entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxEntry {
    pub rip: u64,
    pub rsp: u64,
    pub boot_params: u64,
    pub gdt_base: u64,
    pub gdt_limit: u16,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum EntryPoint {
    #[default]
    BiosReset,
    Linux(LinuxEntry),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedLinux {
    pub header: BzImageHeader,
    pub entry: LinuxEntry,
    pub cmdline_addr: u64,
    pub kernel_addr: u64,
    pub kernel_len: usize,
    pub initrd_addr: Option<u64>,
    pub e820: Vec<E820Entry>,
}

fn gdt_flat() -> [u8; 24] {
    // null | code32 (base0 limit4G access 0x9B gran 0xCF) | data32 (0x93)
    let mut g = [0u8; 24];
    let desc = |g: &mut [u8; 24], slot: usize, access: u8| {
        let o = slot * 8;
        g[o] = 0xFF;
        g[o + 1] = 0xFF; // limit[15:0]
        g[o + 2] = 0x00; // base[23:0]
        g[o + 3] = 0x00;
        g[o + 4] = 0x00;
        g[o + 5] = access;
        g[o + 6] = 0xCF; // limit[19:16]=F, G=1, D=1
        g[o + 7] = 0x00; // base[31:24]
    };
    desc(&mut g, 1, 0x9B);
    desc(&mut g, 2, 0x93);
    g
}

/// Load a bzImage (+ optional initrd/cmdline) into `machine` following the
/// QEMU `x86_load_linux` layout. Does not touch device state.
pub fn load_linux(
    machine: &mut Machine,
    kernel: &[u8],
    initrd: Option<&[u8]>,
    cmdline: &str,
) -> LinuxBootResult<LoadedLinux> {
    let header = parse_header(kernel)?;
    if header.setup_size > kernel.len() {
        return Err(LinuxBootError::TooSmall { len: kernel.len() });
    }
    if BOOT_PARAMS_ADDR + header.setup_size as u64 > CMDLINE_ADDR {
        return Err(LinuxBootError::SetupTooLarge {
            setup_size: header.setup_size,
        });
    }
    let ram_size = machine.ram_size();
    if ram_size <= CODE32_START {
        return Err(LinuxBootError::KernelDoesNotFit {
            prot_end: CODE32_START,
            ram_size,
        });
    }

    // Protected payload: everything after the setup sectors (the stub at
    // code32_start finds the compressed payload via payload_offset).
    let payload = &kernel[header.setup_size..];
    let prot_end = CODE32_START + payload.len() as u64;
    if prot_end > ram_size {
        return Err(LinuxBootError::KernelDoesNotFit { prot_end, ram_size });
    }

    // Initrd placement (QEMU): below initrd_addr_max, below RAM top.
    let initrd_max_hdr: u64 =
        if header.protocol >= 0x20C && header.xloadflags & XLF_CAN_BE_LOADED_ABOVE_4G != 0 {
            u32::MAX as u64
        } else if header.protocol >= 0x203 && header.initrd_addr_max != 0 {
            header.initrd_addr_max as u64
        } else {
            0x37FF_FFFF
        };
    let initrd_max = initrd_max_hdr.min(ram_size.saturating_sub(1));
    let initrd_addr: Option<u64> = match initrd {
        Some(data) => {
            if (data.len() as u64) > initrd_max {
                return Err(LinuxBootError::InitrdTooLarge {
                    len: data.len(),
                    max: initrd_max,
                });
            }
            let addr = (initrd_max - data.len() as u64) & !0xFFFu64;
            if addr < prot_end && addr + data.len() as u64 > CODE32_START {
                return Err(LinuxBootError::InitrdOverlapsKernel { addr });
            }
            Some(addr)
        }
        None => None,
    };

    // Zero page: 4 KiB zeroed boot_params with ONLY `setup_header`
    // (0x1F1..0x202+jump_len) copied from the bzImage. Copying the real-mode
    // setup code below 0x1F1 would leave machine code in `ext_ramdisk_size`
    // (0x0C4) and `ext_cmd_line_ptr` (0x0C8).
    let mut zp = vec![0u8; 0x1000];
    let hdr_end = (0x202usize + kernel[0x201] as usize)
        .clamp(0x250, 0x290)
        .min(kernel.len());
    zp[0x1F1..hdr_end].copy_from_slice(&kernel[0x1F1..hdr_end]);
    zp[0x1EF] = 0; // sentinel: bootloader-provided fields are valid
    zp[0x210] = 0xB0; // loader type: QEMU (high nybble B)
    zp[0x211] |= 0x80; // CAN_USE_HEAP
    wr_u32(&mut zp, 0x214, CODE32_START as u32); // code32_start
    if let (Some(addr), Some(data)) = (initrd_addr, initrd) {
        wr_u32(&mut zp, 0x218, addr as u32);
        wr_u32(&mut zp, 0x21C, data.len() as u32);
    }
    wr_u16(
        &mut zp,
        0x224,
        (CMDLINE_ADDR - BOOT_PARAMS_ADDR - 0x200) as u16,
    ); // heap_end_ptr
    wr_u32(&mut zp, 0x228, CMDLINE_ADDR as u32); // cmd_line_ptr
    wr_u32(&mut zp, 0x238, (cmdline.len() + 1) as u32); // cmdline_size
    wr_u32(&mut zp, 0x1E0, (ram_size / 1024) as u32); // alt_mem_k

    let e820 = build_e820(ram_size);
    zp[0x1E8] = e820.len() as u8;
    for (i, e) in e820.iter().enumerate() {
        let o = 0x2D0 + i * 20;
        wr_u64(&mut zp, o, e.addr);
        wr_u64(&mut zp, o + 8, e.size);
        wr_u32(&mut zp, o + 16, e.ty);
    }

    let write = |m: &mut Machine, addr: u64, data: &[u8]| -> LinuxBootResult<()> {
        m.write_ram(addr, data)
            .map_err(|e| LinuxBootError::GuestMemory(e.to_string()))
    };
    write(machine, GDT_ADDR, &gdt_flat())?;
    write(machine, BOOT_PARAMS_ADDR, &zp)?;
    write(machine, CODE32_START, payload)?;
    let mut cmd = Vec::with_capacity(cmdline.len() + 1);
    cmd.extend_from_slice(cmdline.as_bytes());
    cmd.push(0);
    write(machine, CMDLINE_ADDR, &cmd)?;
    if let (Some(addr), Some(data)) = (initrd_addr, initrd) {
        write(machine, addr, data)?;
    }

    Ok(LoadedLinux {
        header,
        entry: LinuxEntry {
            rip: CODE32_START,
            rsp: STACK_TOP,
            boot_params: BOOT_PARAMS_ADDR,
            gdt_base: GDT_ADDR,
            gdt_limit: 23,
        },
        cmdline_addr: CMDLINE_ADDR,
        kernel_addr: CODE32_START,
        kernel_len: payload.len(),
        initrd_addr,
        e820,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_bzimage(payload: &[u8]) -> Vec<u8> {
        // setup_sects=4 -> setup_size=(4+1)*512=2560
        let setup_size = 5 * 512;
        let mut img = vec![0u8; setup_size];
        img[0x1F1] = 4;
        wr_u32(&mut img, 0x1F4, payload.len().div_ceil(16) as u32);
        img[0x202..0x206].copy_from_slice(b"HdrS");
        wr_u16(&mut img, 0x206, 0x0213);
        img[0x211] = 0x01; // LOADED_HIGH
        wr_u32(&mut img, 0x214, 0x100000);
        wr_u32(&mut img, 0x22C, 0x37FFFFFF);
        wr_u32(&mut img, 0x230, 0x200000);
        img.extend_from_slice(payload);
        img
    }

    #[test]
    fn parse_header_validates() {
        let img = synthetic_bzimage(b"PAYLOAD!");
        let h = parse_header(&img).unwrap();
        assert_eq!(h.protocol, 0x0213);
        assert_eq!(h.setup_size, 2560);
        assert_eq!(h.initrd_addr_max, 0x37FFFFFF);

        let mut bad = img.clone();
        bad[0x202] = b'X';
        assert!(matches!(
            parse_header(&bad),
            Err(LinuxBootError::BadMagic { .. })
        ));
        let mut old = img.clone();
        wr_u16(&mut old, 0x206, 0x0200);
        assert!(matches!(
            parse_header(&old),
            Err(LinuxBootError::ProtocolTooOld { .. })
        ));
        assert!(parse_header(&img[..100]).is_err());
    }

    #[test]
    fn e820_layout() {
        let ram = 128 * 1024 * 1024u64;
        let e = build_e820(ram);
        assert_eq!(e.len(), 3);
        assert_eq!((e[0].addr, e[0].size, e[0].ty), (0, 0x9FC00, E820_RAM));
        assert_eq!((e[1].addr, e[1].ty), (0x9FC00, E820_RESERVED));
        assert_eq!(
            (e[2].addr, e[2].size, e[2].ty),
            (0x100000, ram - 0x100000, E820_RAM)
        );
        // Small RAM: no upper entry.
        assert_eq!(build_e820(0x80000).len(), 2);
    }

    #[test]
    fn load_linux_places_everything() {
        let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let img = synthetic_bzimage(&payload);
        let initrd = vec![0xABu8; 100_000];
        let mut m = Machine::new(128 * 1024 * 1024);
        let loaded = load_linux(&mut m, &img, Some(&initrd), "console=ttyS0").unwrap();

        // Payload at code32_start.
        let mut first = [0u8; 4];
        m.read_ram(loaded.kernel_addr, &mut first).unwrap();
        assert_eq!(&first, &payload[..4]);
        // Setup magic preserved at boot_params+0x202.
        let mut magic = [0u8; 4];
        m.read_ram(BOOT_PARAMS_ADDR + 0x202, &mut magic).unwrap();
        assert_eq!(&magic, b"HdrS");
        // Patched fields.
        let mut b4 = [0u8; 4];
        m.read_ram(BOOT_PARAMS_ADDR + 0x214, &mut b4).unwrap();
        assert_eq!(u32::from_le_bytes(b4), CODE32_START as u32);
        m.read_ram(BOOT_PARAMS_ADDR + 0x228, &mut b4).unwrap();
        assert_eq!(u32::from_le_bytes(b4), CMDLINE_ADDR as u32);
        m.read_ram(BOOT_PARAMS_ADDR + 0x218, &mut b4).unwrap();
        let ia = u32::from_le_bytes(b4) as u64;
        assert_eq!(ia, loaded.initrd_addr.unwrap());
        m.read_ram(BOOT_PARAMS_ADDR + 0x21C, &mut b4).unwrap();
        assert_eq!(u32::from_le_bytes(b4), 100_000);
        // Initrd at top of RAM (initrd_max capped by RAM size), aligned.
        assert_eq!(ia % 4096, 0);
        let mut v = [0u8; 1];
        m.read_ram(ia, &mut v).unwrap();
        assert_eq!(v[0], 0xAB);
        // Sentinel cleared; loader type patched.
        m.read_ram(BOOT_PARAMS_ADDR + 0x1EF, &mut v).unwrap();
        assert_eq!(v[0], 0);
        m.read_ram(BOOT_PARAMS_ADDR + 0x210, &mut v).unwrap();
        assert_eq!(v[0], 0xB0);
        // Cmdline string.
        let mut s = [0u8; 14];
        m.read_ram(CMDLINE_ADDR, &mut s).unwrap();
        assert_eq!(&s, b"console=ttyS0\0");
        // E820 count + upper entry.
        m.read_ram(BOOT_PARAMS_ADDR + 0x1E8, &mut v).unwrap();
        assert_eq!(v[0], 3);
        let mut e2 = [0u8; 20];
        m.read_ram(BOOT_PARAMS_ADDR + 0x2D0 + 40, &mut e2).unwrap();
        assert_eq!(u64::from_le_bytes(e2[0..8].try_into().unwrap()), 0x100000);
        assert_eq!(u32::from_le_bytes(e2[16..20].try_into().unwrap()), E820_RAM);
        // Entry registers.
        assert_eq!(loaded.entry.rip, CODE32_START);
        assert_eq!(loaded.entry.boot_params, BOOT_PARAMS_ADDR);
    }

    #[test]
    fn load_linux_zeros_non_setup_header_boot_params() {
        let mut img = synthetic_bzimage(b"PAYLOAD!");
        // Simulate real-mode boot sector / setup code before 0x1F1.
        img[0x0C0..0x0D0].fill(0xAA);
        let mut m = Machine::new(64 * 1024 * 1024);
        load_linux(&mut m, &img, None, "console=ttyS0").unwrap();
        let mut ext_ramdisk_size = [0u8; 4];
        m.read_ram(BOOT_PARAMS_ADDR + 0x0C4, &mut ext_ramdisk_size)
            .unwrap();
        assert_eq!(u32::from_le_bytes(ext_ramdisk_size), 0);
        let mut ext_cmd_line_ptr = [0u8; 4];
        m.read_ram(BOOT_PARAMS_ADDR + 0x0C8, &mut ext_cmd_line_ptr)
            .unwrap();
        assert_eq!(u32::from_le_bytes(ext_cmd_line_ptr), 0);
    }
}
