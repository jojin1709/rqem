//! Intel PIIX3 UHCI USB 1.1 controller (`8086:7020`) + USB HID Absolute Tablet.
//!
//! Provides a 2-port UHCI root hub at I/O BAR4 (`0xD000..0xD020`, IRQ 11) with
//! an attached QEMU-compatible USB Tablet (`0627:0001`) on Port 1 so guest OSes
//! get 1:1 absolute cursor positioning without mouse grab/capture lag.

use rqem_core::{BusCtx, PioDevice};
use std::sync::{Arc, Mutex};

pub const UHCI_IO_BAR_ADDR: u16 = 0xD000;
pub const UHCI_IRQ: u8 = 11;

const USBCMD: u16 = 0x00;
const USBSTS: u16 = 0x02;
const USBINTR: u16 = 0x04;
const FRNUM: u16 = 0x06;
const FRBASEADD: u16 = 0x08;
const SOFMOD: u16 = 0x0C;
const PORTSC1: u16 = 0x10;
const PORTSC2: u16 = 0x12;

const MAX_TD_STEPS: usize = 256;

/// Shared absolute pointer state updated by the GUI and consumed by the USB Tablet.
#[derive(Debug, Clone)]
pub struct UsbTabletState {
    /// Normalized X coordinate (`0..=32767`).
    pub x: u16,
    /// Normalized Y coordinate (`0..=32767`).
    pub y: u16,
    /// Button bitmask: bit 0 = left, bit 1 = right, bit 2 = middle.
    pub buttons: u8,
    pub dirty: bool,
}

impl Default for UsbTabletState {
    fn default() -> Self {
        Self {
            x: 16384,
            y: 16384,
            buttons: 0,
            dirty: false,
        }
    }
}

impl UsbTabletState {
    pub fn set_abs(&mut self, x: u16, y: u16, buttons: u8) {
        let nx = x.min(32767);
        let ny = y.min(32767);
        if self.x != nx || self.y != ny || self.buttons != buttons {
            self.x = nx;
            self.y = ny;
            self.buttons = buttons;
            self.dirty = true;
        }
    }

    pub fn report(&mut self) -> Option<[u8; 6]> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        Some(self.encode_report())
    }

    pub fn encode_report(&self) -> [u8; 6] {
        let x = self.x.to_le_bytes();
        let y = self.y.to_le_bytes();
        [self.buttons & 0x07, x[0], x[1], y[0], y[1], 0]
    }
}

const DEVICE_DESC: [u8; 18] = [
    18, // bLength
    1,  // bDescriptorType (Device)
    0x00, 0x02, // bcdUSB 2.00
    0,    // bDeviceClass
    0,    // bDeviceSubClass
    0,    // bDeviceProtocol
    64,   // bMaxPacketSize0 (Full-Speed 64B)
    0x27, 0x06, // idVendor (0x0627)
    0x01, 0x00, // idProduct (0x0001)
    0x00, 0x00, // bcdDevice
    1,    // iManufacturer
    2,    // iProduct
    3,    // iSerialNumber
    1,    // bNumConfigurations
];

// HID Report Descriptor for 3-button Absolute Tablet (0..=32767).
const HID_REPORT_DESC: [u8; 70] = [
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, //     Usage Page (Buttons)
    0x19, 0x01, //     Usage Minimum (1)
    0x29, 0x03, //     Usage Maximum (3)
    0x15, 0x00, //     Logical Minimum (0)
    0x25, 0x01, //     Logical Maximum (1)
    0x95, 0x03, //     Report Count (3)
    0x75, 0x01, //     Report Size (1)
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x95, 0x01, //     Report Count (1)
    0x75, 0x05, //     Report Size (5)
    0x81, 0x01, //     Input (Const)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x30, //     Usage (X)
    0x09, 0x31, //     Usage (Y)
    0x15, 0x00, //     Logical Minimum (0)
    0x26, 0xFF, 0x7F, // Logical Maximum (32767)
    0x35, 0x00, //     Physical Minimum (0)
    0x46, 0xFF, 0x7F, // Physical Maximum (32767)
    0x75, 0x10, //     Report Size (16)
    0x95, 0x02, //     Report Count (2)
    0x81, 0x02, //     Input (Data, Var, Abs)
    0x05, 0x01, //     Usage Page (Generic Desktop)
    0x09, 0x38, //     Usage (Wheel)
    0x15, 0x81, //     Logical Minimum (-127)
    0x25, 0x7F, //     Logical Maximum (127)
    0x75, 0x08, //     Report Size (8)
    0x95, 0x01, //     Report Count (1)
    0x81, 0x06, //     Input (Data, Var, Rel)
    0xC0, //   End Collection
    0xC0, // End Collection
];

