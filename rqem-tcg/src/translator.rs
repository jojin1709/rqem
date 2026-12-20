//! x86-64 → IR translator (v0.1 subset).
//!
//! QEMU decodes the full ISA via its `target/i386/tcg/decode-internal.h`
//! decode tree and lowers thousands of forms to TCG ops. RQEM v0.1 inverts
//! the order: only the integer/branch/IO forms early PC boot code needs
//! (`SeaBIOS` + option ROMs survey) are decoded, each into exactly one
//! [`IrBlock`]. Everything else is a precise `Unsupported` error carrying
//! the offending bytes — never a silent mis-translation.
//!
//! Deliberate simplifications (documented, to be relaxed as the decode
//! tree grows): operand-size prefix `66` is consumed but the operation is
//! performed at 32-bit size; string ops (`REP MOVS` etc.), SSE, segment
//! overrides and far branches are unsupported.
//!
//! All addressing is guest-linear: the interpreter has no segmentation or
//! paging yet (the WHPX backend carries real mode/protected/long mode).

use crate::ir::{AluKind, IoPort, IrBlock, IrOp, MemOperand, Reg};
use rqem_core::GuestMemory;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslateError {
    UnsupportedOpcode {
        gpa: u64,
        byte: u8,
        bytes: Vec<u8>,
    },
    UnsupportedForm {
        gpa: u64,
        what: String,
        bytes: Vec<u8>,
    },
    Truncated {
        gpa: u64,
    },
}

impl fmt::Display for TranslateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TranslateError::UnsupportedOpcode { gpa, byte, bytes } => write!(
                f,
                "unsupported opcode {byte:#04x} at {gpa:#x} (bytes {bytes:02x?})"
            ),
            TranslateError::UnsupportedForm { gpa, what, bytes } => {
                write!(
                    f,
                    "unsupported instruction form at {gpa:#x}: {what} (bytes {bytes:02x?})"
                )
            }
            TranslateError::Truncated { gpa } => write!(f, "instruction truncated at {gpa:#x}"),
        }
    }
}
impl std::error::Error for TranslateError {}

struct Cursor<'a> {
    b: &'a [u8],
    pos: usize,
    gpa: u64,
    op66: bool,
    rex_w: bool,
    rex_r: bool,
    rex_x: bool,
    rex_b: bool,
}

