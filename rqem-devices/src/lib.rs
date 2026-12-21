//! `rqem-devices` — PC chipset + VirtIO devices for RQEM's v0.1 `x86_64`
//! milestone.
//!
//! Models follow the QEMU references in `qemu-master`:
//! - UART: `hw/char/serial.c` (16550A register map), Rust analogue
//!   `rust/hw/char/pl011/` — but decoupled from C QOM/chardev FFI: output is
//!   any `Write`, input arrives over a shared queue the CLI feeds from a
//!   stdin thread (QEMU's chardev backend thread, minus the BQL).
//! - PIT: `hw/timer/i8254.c`; PIC: `hw/intc/i8259.c`; CMOS: `hw/rtc/mc146818rtc.c`;
//!   PS/2: `hw/input/ps2.c`; PCI host: `hw/pci-host/i440fx.c` (CF8/CFC).
//! - VirtIO: `hw/virtio/virtio.c` ring layout + `hw/virtio/virtio-blk.c`
//!   request format. The ring logic here is transport-independent; the
//!   PCI/MMIO transport registers land with `rqem-cli` wiring in v0.2.

pub mod ac97;
pub mod ahci;
pub mod cmos;
pub mod debugcon;
pub mod font8x16;
pub mod fw_cfg;
pub mod ioapic;
pub mod pci;
pub mod pic;
pub mod pit;
pub mod ps2;
pub mod serial;
pub mod tpm;
pub mod usb;
pub mod vga;
pub mod virtio;
pub mod virtio_ext;

pub use ac97::{Ac97BmBar, Ac97MixerPort, Ac97State, AudioSink, CpalSink, NullSink, SharedSink};
pub use ahci::{AhciPci, AhciPortConfig};
pub use cmos::CmosRtc;
pub use debugcon::DebugCon;
pub use fw_cfg::FwCfg;
pub use ioapic::IoApic;
pub use pci::{PciBus, PciHostBridge, PciMmioRouter, PcieRootComplex};
pub use pic::{Pic8259Pair, SharedPic};
pub use pit::{Pit8253, SpeakerGate};
pub use ps2::{Ps2Controller, Ps2Handle, Ps2State};
pub use serial::Serial16550;
pub use tpm::Tpm2Crb;
pub use usb::{UhciPci, UsbTabletState};
pub use vga::{
    Framebuffer, SharedVgaState, VgaDevice, VgaFbBar, VgaLegacyWindow, VgaRegBar, VgaState,
};
pub use virtio::{VirtioBlk, VirtioBlkPci, VirtioDevice, VirtioNetPci, VirtioQueue};
pub use virtio_ext::{Virtio9pPci, VirtioSerialChannel, VirtioSerialPci};

/// Default COM1 base port (also `COM2` would be 0x2F8 — only COM1 in v0.1).
pub const COM1_BASE: u16 = 0x3F8;
/// QEMU SeaBIOS debug port (`-debugcon` default, `CONFIG_DEBUG_PORT=0x402`
/// in the shipped `bios-256k.bin`).
pub const DEBUGCON_PORT: u16 = 0x402;