fn config_descriptor() -> [u8; 34] {
    let rep_len = HID_REPORT_DESC.len() as u16;
    [
        // Config descriptor (9)
        9,
        2,
        34,
        0,
        1,
        1,
        0,
        0xA0,
        50,
        // Interface descriptor (9): Class 3 (HID), Subclass 1 (Boot), Proto 2 (Mouse)
        9,
        4,
        0,
        0,
        1,
        3,
        1,
        2,
        0,
        // HID descriptor (9)
        9,
        0x21,
        0x01,
        0x01,
        0,
        1,
        0x22,
        (rep_len & 0xFF) as u8,
        (rep_len >> 8) as u8,
        // Endpoint 1 IN descriptor (7): Interrupt, max packet 8, interval 10ms
        7,
        5,
        0x81,
        3,
        8,
        0,
        10,
    ]
}

fn string_descriptor(idx: u8) -> Vec<u8> {
    let s = match idx {
        0 => return vec![4, 3, 0x09, 0x04], // English US
        1 => "RQEM",
        2 => "RQEM USB Tablet",
        _ => "0001",
    };
    let mut out = Vec::with_capacity(2 + s.len() * 2);
    out.push((2 + s.len() * 2) as u8);
    out.push(3);
    for ch in s.encode_utf16() {
        out.extend_from_slice(&ch.to_le_bytes());
    }
    out
}

/// PIIX3 UHCI Host Controller + attached USB Tablet on Port 1.
pub struct UhciPci {
    usbcmd: u16,
    usbsts: u16,
    usbintr: u16,
    frnum: u16,
    frbaseadd: u32,
    sofmod: u8,
    portsc: [u16; 2],
    dev_addr: u8,
    pending_addr: Option<u8>,
    configured: bool,
    ctrl_reply: Vec<u8>,
    ctrl_off: usize,
    tablet: Arc<Mutex<UsbTabletState>>,
    last_frame_at: std::time::Instant,
    debug: bool,
}

impl UhciPci {
    pub fn new(tablet: Arc<Mutex<UsbTabletState>>) -> Self {
        Self {
            usbcmd: 0,
            usbsts: 0x0020, // HCHalted
            usbintr: 0,
            frnum: 0,
            frbaseadd: 0,
            sofmod: 64,
            // Port 1 connected (bit 0) + Connect Status Change (bit 1) + LineStatus=1 (bit 4)
            portsc: [0x0093, 0x0080],
            dev_addr: 0,
            pending_addr: None,
            configured: false,
            ctrl_reply: Vec::new(),
            ctrl_off: 0,
            tablet,
            last_frame_at: std::time::Instant::now(),
            debug: false,
        }
    }

    pub fn set_debug(&mut self, debug: bool) {
        self.debug = debug;
    }

    fn update_irq(&self, ctx: &mut BusCtx<'_>) {
        if (self.usbsts & self.usbintr & 0x000F) != 0 {
            ctx.irq.raise(UHCI_IRQ);
        }
    }

    fn tick_schedule(&mut self, ctx: &mut BusCtx<'_>) {
        if (self.usbcmd & 1) == 0 || self.frbaseadd == 0 {
            return;
        }
        let frame_idx = (self.frnum & 0x3FF) as u64;
        let fl_addr = (self.frbaseadd as u64 & !0xFFF) + frame_idx * 4;
        let link = ctx.mem.read_uint(fl_addr, 4).unwrap_or(1) as u32;
        self.frnum = (self.frnum + 1) & 0x7FF;

        if (link & 1) != 0 {
            return;
        }
        self.walk_schedule(link, ctx);
    }

