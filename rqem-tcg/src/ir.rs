//! Target-independent IR, modelled on QEMU TCG ops
//! (`tcg-op.c`: mov/add/sub/and/or/xor, `tcg-op-ldst.c`: load/store).

/// Architectural register (index order matches `rqem_core::vcpu`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reg(pub u8);

impl Reg {
    pub const RAX: Reg = Reg(0);
    pub const RCX: Reg = Reg(1);
    pub const RDX: Reg = Reg(2);
    pub const RBX: Reg = Reg(3);
    pub const RSP: Reg = Reg(4);
    pub const RBP: Reg = Reg(5);
    pub const RSI: Reg = Reg(6);
    pub const RDI: Reg = Reg(7);
}

/// Memory operand: `disp + base + index*scale`, all at guest-linear level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemOperand {
    pub base: Option<Reg>,
    pub index: Option<Reg>,
    pub scale: u8, // 1, 2, 4, 8
    pub disp: i64,
}

impl MemOperand {
    pub fn absolute(addr: u64) -> Self {
        Self {
            base: None,
            index: None,
            scale: 1,
            disp: addr as i64,
        }
    }

    pub fn effective(&self, get: impl Fn(Reg) -> u64) -> u64 {
        let mut v = self.disp as u64;
        if let Some(b) = self.base {
            v = v.wrapping_add(get(b));
        }
        if let Some(i) = self.index {
            v = v.wrapping_add(get(i).wrapping_mul(self.scale as u64));
        }
        v
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrOp {
    Nop,
    Halt,
    /// `dst = imm` (already size-truncated by the translator).
    MovImm {
        dst: Reg,
        imm: u64,
    },
    MovReg {
        dst: Reg,
        src: Reg,
    },
    /// ALU reg op: `dst = dst <op> src`.
    AluReg {
        kind: AluKind,
        dst: Reg,
        src: Reg,
    },
    /// `dst = dst <op> imm`.
    AluImm {
        kind: AluKind,
        dst: Reg,
        imm: u64,
    },
    /// `mem = mem <op> src` (used by `cmp mem, reg` etc.; Cmp/Test don't write back).
    AluRegMem {
        kind: AluKind,
        mem: MemOperand,
        src: Reg,
        size: u8,
    },
    /// `dst = dst <op> mem`.
    AluMemReg {
        kind: AluKind,
        dst: Reg,
        mem: MemOperand,
        size: u8,
    },
    /// `mem = mem <op> imm`.
    AluImmMem {
        kind: AluKind,
        mem: MemOperand,
        imm: u64,
        size: u8,
    },
    Load {
        dst: Reg,
        mem: MemOperand,
        size: u8,
    },
    Store {
        mem: MemOperand,
        src: Reg,
        size: u8,
    },
    StoreImm {
        mem: MemOperand,
        imm: u64,
        size: u8,
    },
    Push {
        src: Reg,
    },
    PushImm {
        imm: u64,
    },
    Pop {
        dst: Reg,
    },
    Jump {
        target: u64,
    },
    JumpIfZero {
        target: u64,
    },
    JumpIfNotZero {
        target: u64,
    },
    Call {
        target: u64,
    },
    Ret,
    /// `IN AL, imm8|DX` — size 1 in v0.1.
    IoIn {
        dst: Reg,
        port: IoPort,
        size: u8,
    },
    /// `OUT port, AL`.
    IoOut {
        port: IoPort,
        src: Reg,
        size: u8,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AluKind {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Cmp,  // sets flags (subtraction), discards result
    Test, // sets flags (and), discards result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoPort {
    Immediate(u16),
    Dx,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrBlock {
    /// Linear guest address this block was translated from.
    pub start_gpa: u64,
    pub ops: Vec<IrOp>,
    /// Guest address after the (single, in v0.1) source instruction.
    pub next_gpa: u64,
}
