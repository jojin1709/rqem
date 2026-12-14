//! JIT backend trait.
//!
//! The interpreter in `interp.rs` is the v0.1 implementation; a machine-code
//! emitter (`dynasm-rs` for hand-written x86-64 emission, or `cranelift` for
//! SSA lowering) plugs in behind this same trait without touching callers.
//! [`NullJit`] exists so tests/callers can assert the "no JIT" path fails
//! loudly instead of silently interpreting.

use crate::interp::{InterpError, Interpreter, StepOutcome};
use crate::ir::IrBlock;
use rqem_core::Machine;
use std::fmt;

#[derive(Debug)]
pub enum JitError {
    Interpret(InterpError),
    UnsupportedMachineCode(&'static str),
}

impl fmt::Display for JitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JitError::Interpret(e) => write!(f, "{e}"),
            JitError::UnsupportedMachineCode(w) => {
                write!(f, "no machine-code JIT backend enabled: {w}")
            }
        }
    }
}
impl std::error::Error for JitError {}
impl From<InterpError> for JitError {
    fn from(e: InterpError) -> Self {
        JitError::Interpret(e)
    }
}

pub trait JitBackend: Send {
    fn name(&self) -> &str;
    fn run_block(
        &mut self,
        block: &IrBlock,
        machine: &mut Machine,
        state: &mut Interpreter,
    ) -> Result<StepOutcome, JitError>;
}

/// The interpreter *is* a JitBackend for v0.1 purposes.
impl JitBackend for Interpreter {
    fn name(&self) -> &str {
        "rqem-tcg-interpreter"
    }

    fn run_block(
        &mut self,
        block: &IrBlock,
        machine: &mut Machine,
        state: &mut Interpreter,
    ) -> Result<StepOutcome, JitError> {
        // Self-state execution: caller passes the same interpreter as state.
        let _ = state;
        Ok(self.execute_block(block, machine)?)
    }
}

/// Placeholder proving the trait boundary: always refuses, with reason.
pub struct NullJit;

impl JitBackend for NullJit {
    fn name(&self) -> &str {
        "null-jit"
    }

    fn run_block(
        &mut self,
        _block: &IrBlock,
        _machine: &mut Machine,
        _state: &mut Interpreter,
    ) -> Result<StepOutcome, JitError> {
        Err(JitError::UnsupportedMachineCode(
            "dynasm/cranelift emitter is future work; use --accel tcg for the interpreter",
        ))
    }
}
