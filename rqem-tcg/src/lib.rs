//! `rqem-tcg` — translation engine skeleton for RQEM.
//!
//! Architecture follows QEMU's TCG split (`qemu-master/tcg/tcg.c`,
//! `tcg-op.c`, `tcg-op-ldst.c`; frontend in `qemu-master/target/i386/tcg/`):
//! guest instruction → target-independent IR block → backend (interpreter
//! today, JIT emitter next). The IR here is deliberately small
//! (integer ops, load/store, branches, port I/O) — wide enough to execute
//! early boot code and to grow into a real JIT without changing shape.
//!
//! v0.1 honesty box:
//! - Translator covers a boot-oriented subset of x86-64 (see
//!   `translator.rs`); anything else returns `Unsupported` with the bytes.
//! - The JIT backend ([`jit::JitBackend`] impl `InterpreterJit`) executes
//!   the IR directly. A `dynasm-rs`/`cranelift` machine-code emitter is
//!   behind the same trait as future work — it is *not* silently faked.

pub mod interp;
pub mod ir;
pub mod jit;
pub mod translator;

pub use interp::{Interpreter, StepOutcome};
pub use ir::{IrBlock, IrOp, MemOperand, Reg};
pub use jit::{JitBackend, JitError, NullJit};
pub use translator::{translate_one, TranslateError};
