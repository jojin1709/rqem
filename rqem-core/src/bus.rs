//! MMIO / PIO device traits — RQEM's replacement for QEMU's
//! `MemoryRegionOps` (see `qemu-master/system/memory.c`,
//! `qemu-master/include/exec/memory.h`).
//!
//! Unlike QEMU, handlers receive a [`BusCtx`] so a device can raise IRQs
//! (`ctx.irq.raise(0)` from the PIT tick) without a global lock. Every
//! handler runs on the vCPU thread; host-side producers (stdin thread,
//! disk workers) communicate through the devices' own channels/locks.

use crate::irq::IrqRouter;
use crate::memory::GuestMemory;

/// Context handed to device handlers during a bus transaction.
pub struct BusCtx<'a> {
    pub irq: &'a mut IrqRouter,
    /// Guest RAM, for DMA devices (VirtIO queues read descriptor tables /
    /// scatter-gather buffers through here during a doorbell write).
    pub mem: &'a mut GuestMemory,
}

/// A port-mapped I/O device (x86 `IN`/`OUT`). `size` is 1, 2 or 4 for PIO
/// (8-byte PIO does not exist on x86).
pub trait PioDevice: Send {
    fn pio_read(&mut self, _port: u16, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        0
    }
    fn pio_write(&mut self, _port: u16, _size: u8, _value: u64, _ctx: &mut BusCtx<'_>) {}
    /// Periodic callback driven by the vCPU loop (timers). Default: nothing.
    fn tick(&mut self, _ctx: &mut BusCtx<'_>) {}
}

/// A memory-mapped I/O device. `size` is 1, 2, 4 or 8 bytes.
pub trait MmioDevice: Send {
    fn mmio_read(&mut self, _gpa: u64, _size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        0
    }
    fn mmio_write(&mut self, _gpa: u64, _size: u8, _value: u64, _ctx: &mut BusCtx<'_>) {}
    fn tick(&mut self, _ctx: &mut BusCtx<'_>) {}
}