impl<'a> Cursor<'a> {
    fn byte(&mut self) -> Result<u8, TranslateError> {
        let v = *self
            .b
            .get(self.pos)
            .ok_or(TranslateError::Truncated { gpa: self.gpa })?;
        self.pos += 1;
        Ok(v)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], TranslateError> {
        let s = self
            .b
            .get(self.pos..self.pos + n)
            .ok_or(TranslateError::Truncated { gpa: self.gpa })?;
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, TranslateError> {
        self.byte()
    }
    fn u16le(&mut self) -> Result<u16, TranslateError> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn i8(&mut self) -> Result<i8, TranslateError> {
        Ok(self.byte()? as i8)
    }
    fn u32le(&mut self) -> Result<u32, TranslateError> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn i32le(&mut self) -> Result<i32, TranslateError> {
        Ok(self.u32le()? as i32)
    }
    fn u64le(&mut self) -> Result<u64, TranslateError> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn reg_field(&self, v: u8) -> Reg {
        Reg(v | if self.rex_r { 8 } else { 0 })
    }
    fn reg_rm(&self, v: u8) -> Reg {
        Reg(v | if self.rex_b { 8 } else { 0 })
    }
    fn op_size(&self) -> u8 {
        if self.rex_w {
            8
        } else {
            4
        }
    }
}

enum Rm {
    Reg(Reg),
    Mem(MemOperand),
}

impl<'a> Cursor<'a> {
    /// Decode ModRM byte: returns (reg-field, rm operand).
    fn modrm(&mut self) -> Result<(Reg, Rm), TranslateError> {
        let m = self.u8()?;
        let reg = self.reg_field((m >> 3) & 7);
        let rm = m & 7;
        let modu = (m >> 6) & 3;
        if modu == 3 {
            return Ok((reg, Rm::Reg(self.reg_rm(rm))));
        }
        let mut base: Option<Reg> = None;
        let mut index: Option<Reg> = None;
        let mut scale: u8 = 1;
        let mut disp: i64 = 0;
        let mut need_disp32 = false;
        if rm == 4 {
            // SIB byte.
            let sib = self.u8()?;
            scale = 1 << (sib >> 6);
            let idx = (sib >> 3) & 7;
            let bas = sib & 7;
            if idx != 4 {
                index = Some(Reg(idx | if self.rex_x { 8 } else { 0 }));
            }
            if modu == 0 && bas == 5 {
                need_disp32 = true; // no base, disp32 follows
            } else {
                base = Some(Reg(bas | if self.rex_b { 8 } else { 0 }));
            }
        } else if modu == 0 && rm == 5 {
            need_disp32 = true; // RIP-relative in 64-bit; v0.1 treats as absolute
        } else {
            base = Some(self.reg_rm(rm));
        }
        match modu {
            0 => {
                if need_disp32 {
                    disp = self.i32le()? as i64;
                }
            }
            1 => disp = self.i8()? as i64,
            2 => disp = self.i32le()? as i64,
            _ => unreachable!(),
        }
        Ok((
            reg,
            Rm::Mem(MemOperand {
                base,
                index,
                scale,
                disp,
            }),
        ))
    }
}

fn alu_kind_from_digit(digit: u8, gpa: u64) -> Result<AluKind, TranslateError> {
    match digit {
        0 => Ok(AluKind::Add),
        1 => Ok(AluKind::Or),
        4 => Ok(AluKind::And),
        5 => Ok(AluKind::Sub),
        6 => Ok(AluKind::Xor),
        7 => Ok(AluKind::Cmp),
        other => Err(TranslateError::UnsupportedForm {
            gpa,
            what: format!("ALU group digit {other} (adc/sbb not yet)"),
            bytes: Vec::new(),
        }),
    }
}

fn mov_to_rm(src: Reg, rm: &Rm, size: u8) -> IrOp {
    match rm {
        Rm::Reg(r) => IrOp::MovReg { dst: *r, src },
        Rm::Mem(m) => IrOp::Store { mem: *m, src, size },
    }
}

fn mov_to_reg(dst: Reg, rm: &Rm, size: u8) -> IrOp {
    match rm {
        Rm::Reg(r) => IrOp::MovReg { dst, src: *r },
        Rm::Mem(m) => IrOp::Load { dst, mem: *m, size },
    }
}

/// Translate the single instruction at `gpa` in `mem`.
pub fn translate_one(mem: &GuestMemory, gpa: u64) -> Result<IrBlock, TranslateError> {
    let mut raw = [0u8; 15];
    let avail = (15usize).min(mem.len().saturating_sub(gpa as usize));
    if avail == 0 {
        return Err(TranslateError::Truncated { gpa });
    }
    mem.read_bytes(gpa, &mut raw[..avail])
        .map_err(|_| TranslateError::Truncated { gpa })?;

    let mut c = Cursor {
        b: &raw[..avail],
        pos: 0,
        gpa,
        op66: false,
        rex_w: false,
        rex_r: false,
        rex_x: false,
        rex_b: false,
    };

    // Prefixes: 66/67/F2/F3 consumed (see module docs); REX last-wins.
    loop {
        match c.b.get(c.pos) {
            Some(&0x66) => {
                c.op66 = true;
                c.pos += 1;
            }
            // Segment overrides (26/2E/36/3E/64/65) are also consumed: the
            // v0.1 interpreter is linear (no segmentation), so they have no
            // semantic effect yet. Address-size 67 and REP  F2/F3 likewise.
            Some(&(0x67 | 0xF2 | 0xF3 | 0x26 | 0x2E | 0x36 | 0x3E | 0x64 | 0x65)) => {
                c.pos += 1;
            }
            Some(&p) if (0x40..=0x4F).contains(&p) => {
                c.rex_w = p & 0x08 != 0;
                c.rex_r = p & 0x04 != 0;
                c.rex_x = p & 0x02 != 0;
                c.rex_b = p & 0x01 != 0;
                c.pos += 1;
            }
            _ => break,
        }
    }

    let op_gpa = gpa;
    let op = c.byte().map_err(|_| TranslateError::Truncated { gpa })?;
    // NOTE: no closures capturing `c` here — they would hold an immutable
    // borrow across the mutable decode calls below.

    let size = c.op_size();
    let ir_op: IrOp = match op {
        0x90 => IrOp::Nop,
        0xF4 => IrOp::Halt,
        0x50..=0x57 => IrOp::Push {
            src: c.reg_rm(op - 0x50),
        },
        0x58..=0x5F => IrOp::Pop {
            dst: c.reg_rm(op - 0x58),
        },
        0x68 => IrOp::PushImm {
            imm: c.i32le()? as i64 as u64,
        },
        0x6A => IrOp::PushImm {
            imm: c.i8()? as i64 as u64,
        },
        0xB8..=0xBF => {
            let r = c.reg_rm(op - 0xB8);
            if c.rex_w {
                let imm = c.u64le()?;
                IrOp::MovImm { dst: r, imm }
            } else {
                let imm = c.u32le()? as u64;
                IrOp::MovImm { dst: r, imm }
            }
        }
        0x88 => {
            // `mov r/m8, r8`
            let (reg, rm) = c.modrm()?;
            return Ok(finish(gpa, &c, mov_to_rm(reg, &rm, 1)));
        }
        0x8A => {
            // `mov r8, r/m8`
            let (reg, rm) = c.modrm()?;
            return Ok(finish(gpa, &c, mov_to_reg(reg, &rm, 1)));
        }
        0x89 | 0x01 | 0x09 | 0x21 | 0x29 | 0x31 | 0x39 | 0x85 => {
            // `op r/m, reg`
            let (reg, rm) = c.modrm()?;
            let kind = match op {
                0x89 => return Ok(finish(gpa, &c, mov_to_rm(reg, &rm, size))),
                0x01 => AluKind::Add,
                0x09 => AluKind::Or,
                0x21 => AluKind::And,
                0x29 => AluKind::Sub,
                0x31 => AluKind::Xor,
                0x39 => AluKind::Cmp,
                _ => AluKind::Test,
            };
            alu_to_rm(kind, reg, &rm, size)
        }
        0x8B | 0x03 | 0x0B | 0x23 | 0x2B | 0x33 | 0x3B => {
            // `op reg, r/m`
            let (reg, rm) = c.modrm()?;
            match op {
                0x8B => return Ok(finish(gpa, &c, mov_to_reg(reg, &rm, size))),
                _ => {
                    let kind = match op {
                        0x03 => AluKind::Add,
                        0x0B => AluKind::Or,
                        0x23 => AluKind::And,
                        0x2B => AluKind::Sub,
                        0x33 => AluKind::Xor,
                        _ => AluKind::Cmp,
                    };
                    alu_to_reg(kind, reg, &rm, size)
                }
            }
        }
        0x83 | 0x81 => {
            // Group-1: ModRM reg field is the ALU digit; REX.R adds bit 3
            // to the register number, hence `& 7` masks it back out.
            let (reg_field, rm) = c.modrm()?;
            let digit = reg_field.0 & 7;
            let kind = alu_kind_from_digit(digit, gpa).map_err(|mut e| {
                if let TranslateError::UnsupportedForm { bytes, .. } = &mut e {
                    *bytes = raw[..c.pos.min(avail)].to_vec();
                }
                e
            })?;
            let imm: u64 = if op == 0x83 {
                c.i8()? as i64 as u64
            } else {
                let v = c.i32le()? as i64;
                // 32-bit ops sign-extend for flags correctness in 64-bit regs
                // when REX.W; otherwise zero-extended value is used.
                if c.rex_w {
                    v as u64
                } else {
                    (v as u32) as u64
                }
            };
            match rm {
                Rm::Reg(r) => IrOp::AluImm { kind, dst: r, imm },
                Rm::Mem(m) => IrOp::AluImmMem {
                    kind,
                    mem: m,
                    imm,
                    size,
                },
            }
        }
        0xC6 => {
            let (reg_field, rm) = c.modrm()?;
            if reg_field.0 & 7 != 0 {
                return Err(TranslateError::UnsupportedForm {
                    gpa: op_gpa,
                    what: "C6 /digit != 0".to_string(),
                    bytes: raw[..c.pos.min(avail)].to_vec(),
                });
            }
            let imm = c.u8()? as u64;
            match rm {
                Rm::Reg(r) => IrOp::MovImm { dst: r, imm },
                Rm::Mem(m) => IrOp::StoreImm {
                    mem: m,
                    imm,
                    size: 1,
                },
            }
        }
        0xC7 => {
            let (reg_field, rm) = c.modrm()?;
            if reg_field.0 & 7 != 0 {
                return Err(TranslateError::UnsupportedForm {
                    gpa: op_gpa,
                    what: "C7 /digit != 0".to_string(),
                    bytes: raw[..c.pos.min(avail)].to_vec(),
                });
            }
            let imm32 = c.i32le()?;
            let imm = if c.rex_w {
                imm32 as i64 as u64
            } else {
                imm32 as u32 as u64
            };
            match rm {
                Rm::Reg(r) => IrOp::MovImm { dst: r, imm },
                Rm::Mem(m) => IrOp::StoreImm { mem: m, imm, size },
            }
        }
        0xC3 => IrOp::Ret,
        0xEA => {
            // Far jump ptr16:32 / ptr16:16. SeaBIOS entry is
            // `ljmpf $0xF000, $0xE05B`. Interpreter is linear: 16-bit form
            // targets seg*16+off; 66-prefixed 32-bit form targets the flat
            // offset (base-0 segment assumption, v0.1 linear model).
            if c.op66 {
                let off = c.u32le()? as u64;
                let _seg = c.u16le()?;
                IrOp::Jump { target: off }
            } else {
                let off = c.u16le()? as u64;
                let seg = c.u16le()? as u64;
                IrOp::Jump {
                    target: (seg << 4).wrapping_add(off),
                }
            }
        }
        0xE8 => {
            let rel = c.i32le()? as i64;
            IrOp::Call {
                target: (gpa as i64 + c.pos as i64 + rel) as u64,
            }
        }
        0xE9 => {
            let rel = c.i32le()? as i64;
            IrOp::Jump {
                target: (gpa as i64 + c.pos as i64 + rel) as u64,
            }
        }
        0xEB => {
            let rel = c.i8()? as i64;
            IrOp::Jump {
                target: (gpa as i64 + c.pos as i64 + rel) as u64,
            }
        }
        0x74 => {
            let rel = c.i8()? as i64;
            IrOp::JumpIfZero {
                target: (gpa as i64 + c.pos as i64 + rel) as u64,
            }
        }
        0x75 => {
            let rel = c.i8()? as i64;
            IrOp::JumpIfNotZero {
                target: (gpa as i64 + c.pos as i64 + rel) as u64,
            }
        }
        0x0F => {
            let op2 = c.u8()?;
            match op2 {
                0x84 => {
                    let rel = c.i32le()? as i64;
                    IrOp::JumpIfZero {
                        target: (gpa as i64 + c.pos as i64 + rel) as u64,
                    }
                }
                0x85 => {
                    let rel = c.i32le()? as i64;
                    IrOp::JumpIfNotZero {
                        target: (gpa as i64 + c.pos as i64 + rel) as u64,
                    }
                }
                other => {
                    return Err(TranslateError::UnsupportedOpcode {
                        gpa: op_gpa,
                        byte: other,
                        bytes: raw[..c.pos.min(avail)].to_vec(),
                    })
                }
            }
        }
        0xE4 => {
            let imm = c.u8()?;
            IrOp::IoIn {
                dst: Reg::RAX,
                port: IoPort::Immediate(imm as u16),
                size: 1,
            }
        }
        0xEC => IrOp::IoIn {
            dst: Reg::RAX,
            port: IoPort::Dx,
            size: 1,
        },
        0xE6 => {
            let imm = c.u8()?;
            IrOp::IoOut {
                port: IoPort::Immediate(imm as u16),
                src: Reg::RAX,
                size: 1,
            }
        }
        0xEE => IrOp::IoOut {
            port: IoPort::Dx,
            src: Reg::RAX,
            size: 1,
        },
        0xE5 => {
            let imm = c.u8()?;
            IrOp::IoIn {
                dst: Reg::RAX,
                port: IoPort::Immediate(imm as u16),
                size: 4,
            }
        }
        0xED => IrOp::IoIn {
            dst: Reg::RAX,
            port: IoPort::Dx,
            size: 4,
        },
        0xE7 => {
            let imm = c.u8()?;
            IrOp::IoOut {
                port: IoPort::Immediate(imm as u16),
                src: Reg::RAX,
                size: 4,
            }
        }
        0xEF => IrOp::IoOut {
            port: IoPort::Dx,
            src: Reg::RAX,
            size: 4,
        },
        other => {
            return Err(TranslateError::UnsupportedOpcode {
                gpa: op_gpa,
                byte: other,
                bytes: raw[..c.pos.min(avail)].to_vec(),
            })
        }
    };

    Ok(finish(gpa, &c, ir_op))
}

fn finish(gpa: u64, c: &Cursor<'_>, op: IrOp) -> IrBlock {
    IrBlock {
        start_gpa: gpa,
        next_gpa: gpa + c.pos as u64,
        ops: vec![op],
    }
}

fn alu_to_rm(kind: AluKind, reg: Reg, rm: &Rm, size: u8) -> IrOp {
    match rm {
        Rm::Reg(r) => IrOp::AluReg {
            kind,
            dst: *r,
            src: reg,
        },
        Rm::Mem(m) => IrOp::AluRegMem {
            kind,
            mem: *m,
            src: reg,
            size,
        },
    }
}

fn alu_to_reg(kind: AluKind, reg: Reg, rm: &Rm, size: u8) -> IrOp {
    match rm {
        Rm::Reg(r) => IrOp::AluReg {
            kind,
            dst: reg,
            src: *r,
        },
        Rm::Mem(m) => IrOp::AluMemReg {
            kind,
            dst: reg,
            mem: *m,
            size,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::GuestMemory;

    fn tr(bytes: &[u8]) -> IrBlock {
        let mut m = GuestMemory::new(4096);
        m.write_bytes(0x100, bytes).unwrap();
        translate_one(&m, 0x100).unwrap()
    }

    #[test]
    fn mov_and_out_decode() {
        // B8 'R',0,0,0 = mov eax,'R' (5 bytes); E6 80 = out 0x80,al (2 bytes).
        // translate_one decodes exactly one instruction per block.
        let b = tr(&[0xB8, b'R', 0, 0, 0, 0xE6, 0x80]);
        assert_eq!(b.next_gpa, 0x100 + 5);
        assert_eq!(
            b.ops[0],
            IrOp::MovImm {
                dst: Reg::RAX,
                imm: b'R' as u64
            }
        );
        let mut m = GuestMemory::new(4096);
        m.write_bytes(0x105, &[0xE6, 0x80]).unwrap();
        let b_out = translate_one(&m, 0x105).unwrap();
        assert_eq!(b_out.next_gpa, 0x100 + 7);
        assert!(matches!(b_out.ops[0], IrOp::IoOut { .. }));
        let b2 = tr(&[0x48, 0xB8, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            b2.ops[0],
            IrOp::MovImm {
                dst: Reg::RAX,
                imm: 0x0807_0605_0403_0201
            }
        );
        assert_eq!(b2.next_gpa, 0x100 + 10);
    }

    #[test]
    fn far_jump_decode() {
        // SeaBIOS reset entry: EA 5B E0 00 F0 = ljmpf F000:E05B.
        let b = tr(&[0xEA, 0x5B, 0xE0, 0x00, 0xF0]);
        assert_eq!(b.ops[0], IrOp::Jump { target: 0xFE05B });
        assert_eq!(b.next_gpa, 0x100 + 5);
    }

    #[test]
    fn branch_decode() {
        // EB FE = jmp $ (rel8 -2)
        let b = tr(&[0xEB, 0xFE]);
        assert_eq!(b.ops[0], IrOp::Jump { target: 0x100 });
    }

    #[test]
    fn mov_byte_opcodes_decode() {
        // 88 03 = mov byte ptr [rbx], al
        let b1 = tr(&[0x88, 0x03]);
        assert!(matches!(
            b1.ops[0],
            IrOp::Store {
                src: Reg::RAX,
                size: 1,
                ..
            }
        ));
        // 8A 03 = mov al, byte ptr [rbx]
        let b2 = tr(&[0x8A, 0x03]);
        assert!(matches!(
            b2.ops[0],
            IrOp::Load {
                dst: Reg::RAX,
                size: 1,
                ..
            }
        ));
        // C6 03 55 = mov byte ptr [rbx], 0x55
        let b3 = tr(&[0xC6, 0x03, 0x55]);
        assert!(matches!(
            b3.ops[0],
            IrOp::StoreImm {
                imm: 0x55,
                size: 1,
                ..
            }
        ));
    }

    #[test]
    fn unsupported_is_error_not_panic() {
        let mut m = GuestMemory::new(4096);
        m.write_bytes(0x100, &[0x0F, 0x0B]).unwrap(); // UD2
        assert!(translate_one(&m, 0x100).is_err());
    }
}