    fn walk_schedule(&mut self, first_link: u32, ctx: &mut BusCtx<'_>) {
        let mut link = first_link;
        let mut steps = 0usize;
        while (link & 1) == 0 && steps < MAX_TD_STEPS {
            steps += 1;
            let addr = (link & !0xF) as u64;
            if (link & 2) != 0 {
                // Queue Head (QH): walk its element TD chain and advance QH.element.
                let mut elem = ctx.mem.read_uint(addr + 4, 4).unwrap_or(1) as u32;
                let mut qh_steps = 0usize;
                while (elem & 1) == 0 && (elem & 2) == 0 && qh_steps < MAX_TD_STEPS {
                    qh_steps += 1;
                    let td_addr = (elem & !0xF) as u64;
                    let next_td = ctx.mem.read_uint(td_addr, 4).unwrap_or(1) as u32;
                    if !self.process_td(td_addr, ctx) {
                        break;
                    }
                    elem = next_td;
                    let _ = ctx.mem.write_uint(addr + 4, 4, elem as u64);
                }
                link = ctx.mem.read_uint(addr, 4).unwrap_or(1) as u32;
            } else {
                // Transfer Descriptor (TD)
                let next = ctx.mem.read_uint(addr, 4).unwrap_or(1) as u32;
                self.process_td(addr, ctx);
                link = next;
            }
        }
    }

    fn process_td(&mut self, td_addr: u64, ctx: &mut BusCtx<'_>) -> bool {
        let ctrl_status = ctx.mem.read_uint(td_addr + 4, 4).unwrap_or(0) as u32;
        if (ctrl_status & (1 << 23)) == 0 {
            return true; // Not Active: advance past it
        }
        let token = ctx.mem.read_uint(td_addr + 8, 4).unwrap_or(0) as u32;
        let buf_addr = ctx.mem.read_uint(td_addr + 12, 4).unwrap_or(0);

        let pid = (token & 0xFF) as u8;
        let addr = ((token >> 8) & 0x7F) as u8;
        let ep = ((token >> 15) & 0x0F) as u8;
        let raw_maxlen = ((token >> 21) & 0x7FF) as usize;
        let max_len = if raw_maxlen == 0x7FF {
            0
        } else {
            raw_maxlen + 1
        };

        // Port 1 must be enabled and address must match.
        if (self.portsc[0] & 0x04) == 0 || addr != self.dev_addr {
            // CRC/Timeout error: clear Active, set CRC/Timeout (bit 18)
            let new_cs = (ctrl_status & !(1 << 23)) | (1 << 18);
            let _ = ctx.mem.write_uint(td_addr + 4, 4, new_cs as u64);
            if self.debug {
                eprintln!(
                    "[rqem-uhci] td={td_addr:#x} pid={pid:#04x} addr={addr} (dev={}) ep={ep} TIMEOUT portsc={:#06x}",
                    self.dev_addr, self.portsc[0]
                );
            }
            return true;
        }

        let mut actual_len = 0usize;
        let mut completed = true;
        match pid {
            0x2D => {
                // SETUP packet (8 bytes)
                let mut setup = [0u8; 8];
                if max_len >= 8 && ctx.mem.read_bytes(buf_addr, &mut setup).is_ok() {
                    self.handle_setup(&setup);
                    actual_len = 8;
                }
            }
            0x69 => {
                // IN packet
                if ep == 0 {
                    let avail = self.ctrl_reply.len().saturating_sub(self.ctrl_off);
                    let take = avail.min(max_len);
                    if take > 0 {
                        let _ = ctx.mem.write_bytes(
                            buf_addr,
                            &self.ctrl_reply[self.ctrl_off..self.ctrl_off + take],
                        );
                        self.ctrl_off += take;
                    }
                    // Status-stage IN ZLP completes pending SET_ADDRESS.
                    if max_len == 0 {
                        if let Some(new_addr) = self.pending_addr.take() {
                            self.dev_addr = new_addr;
                        }
                    }
                    actual_len = take;
                } else if ep == 1 && self.configured {
                    let report = self.tablet.lock().unwrap().report();
                    if let Some(rep) = report {
                        let take = rep.len().min(max_len);
                        let _ = ctx.mem.write_bytes(buf_addr, &rep[..take]);
                        actual_len = take;
                    } else {
                        // No new movement: keep TD active (NAK behavior)
                        completed = false;
                    }
                }
            }
            0xE1 => {
                // OUT packet (data or status stage ZLP)
                if ep == 0 && max_len == 0 {
                    if let Some(new_addr) = self.pending_addr.take() {
                        self.dev_addr = new_addr;
                    }
                }
                actual_len = max_len;
            }
            _ => {}
        }

        if completed {
            let act_field = if actual_len == 0 {
                0x7FFu32
            } else {
                (actual_len as u32 - 1) & 0x7FF
            };
            let new_cs = (ctrl_status & !(1 << 23) & !0x7FF) | act_field;
            let _ = ctx.mem.write_uint(td_addr + 4, 4, new_cs as u64);
            if self.debug {
                eprintln!(
                    "[rqem-uhci] td={td_addr:#x} pid={pid:#04x} addr={addr} ep={ep} maxlen={max_len} actlen={actual_len} cs={new_cs:#x}"
                );
            }
            if (ctrl_status & (1 << 24)) != 0 {
                // IOC (Interrupt on Complete)
                self.usbsts |= 0x0001;
                self.update_irq(ctx);
            }
        }
        completed
    }

