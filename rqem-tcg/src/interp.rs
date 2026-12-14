//! IR interpreter — the v0.1 execution backend behind the JIT trait.
//!
//! Executes one translated instruction per step against a
//! [`rqem_core::Machine`], so PIO/MMIO go through exactly the same routing
//! as the WHPX backend. Flags: ZF/SF/CF are computed for ALU ops at full
//! register width (32-bit ops are zero-extended by the translator, which
//! preserves ZF for the boot-code patterns we support).

use crate::ir::{AluKind, IoPort, IrBlock, IrOp, MemOperand, Reg};
use crate::translator::{translate_one, TranslateError};
use rqem_core::vcpu::{CpuRegs, RAX, RSP};
use rqem_core::Machine;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    Advanced,
    Halted,
}

#[derive(Debug)]
pub enum InterpError {
    Translate(TranslateError),
    Memory(String),
}

impl fmt::Display for InterpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InterpError::Translate(e) => write!(f, "{e}"),
            InterpError::Memory(m) => write!(f, "memory error: {m}"),
        }
    }
}
impl std::error::Error for InterpError {}
impl From<TranslateError> for InterpError {
    fn from(e: TranslateError) -> Self {
        InterpError::Translate(e)
    }
}

pub type InterpResult<T> = Result<T, InterpError>;

#[derive(Debug)]
pub struct Interpreter {
    pub regs: CpuRegs,
    pub zf: bool,
    pub cf: bool,
}

impl Default for Interpreter {
    fn default() -> Self {
        Self {
            regs: CpuRegs::default(),
            zf: false,
            cf: false,
        }
    }
}

impl Interpreter {
    pub fn new_with_rip(linear_rip: u64) -> Self {
        let mut s = Self::default();
        s.regs.rip = linear_rip;
        s
    }

    fn get(&self, r: Reg) -> u64 {
        self.regs.gpr[r.0 as usize]
    }

    fn set(&mut self, r: Reg, v: u64) {
        self.regs.gpr[r.0 as usize] = v;
    }

    fn addr(&self, mem: &MemOperand) -> u64 {
        mem.effective(|r| self.get(r))
    }

    /// Run one guest instruction: translate at `rip`, execute the block.
    pub fn step(&mut self, machine: &mut Machine) -> InterpResult<StepOutcome> {
        let block = translate_one(&machine.memory, self.regs.rip)?;
        self.execute_block(&block, machine)
    }

    pub fn execute_block(
        &mut self,
        block: &IrBlock,
        machine: &mut Machine,
    ) -> InterpResult<StepOutcome> {
        // Default flow: fall through to the next instruction.
        self.regs.rip = block.next_gpa;
        for op in &block.ops {
            match self.execute_op(*op, block.next_gpa, machine)? {
                Some(outcome) => return Ok(outcome),
                None => {}
            }
        }
        Ok(StepOutcome::Advanced)
    }

    fn alu(&mut self, kind: AluKind, a: u64, b: u64) -> u64 {
        let (result, carry) = match kind {
            AluKind::Add => (a.wrapping_add(b), a.checked_add(b).is_none()),
            AluKind::Sub | AluKind::Cmp => (a.wrapping_sub(b), a < b),
            AluKind::And | AluKind::Test => (a & b, false),
            AluKind::Or => (a | b, false),
            AluKind::Xor => (a ^ b, false),
        };
        self.cf = carry;
        self.zf = result == 0;
        result
    }

    fn push(&mut self, machine: &mut Machine, value: u64) -> InterpResult<()> {
        let rsp = self.get(Reg::RSP).wrapping_sub(8);
        self.set(Reg::RSP, rsp);
        machine
            .mmio_write(rsp, 8, value)
            .then_some(())
            .ok_or_else(|| InterpError::Memory(format!("push to unmapped {rsp:#x}")))
    }

    fn pop(&mut self, machine: &mut Machine) -> InterpResult<u64> {
        let rsp = self.get(Reg::RSP);
        let v = machine.mmio_read(rsp, 8);
        self.set(Reg::RSP, rsp.wrapping_add(8));
        Ok(v)
    }

