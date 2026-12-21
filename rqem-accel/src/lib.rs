//! `rqem-accel` — execution backends for RQEM.
//!
//! One trait ([`HypervisorBackend`]), two v0.1 implementations:
//! - `WhpxBackend` (Windows): hardware acceleration through the Windows
//!   Hypervisor Platform (`WinHvPlatform.dll` via the `windows` crate),
//!   modelled on QEMU's `target/i386/whpx/whpx-all.c` split — but I/O and
//!   MMIO instruction emulation is delegated to Microsoft's
//!   `WHvEmulatorTryIoEmulation`/`WHvEmulatorTryMmioEmulation` instead of
//!   QEMU's built-in x86 emulator (`target/i386/emulate/`).
//! - `InterpreterBackend`: the `rqem-tcg` IR interpreter. Always available;
//!   used for `--accel tcg` and as the automatic fallback when WHPX is
//!   unavailable. Its instruction subset is intentionally small (see
//!   `rqem-tcg::translator`), so it is a correctness fallback, not a full
//!   BIOS boot path yet.
//!
//! Future backends (Linux KVM, macOS HVF) implement the same trait; nothing
//! in `rqem-core`/`rqem-devices` knows which backend is running.

// All `unsafe` is isolated in `whpx.rs` (the WHPX FFI boundary); the rest of
// this crate (trait, interpreter fallback) is safe Rust.
#![allow(unsafe_code)]

use rqem_core::linux_boot::EntryPoint;
use rqem_core::Machine;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(target_os = "windows")]
pub mod whpx;

#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Backend-specific cap: WHPX VM-exit count, interpreter instruction
    /// count. `None` = unbounded (until HLT/error/stop flag).
    pub max_exits: Option<u64>,
    pub stop: Arc<AtomicBool>,
    pub verbose: bool,
    /// Where the vCPU starts: BIOS reset vector or direct Linux entry.
    pub entry: EntryPoint,
    /// CPU execution cap percentage (`1..=100`, default `100` = unthrottled).
    pub cpu_cap_pct: u8,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            max_exits: None,
            stop: Arc::new(AtomicBool::new(false)),
            verbose: false,
            entry: EntryPoint::BiosReset,
            cpu_cap_pct: 100,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct RunStats {
    pub exits: u64,
    pub io_exits: u64,
    pub mmio_exits: u64,
    pub cpuid_exits: u64,
    pub msr_exits: u64,
    /// Interpreter only: executed guest instructions.
    pub instructions: u64,
    pub end_reason: String,
}

pub trait HypervisorBackend: Send {
    fn name(&self) -> &str;
    /// Cheap capability check (e.g. WHPX partition creation probe).
    fn probe(&self) -> Result<bool, String>;
    /// OS handle other threads can use to cancel a blocked run (WHPX
    /// partition handle; 0 = not applicable).
    fn cancel_handle(&self) -> u64 {
        0
    }
    fn run(&mut self, machine: &mut Machine, opts: &RunOptions) -> Result<RunStats, String>;
}

/// Probe WHPX availability without keeping a partition. Returns
/// `(available, diagnostic)`.
pub fn whpx_available() -> (bool, String) {
    #[cfg(target_os = "windows")]
    {
        whpx::probe()
    }
    #[cfg(not(target_os = "windows"))]
    {
        (false, "WHPX is Windows-only".to_string())
    }
}

/// Software fallback: execute via the `rqem-tcg` interpreter.
pub struct InterpreterBackend;

impl HypervisorBackend for InterpreterBackend {
    fn name(&self) -> &str {
        "tcg-interpreter"
    }

    fn probe(&self) -> Result<bool, String> {
        Ok(true)
    }

    fn run(&mut self, machine: &mut Machine, opts: &RunOptions) -> Result<RunStats, String> {
        use rqem_tcg::interp::{Interpreter, StepOutcome};
        let mut cpu = match opts.entry {
            EntryPoint::BiosReset => {
                let mut c = Interpreter::new_with_rip(rqem_core::vcpu::RESET_VECTOR_LINEAR);
                c.regs.set_rsp(0x9_0000);
                c
            }
            EntryPoint::Linux(e) => {
                let mut c = Interpreter::new_with_rip(e.rip);
                c.regs.set_rsp(e.rsp);
                c.regs.gpr[rqem_core::vcpu::RSI] = e.boot_params;
                c
            }
        };
        let mut stats = RunStats::default();
        loop {
            if opts.stop.load(Ordering::Relaxed) {
                stats.end_reason = "stopped by request".into();
                return Ok(stats);
            }
            if let Some(max) = opts.max_exits {
                if stats.instructions >= max {
                    stats.end_reason = format!("instruction limit ({max}) reached");
                    return Ok(stats);
                }
            }
            if stats.instructions % 1024 == 0 {
                machine.tick_devices();
            }
            match cpu.step(machine) {
                Ok(StepOutcome::Advanced) => {
                    stats.instructions += 1;
                }
                Ok(StepOutcome::Halted) => {
                    stats.instructions += 1;
                    stats.end_reason = "guest executed HLT".into();
                    return Ok(stats);
                }
                Err(e) => {
                    return Err(format!(
                        "interpreter stopped at linear RIP {:#x} after {} instructions: {e}",
                        cpu.regs.rip, stats.instructions
                    ));
                }
            }
        }
    }
}

/// Backend selectable by CLI name (`auto` handled by the caller).
pub fn create_backend(kind: &str) -> Result<Box<dyn HypervisorBackend>, String> {
    create_backend_with_cpus(kind, 1)
}

/// Backend selectable by CLI name with explicit vCPU count (`1..=16`).
pub fn create_backend_with_cpus(
    kind: &str,
    cpu_count: u8,
) -> Result<Box<dyn HypervisorBackend>, String> {
    match kind {
        "tcg" | "interp" | "interpreter" => Ok(Box::new(InterpreterBackend)),
        "whpx" => {
            #[cfg(target_os = "windows")]
            {
                Ok(Box::new(whpx::WhpxBackend::new_with_cpus(cpu_count)?))
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = cpu_count;
                Err("WHPX backend is only available on Windows".into())
            }
        }
        other => Err(format!(
            "unknown accel backend '{other}' (expected auto, whpx or tcg)"
        )),
    }
}