    fn handle_setup(&mut self, setup: &[u8; 8]) {
        let req_type = setup[0];
        let req = setup[1];
        let val = u16::from_le_bytes([setup[2], setup[3]]);
        let len = u16::from_le_bytes([setup[6], setup[7]]) as usize;
        self.ctrl_reply.clear();
        self.ctrl_off = 0;

        match (req_type & 0x60, req) {
            (0x00, 0x00) => {
                // GET_STATUS -> 2 zero bytes
                self.ctrl_reply = vec![0, 0];
                self.ctrl_reply.truncate(len);
            }
            (0x00, 0x05) => {
                // SET_ADDRESS: takes effect ONLY after the status stage completes!
                self.pending_addr = Some((val & 0x7F) as u8);
            }
            (0x00, 0x09) => {
                // SET_CONFIGURATION
                self.configured = val != 0;
            }
            (0x00, 0x06) | (0x20, 0x06) => {
                // GET_DESCRIPTOR (Standard or Interface HID Report)
                let desc_type = (val >> 8) as u8;
                let desc_idx = (val & 0xFF) as u8;
                let mut data = match desc_type {
                    1 => DEVICE_DESC.to_vec(),
                    2 => config_descriptor().to_vec(),
                    3 => string_descriptor(desc_idx),
                    0x22 => HID_REPORT_DESC.to_vec(),
                    _ => Vec::new(),
                };
                data.truncate(len);
                self.ctrl_reply = data;
            }
            (0x20, 0x0A) | (0x20, 0x0B) => {
                // HID SET_IDLE / SET_PROTOCOL
            }
            _ => {}
        }
    }
}