    fn execute_op(
        &mut self,
        op: IrOp,
        next_gpa: u64,
        machine: &mut Machine,
    ) -> InterpResult<Option<StepOutcome>> {
        match op {
            IrOp::Nop => {}
            IrOp::Halt => return Ok(Some(StepOutcome::Halted)),
            IrOp::MovImm { dst, imm } => self.set(dst, imm),
            IrOp::MovReg { dst, src } => {
                let v = self.get(src);
                self.set(dst, v);
            }
            IrOp::AluReg { kind, dst, src } => {
                let r = self.alu(kind, self.get(dst), self.get(src));
                if !matches!(kind, AluKind::Cmp | AluKind::Test) {
                    self.set(dst, r);
                }
            }
            IrOp::AluImm { kind, dst, imm } => {
                let r = self.alu(kind, self.get(dst), imm);
                if !matches!(kind, AluKind::Cmp | AluKind::Test) {
                    self.set(dst, r);
                }
            }
            IrOp::AluRegMem {
                kind,
                mem,
                src,
                size,
            } => {
                let addr = self.addr(&mem);
                let cur = machine.mmio_read(addr, size);
                let r = self.alu(kind, cur, self.get(src));
                if !matches!(kind, AluKind::Cmp | AluKind::Test) {
                    machine.mmio_write(addr, size, r);
                }
            }
            IrOp::AluMemReg {
                kind,
                dst,
                mem,
                size,
            } => {
                let addr = self.addr(&mem);
                let cur = machine.mmio_read(addr, size);
                let r = self.alu(kind, self.get(dst), cur);
                if !matches!(kind, AluKind::Cmp | AluKind::Test) {
                    self.set(dst, r);
                }
            }
            IrOp::AluImmMem {
                kind,
                mem,
                imm,
                size,
            } => {
                let addr = self.addr(&mem);
                let cur = machine.mmio_read(addr, size);
                let r = self.alu(kind, cur, imm);
                if !matches!(kind, AluKind::Cmp | AluKind::Test) {
                    machine.mmio_write(addr, size, r);
                }
            }
            IrOp::Load { dst, mem, size } => {
                let addr = self.addr(&mem);
                let v = machine.mmio_read(addr, size);
                self.set(dst, v);
            }
            IrOp::Store { mem, src, size } => {
                let addr = self.addr(&mem);
                machine.mmio_write(addr, size, self.get(src));
            }
            IrOp::StoreImm { mem, imm, size } => {
                let addr = self.addr(&mem);
                machine.mmio_write(addr, size, imm);
            }
            IrOp::Push { src } => {
                let v = self.get(src);
                self.push(machine, v)?;
            }
            IrOp::PushImm { imm } => self.push(machine, imm)?,
            IrOp::Pop { dst } => {
                let v = self.pop(machine)?;
                self.set(dst, v);
            }
            IrOp::Jump { target } => self.regs.rip = target,
            IrOp::JumpIfZero { target } => {
                if self.zf {
                    self.regs.rip = target;
                }
            }
            IrOp::JumpIfNotZero { target } => {
                if !self.zf {
                    self.regs.rip = target;
                }
            }
            IrOp::Call { target } => {
                self.push(machine, next_gpa)?;
                self.regs.rip = target;
            }
            IrOp::Ret => {
                let v = self.pop(machine)?;
                self.regs.rip = v;
            }
            IrOp::IoIn { dst, port, size } => {
                let p = self.port_number(port);
                let v = machine.pio_read(p, size);
                match size {
                    1 => self.set(dst, (self.get(dst) & !0xFF) | (v & 0xFF)),
                    2 => self.set(dst, (self.get(dst) & !0xFFFF) | (v & 0xFFFF)),
                    _ => self.set(dst, v & 0xFFFF_FFFF),
                }
            }
            IrOp::IoOut { port, src, size } => {
                let p = self.port_number(port);
                machine.pio_write(p, size, self.get(src));
            }
        }
        let _ = (RAX, RSP);
        Ok(None)
    }

    fn port_number(&self, port: IoPort) -> u16 {
        match port {
            IoPort::Immediate(p) => p,
            IoPort::Dx => (self.get(Reg::RDX) & 0xFFFF) as u16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::Machine;

    struct OutSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for OutSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn executes_mov_out_hlt_program() {
        // mov eax,'X' (B8 58 00 00 00) ; out 0x80,al (E6 80) ; hlt (F4)
        let mut machine = Machine::new(1024 * 1024);
        machine
            .write_ram(0x1000, &[0xB8, b'X', 0, 0, 0, 0xE6, 0x80, 0xF4])
            .unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = OutSink(captured.clone());
        machine.register_pio(
            0x80,
            1,
            Box::new(rqem_devices::DebugCon::new(Box::new(sink))),
        );
        let mut cpu = Interpreter::new_with_rip(0x1000);
        cpu.regs.set_rsp(0x90000);
        let mut outcome = StepOutcome::Advanced;
        for _ in 0..10 {
            outcome = cpu.step(&mut machine).unwrap();
            if outcome == StepOutcome::Halted {
                break;
            }
        }
        assert_eq!(outcome, StepOutcome::Halted);
        assert_eq!(captured.lock().unwrap().as_slice(), b"X");
    }
}
