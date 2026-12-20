//! `rqem-core` — guest RAM, address-space routing, IRQ routing, vCPU state.
//!
//! Pure Rust, zero dependencies. Inspired by QEMU's `system/memory.c`,
//! `hw/intc/i8259.c` and the Rust models in `qemu-master/rust/hw/core`
//! (IRQ traits) and `qemu-master/rust/system/memory.rs`, but fully decoupled
//! from C FFI and from QEMU's Big QEMU Lock: all state is owned by
//! [`Machine`] and mutated only on the vCPU thread.

pub mod acpi;
pub mod bus;
pub mod error;
pub mod irq;
pub mod linux_boot;
pub mod machine;
pub mod memory;
pub mod vcpu;

pub use bus::{BusCtx, MmioDevice, PioDevice};
pub use error::{CoreError, CoreResult};
pub use irq::IrqRouter;
pub use linux_boot::{EntryPoint, LinuxEntry};
pub use machine::Machine;
pub use memory::GuestMemory;
pub use vcpu::{CpuRegs, Vcpu, VcpuState};