impl PioDevice for UhciPci {
    fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        self.tick_schedule(ctx);
    }

    fn pio_read(&mut self, port: u16, _size: u8, ctx: &mut BusCtx<'_>) -> u64 {
        let off = port.saturating_sub(UHCI_IO_BAR_ADDR);
        if off == FRNUM
            && (self.usbcmd & 1) != 0
            && self.last_frame_at.elapsed() >= std::time::Duration::from_millis(1)
        {
            self.last_frame_at = std::time::Instant::now();
            self.tick_schedule(ctx);
        }
        match off {
            USBCMD => self.usbcmd as u64,
            USBSTS => self.usbsts as u64,
            USBINTR => self.usbintr as u64,
            FRNUM => self.frnum as u64,
            FRBASEADD => self.frbaseadd as u64,
            SOFMOD => self.sofmod as u64,
            PORTSC1 => self.portsc[0] as u64,
            PORTSC2 => self.portsc[1] as u64,
            _ => 0,
        }
    }

    fn pio_write(&mut self, port: u16, _size: u8, val: u64, ctx: &mut BusCtx<'_>) {
        let off = port.saturating_sub(UHCI_IO_BAR_ADDR);
        match off {
            USBCMD => {
                self.usbcmd = val as u16;
                if (self.usbcmd & 0x06) != 0 {
                    // Host Controller Reset (bit 1) or Global Reset (bit 2)
                    if (self.usbcmd & 0x04) != 0 {
                        self.portsc = [0x0093, 0x0080];
                    }
                    self.usbcmd &= !0x03;
                    self.usbsts = 0x0020;
                    self.frnum = 0;
                    self.dev_addr = 0;
                    self.pending_addr = None;
                    self.configured = false;
                } else if (self.usbcmd & 1) != 0 {
                    self.usbsts &= !0x0020; // Running
                } else {
                    self.usbsts |= 0x0020; // Halted
                }
            }
            USBSTS => {
                // W1C on bits 0..4
                self.usbsts &= !((val as u16) & 0x001F);
            }
            USBINTR => {
                self.usbintr = (val as u16) & 0x000F;
                self.update_irq(ctx);
            }
            FRNUM => self.frnum = (val as u16) & 0x7FF,
            FRBASEADD => self.frbaseadd = (val as u32) & !0xFFF,
            SOFMOD => self.sofmod = val as u8,
            PORTSC1 | PORTSC2 => {
                let idx = usize::from(off == PORTSC2);
                let w = val as u16;
                let prev = self.portsc[idx];
                // W1C on change bits (bit 1 = CSC, bit 3 = PEDC)
                self.portsc[idx] &= !(w & 0x000A);
                if (w & 0x0200) != 0 {
                    // Hold Port Reset while guest asserts PR=1
                    self.portsc[idx] |= 0x0200;
                } else if (prev & 0x0200) != 0 {
                    // PR cleared by guest: complete reset, enable connected port
                    self.portsc[idx] &= !0x0200;
                    if (self.portsc[idx] & 1) != 0 {
                        self.portsc[idx] |= 0x0004; // PED
                        if idx == 0 {
                            self.dev_addr = 0;
                            self.pending_addr = None;
                            self.configured = false;
                        }
                    }
                } else if (w & 0x0004) != 0 && (self.portsc[idx] & 1) != 0 {
                    self.portsc[idx] |= 0x0004;
                } else if (w & 0x0004) == 0 {
                    self.portsc[idx] &= !0x0004;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::{GuestMemory, IrqRouter};

    #[test]
    fn uhci_port_connect_and_reset() {
        let mut ram = GuestMemory::new(0x10_0000);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            mem: &mut ram,
            irq: &mut irq,
        };
        let tablet = Arc::new(Mutex::new(UsbTabletState::default()));
        let mut uhci = UhciPci::new(tablet);

        let port1 = uhci.pio_read(UHCI_IO_BAR_ADDR + PORTSC1, 2, &mut ctx) as u16;
        assert_ne!(port1 & 1, 0, "USB tablet should be connected on port 1");

        // Trigger port reset -> PR stays asserted until guest clears it -> port enables
        uhci.pio_write(UHCI_IO_BAR_ADDR + PORTSC1, 2, 0x0200, &mut ctx);
        let port1_reset = uhci.pio_read(UHCI_IO_BAR_ADDR + PORTSC1, 2, &mut ctx) as u16;
        assert_ne!(
            port1_reset & 0x0200,
            0,
            "PR should stay held while asserted"
        );
        uhci.pio_write(UHCI_IO_BAR_ADDR + PORTSC1, 2, 0x0000, &mut ctx);
        let port1_after = uhci.pio_read(UHCI_IO_BAR_ADDR + PORTSC1, 2, &mut ctx) as u16;
        assert_ne!(port1_after & 0x04, 0, "Port 1 should enable after reset");
    }

    #[test]
    fn uhci_linux_enumeration_sequence() {
        let mut ram = GuestMemory::new(0x40_000);
        let mut irq = IrqRouter::default();
        let tablet = Arc::new(Mutex::new(UsbTabletState::default()));
        let mut uhci = UhciPci::new(Arc::clone(&tablet));

        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            uhci.pio_write(UHCI_IO_BAR_ADDR + PORTSC1, 2, 0x0200, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + PORTSC1, 2, 0x0000, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + USBINTR, 2, 0x0004, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + FRBASEADD, 4, 0x10_000, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + USBCMD, 2, 0x0001, &mut ctx);
        }

        let run_ctrl = |uhci: &mut UhciPci,
                        ram: &mut GuestMemory,
                        irq: &mut IrqRouter,
                        frame: u64,
                        addr: u64,
                        setup: [u8; 8],
                        in_len: usize|
         -> Vec<u8> {
            ram.write_uint(0x10_000 + frame * 4, 4, 0x20_000 | 2)
                .unwrap(); // QH at 0x20_000
            ram.write_uint(0x20_000, 4, 1).unwrap(); // QH.link = Term
            ram.write_uint(0x20_004, 4, 0x20_100).unwrap(); // QH.element = TD0

            // TD0: SETUP
            ram.write_bytes(0x21_000, &setup).unwrap();
            ram.write_uint(0x20_100, 4, 0x20_120).unwrap();
            ram.write_uint(0x20_104, 4, 1 << 23).unwrap();
            ram.write_uint(0x20_108, 4, (7 << 21) | (addr << 8) | 0x2D)
                .unwrap();
            ram.write_uint(0x20_10C, 4, 0x21_000).unwrap();

            if in_len > 0 {
                // TD1: IN data -> TD2: OUT status ZLP
                ram.write_uint(0x20_120, 4, 0x20_140).unwrap();
                ram.write_uint(0x20_124, 4, 1 << 23).unwrap();
                ram.write_uint(
                    0x20_128,
                    4,
                    (((in_len as u64) - 1) << 21) | (addr << 8) | 0x69,
                )
                .unwrap();
                ram.write_uint(0x20_12C, 4, 0x22_000).unwrap();

                ram.write_uint(0x20_140, 4, 1).unwrap();
                ram.write_uint(0x20_144, 4, (1 << 23) | (1 << 24)).unwrap();
                ram.write_uint(0x20_148, 4, (0x7FF << 21) | (addr << 8) | 0xE1)
                    .unwrap();
                ram.write_uint(0x20_14C, 4, 0).unwrap();
            } else {
                // TD1: IN status ZLP
                ram.write_uint(0x20_120, 4, 1).unwrap();
                ram.write_uint(0x20_124, 4, (1 << 23) | (1 << 24)).unwrap();
                ram.write_uint(0x20_128, 4, (0x7FF << 21) | (addr << 8) | 0x69)
                    .unwrap();
                ram.write_uint(0x20_12C, 4, 0).unwrap();
            }

            let mut ctx = BusCtx { mem: ram, irq };
            uhci.tick(&mut ctx);
            let mut out = vec![0u8; in_len];
            if in_len > 0 {
                ram.read_bytes(0x22_000, &mut out).unwrap();
            }
            out
        };

        // 1. GET_DESCRIPTOR(Device, 64) at addr 0
        let d64 = run_ctrl(
            &mut uhci,
            &mut ram,
            &mut irq,
            0,
            0,
            [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 64, 0],
            64,
        );
        assert_eq!(&d64[..18], &DEVICE_DESC);

        // 2. SET_ADDRESS 1 (status stage runs at addr 0!)
        run_ctrl(
            &mut uhci,
            &mut ram,
            &mut irq,
            1,
            0,
            [0x00, 0x05, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00],
            0,
        );
        assert_eq!(uhci.dev_addr, 1);

        // 3. GET_DESCRIPTOR(Device, 18) at addr 1
        let d18 = run_ctrl(
            &mut uhci,
            &mut ram,
            &mut irq,
            2,
            1,
            [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0],
            18,
        );
        assert_eq!(d18, DEVICE_DESC);

        // 4. GET_DESCRIPTOR(Config, 34) at addr 1
        let cfg = run_ctrl(
            &mut uhci,
            &mut ram,
            &mut irq,
            3,
            1,
            [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, 34, 0],
            34,
        );
        assert_eq!(cfg, config_descriptor());

        // 5. SET_CONFIGURATION 1 at addr 1
        run_ctrl(
            &mut uhci,
            &mut ram,
            &mut irq,
            4,
            1,
            [0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00],
            0,
        );
        assert!(uhci.configured);

        // 6. Interrupt IN at addr 1 ep 1
        tablet.lock().unwrap().set_abs(20000, 10000, 0x02);
        ram.write_uint(0x10_000 + 5 * 4, 4, 0x20_200).unwrap();
        ram.write_uint(0x20_200, 4, 1).unwrap();
        ram.write_uint(0x20_204, 4, (1 << 23) | (1 << 24)).unwrap();
        ram.write_uint(0x20_208, 4, (5 << 21) | (1 << 15) | (1 << 8) | 0x69)
            .unwrap();
        ram.write_uint(0x20_20C, 4, 0x23_000).unwrap();
        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            uhci.tick(&mut ctx);
        }
        let mut rep = [0u8; 6];
        ram.read_bytes(0x23_000, &mut rep).unwrap();
        assert_eq!(rep[0], 0x02);
        assert_eq!(u16::from_le_bytes([rep[1], rep[2]]), 20000);
        assert_eq!(u16::from_le_bytes([rep[3], rep[4]]), 10000);
    }

    #[test]
    fn uhci_tablet_get_descriptor_and_interrupt_in_report() {
        let mut ram = GuestMemory::new(0x20_0000);
        let mut irq = IrqRouter::default();
        let tablet = Arc::new(Mutex::new(UsbTabletState::default()));
        let mut uhci = UhciPci::new(Arc::clone(&tablet));

        // Reset + enable port 1, set USBINTR.IOC, set FRBASEADD, start HC.
        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            uhci.pio_write(UHCI_IO_BAR_ADDR + PORTSC1, 2, 0x0200, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + PORTSC1, 2, 0x0000, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + USBINTR, 2, 0x0004, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + FRBASEADD, 4, 0x10_000, &mut ctx);
            uhci.pio_write(UHCI_IO_BAR_ADDR + USBCMD, 2, 0x0001, &mut ctx);
        }

        // Frame 0 -> TD at 0x20_000: SETUP GET_DESCRIPTOR(Device)
        ram.write_uint(0x10_000, 4, 0x20_000).unwrap();
        let setup_pkt: [u8; 8] = [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0];
        ram.write_bytes(0x21_000, &setup_pkt).unwrap();
        ram.write_uint(0x20_000, 4, 0x20_020).unwrap(); // next TD
        ram.write_uint(0x20_004, 4, 1 << 23).unwrap(); // Active
        ram.write_uint(0x20_008, 4, (7 << 21) | 0x2D).unwrap(); // SETUP addr=0 ep=0 len=8
        ram.write_uint(0x20_00C, 4, 0x21_000).unwrap();

        // Next TD at 0x20_020: IN 18 bytes to 0x22_000
        ram.write_uint(0x20_020, 4, 1).unwrap(); // Terminate
        ram.write_uint(0x20_024, 4, (1 << 23) | (1 << 24)).unwrap(); // Active + IOC
        ram.write_uint(0x20_028, 4, (17 << 21) | 0x69).unwrap(); // IN addr=0 ep=0 len=18
        ram.write_uint(0x20_02C, 4, 0x22_000).unwrap();

        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            uhci.tick(&mut ctx);
        }

        let mut dev_desc = [0u8; 18];
        ram.read_bytes(0x22_000, &mut dev_desc).unwrap();
        assert_eq!(dev_desc, DEVICE_DESC);

        // Configure tablet (SET_CONFIGURATION = 1) and move pointer -> read EP1 IN report
        uhci.configured = true;
        tablet.lock().unwrap().set_abs(12345, 23456, 0x01);

        ram.write_uint(0x10_004, 4, 0x20_040).unwrap(); // Frame 1 -> TD at 0x20_040
        ram.write_uint(0x20_040, 4, 1).unwrap();
        ram.write_uint(0x20_044, 4, (1 << 23) | (1 << 24)).unwrap();
        ram.write_uint(0x20_048, 4, (5 << 21) | (1 << 15) | 0x69)
            .unwrap(); // IN addr=0 ep=1 len=6
        ram.write_uint(0x20_04C, 4, 0x23_000).unwrap();

        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            uhci.tick(&mut ctx);
        }

        let mut rep = [0u8; 6];
        ram.read_bytes(0x23_000, &mut rep).unwrap();
        assert_eq!(rep[0], 0x01);
        assert_eq!(u16::from_le_bytes([rep[1], rep[2]]), 12345);
        assert_eq!(u16::from_le_bytes([rep[3], rep[4]]), 23456);
    }
}
