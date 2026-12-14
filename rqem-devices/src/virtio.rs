//! VirtIO split virtqueue + virtio-blk device logic.
//!
//! Ring layout follows `qemu-master/include/hw/virtio/virtio.h` and the
//! VirtIO 1.x spec (legacy-compatible subset): descriptor table (16-byte
//! entries), avail ring, used ring, all in guest RAM.
//!
//! Transport (PCI `virtio-pci.c` / MMIO `virtio-mmio.c` register blocks)
//! is intentionally not in this module: queues are driven through the
//! [`VirtioQueue`] helpers directly, which the v0.2 transport wiring will
//! call. This keeps the ring code unit-testable against plain RAM today.

use rqem_block::{BlockDevice, BlockError};
use rqem_core::GuestMemory;

// Descriptor flags.
pub const VIRTQ_DESC_F_NEXT: u16 = 1;
pub const VIRTQ_DESC_F_WRITE: u16 = 2;
pub const VIRTQ_DESC_F_INDIRECT: u16 = 4;

// virtio-blk request types (include/uapi/linux/virtio_blk.h).
pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;

pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

pub const SECTOR_SIZE: u64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

/// One guest virtqueue. Addresses are guest-physical.
#[derive(Debug, Clone)]
pub struct VirtioQueue {
    pub queue_size: u16,
    pub desc_addr: u64,
    pub avail_addr: u64,
    pub used_addr: u64,
    /// Index into the avail ring we have already consumed.
    pub last_avail_idx: u16,
    /// Next used-ring slot to write.
    pub last_used_idx: u16,
}

impl VirtioQueue {
    pub fn new(queue_size: u16, desc_addr: u64, avail_addr: u64, used_addr: u64) -> Self {
        Self {
            queue_size,
            desc_addr,
            avail_addr,
            used_addr,
            last_avail_idx: 0,
            last_used_idx: 0,
        }
    }

    pub fn read_desc(&self, mem: &GuestMemory, idx: u16) -> Option<VirtioDesc> {
        let base = self.desc_addr + idx as u64 * 16;
        let addr = mem.read_uint(base, 8).ok()?;
        let len = mem.read_uint(base + 8, 4).ok()? as u32;
        let flags = mem.read_uint(base + 12, 2).ok()? as u16;
        let next = mem.read_uint(base + 14, 2).ok()? as u16;
        Some(VirtioDesc {
            addr,
            len,
            flags,
            next,
        })
    }

    fn avail_idx(&self, mem: &GuestMemory) -> Option<u16> {
        mem.read_uint(self.avail_addr + 2, 2).ok().map(|v| v as u16)
    }

    /// Collect the head descriptor indices the guest has made available
    /// since the last drain, without consuming them.
    pub fn available_heads(&self, mem: &GuestMemory) -> Vec<u16> {
        let Some(end) = self.avail_idx(mem) else {
            return Vec::new();
        };
        let mut heads = Vec::new();
        let mut idx = self.last_avail_idx;
        while idx != end {
            let slot = (idx % self.queue_size) as u64;
            if let Ok(head) = mem.read_uint(self.avail_addr + 4 + slot * 2, 2) {
                heads.push(head as u16);
            }
            idx = idx.wrapping_add(1);
            if heads.len() >= self.queue_size as usize {
                break; // malformed guest: avoid unbounded loop
            }
        }
        heads
    }

    /// Follow a descriptor chain starting at `head`.
    pub fn chain(&self, mem: &GuestMemory, head: u16) -> Vec<(u16, VirtioDesc)> {
        let mut out = Vec::new();
        let mut cur = head;
        for _ in 0..=self.queue_size {
            let Some(desc) = self.read_desc(mem, cur) else {
                break;
            };
            let is_last = desc.flags & VIRTQ_DESC_F_NEXT == 0;
            out.push((cur, desc));
            if is_last {
                break;
            }
            cur = desc.next;
        }
        out
    }

    /// Publish a used-ring entry and advance `used.idx`.
    pub fn push_used(&mut self, mem: &mut GuestMemory, head: u16, total_len: u32) {
        let slot = (self.last_used_idx % self.queue_size) as u64;
        let entry = self.used_addr + 4 + slot * 8;
        let _ = mem.write_uint(entry, 4, head as u64);
        let _ = mem.write_uint(entry + 4, 4, total_len as u64);
        self.last_used_idx = self.last_used_idx.wrapping_add(1);
        let _ = mem.write_uint(self.used_addr + 2, 2, self.last_used_idx as u64);
    }

    pub fn mark_consumed(&mut self, count: u16) {
        self.last_avail_idx = self.last_avail_idx.wrapping_add(count);
    }
}

/// Transport-independent virtio device contract.
pub trait VirtioDevice {
    fn device_id(&self) -> u16;
    /// Let the frontend arm the queue (feature negotiation etc.).
    fn queue_ready(&mut self, _queue: &VirtioQueue) {}
}

pub const VIRTIO_BLK_T_GET_ID: u32 = 8;

/// virtio-blk: serves sector reads/writes/flush from a [`BlockDevice`].
pub struct VirtioBlk {
    backend: Box<dyn BlockDevice>,
    readonly: bool,
    serial: String,
}

impl VirtioBlk {
    pub fn new(backend: Box<dyn BlockDevice>) -> Self {
        Self::new_with(backend, false, "RQEM-DISK-0001")
    }

    pub fn new_with(backend: Box<dyn BlockDevice>, readonly: bool, serial: &str) -> Self {
        Self {
            backend,
            readonly,
            serial: serial.to_string(),
        }
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.backend.size_bytes() / SECTOR_SIZE
    }

    /// Process every request currently in the queue. Returns the number of
    /// completed requests. Bad chains complete with status IOERR rather
    /// than panicking — a malicious guest must not crash the host process
    /// (QEMU security boundary, `docs/system/security.rst`).
    pub fn process_queue(&mut self, queue: &mut VirtioQueue, mem: &mut GuestMemory) -> usize {
        let heads = queue.available_heads(mem);
        let mut completed = 0usize;
        for head in heads {
            let status = self.process_one(queue, mem, head);
            let _ = status;
            queue.push_used(mem, head, 0);
            completed += 1;
        }
        queue.mark_consumed(completed as u16);
        completed
    }

    /// Returns the virtio-blk status byte written to the guest.
    fn process_one(&mut self, queue: &VirtioQueue, mem: &mut GuestMemory, head: u16) -> u8 {
        let chain = queue.chain(mem, head);
        if chain.len() < 2 {
            return VIRTIO_BLK_S_IOERR;
        }
        // Header descriptor: u32 type, u32 reserved, u64 sector (LE).
        let hdr_addr = chain[0].1.addr;
        let req_type = mem.read_uint(hdr_addr, 4).unwrap_or(0) as u32;
        let sector = mem.read_uint(hdr_addr + 8, 8).unwrap_or(0);
        // Status is the last byte of the last descriptor.
        let last = chain[chain.len() - 1].1;
        let status_addr = last.addr + last.len as u64 - 1;
        if last.len == 0 {
            return VIRTIO_BLK_S_IOERR;
        }

        let write_status = |mem: &mut GuestMemory, s: u8| {
            let _ = mem.write_uint(status_addr, 1, s as u64);
        };

        let result: Result<(), u8> = (|| {
            match req_type {
                VIRTIO_BLK_T_IN => {
                    // Data descriptors are device-writable (flag WRITE set),
                    // between header and status.
                    let mut done = 0u64;
                    for (_, desc) in &chain[1..chain.len() - 1] {
                        let mut buf = vec![0u8; desc.len as usize];
                        self.backend
                            .read_at(sector * SECTOR_SIZE + done, &mut buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        mem.write_bytes(desc.addr, &buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        done += desc.len as u64;
                    }
                    Ok(())
                }
                VIRTIO_BLK_T_OUT => {
                    if self.readonly {
                        return Err(VIRTIO_BLK_S_UNSUPP);
                    }
                    let mut done = 0u64;
                    for (_, desc) in &chain[1..chain.len() - 1] {
                        let mut buf = vec![0u8; desc.len as usize];
                        mem.read_bytes(desc.addr, &mut buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        self.backend
                            .write_at(sector * SECTOR_SIZE + done, &buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        done += desc.len as u64;
                    }
                    Ok(())
                }
                VIRTIO_BLK_T_FLUSH => self.backend.flush().map_err(|_| VIRTIO_BLK_S_IOERR),
                VIRTIO_BLK_T_GET_ID => {
                    // Serial number into the data descriptors (zero-padded
                    // to each descriptor's length).
                    let mut remaining = self.serial.as_bytes();
                    for (_, desc) in &chain[1..chain.len() - 1] {
                        let mut buf = vec![0u8; desc.len as usize];
                        let n = remaining.len().min(desc.len as usize);
                        buf[..n].copy_from_slice(&remaining[..n]);
                        remaining = &remaining[n..];
                        mem.write_bytes(desc.addr, &buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                    }
                    Ok(())
                }
                _ => Err(VIRTIO_BLK_S_UNSUPP),
            }
        })();

        let status = match result {
            Ok(()) => VIRTIO_BLK_S_OK,
            Err(e) => e,
        };
        let _ = BlockError::Io(std::io::Error::new(std::io::ErrorKind::Other, "unused"));
        write_status(mem, status);
        status
    }
}

impl VirtioDevice for VirtioBlk {
    fn device_id(&self) -> u16 {
        2 // VIRTIO_ID_BLOCK
    }
}

// ---------------------------------------------------------------------------
// Modern VirtIO 1.0 PCI device (virtio-pci.c model).
// BAR layout (single 64-bit BAR0, 64 KiB):
//   0x0000 COMMON_CFG (0x1000) | 0x1000 NOTIFY (per-queue, stride 0x1000)
//   0x2000 ISR_CFG (0x1000)    | 0x3000 DEVICE_CFG (blk config)
// No MSI-X cap in v0.1: interrupts go through legacy INTx (config-space
// interrupt line, raised on the PIC via BusCtx).
// ---------------------------------------------------------------------------

pub const VIRTIO_PCI_BAR_SIZE: u64 = 0x1_0000;
pub const VIRTIO_PCI_COMMON_OFFSET: u64 = 0x0000;
pub const VIRTIO_PCI_NOTIFY_OFFSET: u64 = 0x1000;
pub const VIRTIO_PCI_NOTIFY_MULTIPLIER: u32 = 0x1000;
pub const VIRTIO_PCI_ISR_OFFSET: u64 = 0x2000;
pub const VIRTIO_PCI_DEVICE_OFFSET: u64 = 0x3000;

/// Feature bitmask: VERSION_1 (32) | SEG_MAX (1) | GEOMETRY (4) |
/// BLK_SIZE (6), plus RO (5) for read-only devices.
pub fn virtio_blk_features(readonly: bool) -> u64 {
    let mut f = (1u64 << 32) | (1 << 1) | (1 << 4) | (1 << 6);
    if readonly {
        f |= 1 << 5;
    }
    f
}

pub struct VirtioBlkPci {
    blk: VirtioBlk,
    features: u64,
    feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    queue_size_cfg: u16,
    queue_desc: u64,
    queue_avail: u64,
    queue_used: u64,
    queue: Option<VirtioQueue>,
    isr_pending: u8,
    irq_line: u8,
}

impl VirtioBlkPci {
    pub fn new(backend: Box<dyn BlockDevice>, readonly: bool, serial: &str) -> Self {
        Self {
            blk: VirtioBlk::new_with(backend, readonly, serial),
            features: virtio_blk_features(readonly),
            feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            queue_size_cfg: 0,
            queue_desc: 0,
            queue_avail: 0,
            queue_used: 0,
            queue: None,
            isr_pending: 0,
            irq_line: 10,
        }
    }

    pub fn capacity_sectors(&self) -> u64 {
        self.blk.capacity_sectors()
    }

    fn feature_word(&self) -> u32 {
        if self.feature_select == 0 {
            self.features as u32
        } else {
            (self.features >> 32) as u32
        }
    }

    fn driver_feature_word(&self) -> u32 {
        if self.driver_feature_select == 0 {
            self.driver_features as u32
        } else {
            (self.driver_features >> 32) as u32
        }
    }

    fn queue_size(&self) -> u16 {
        if self.queue_select != 0 {
            0
        } else if self.queue_size_cfg != 0 {
            self.queue_size_cfg
        } else {
            128
        }
    }

    fn device_config_bytes(&self) -> [u8; 64] {
        let mut b = [0u8; 64];
        let cap = self.blk.capacity_sectors();
        b[0..8].copy_from_slice(&cap.to_le_bytes()); // capacity (sectors)
                                                     // 0x08 size_max = 0 (unused), 0x0C seg_max = 128
        b[12..16].copy_from_slice(&128u32.to_le_bytes());
        // geometry @0x10: cylinders u16, heads u8, sectors/track u8
        let cyl = (cap / (16 * 63)).min(0xFFFF) as u16;
        b[16..18].copy_from_slice(&cyl.to_le_bytes());
        b[18] = 16;
        b[19] = 63;
        b[20..24].copy_from_slice(&512u32.to_le_bytes()); // blk_size
                                                          // 0x18 physical_block_exp=0, 0x19 alignment_offset=0,
                                                          // 0x1C min_opt_io_size=0, 0x20 opt_io_size=0 (all zero)
        b[36..38].copy_from_slice(&1u16.to_le_bytes()); // num_queues
        b
    }

    fn common_read(&self, off: u64, size: u8) -> u64 {
        let word: u32 = match off & !3 {
            0x00 => self.feature_select,
            0x04 => self.feature_word(),
            0x08 => self.driver_feature_select,
            0x0C => self.driver_feature_word(),
            0x10 => {
                // queue_select u16 @0x10, queue_size u16 @0x12 (packed dword)
                ((self.queue_size() as u32) << 16) | self.queue_select as u32
            }
            0x14 => {
                // queue_msix_vector @0x14, queue_enable @0x16
                let en: u32 = if self.queue.is_some() { 1 } else { 0 };
                (en << 16) | 0
            }
            0x18 => VIRTIO_PCI_NOTIFY_MULTIPLIER, // queue_notify_off (u16 lane used)
            0x20 => self.queue_desc as u32,
            0x24 => (self.queue_desc >> 32) as u32,
            0x28 => self.queue_avail as u32,
            0x2C => (self.queue_avail >> 32) as u32,
            0x30 => self.queue_used as u32,
            0x34 => (self.queue_used >> 32) as u32,
            _ => 0,
        };
        let shift = ((off & 3) as u32) * 8;
        ((word >> shift) as u64) & lane_mask(size)
    }

    fn common_write(&mut self, off: u64, size: u8, val: u64) {
        // u16 queue fields first (exact offsets; the masked match below
        // would collapse 0x12/0x16 into the 0x10/0x14 dword arms).
        match off {
            0x10 => {
                self.queue_select = val as u16;
                if size == 4 && self.queue.is_none() {
                    // Dword write spans queue_select + queue_size.
                    self.queue_size_cfg = ((val >> 16) as u16).min(128);
                }
                return;
            }
            0x12 => {
                if self.queue.is_none() {
                    self.queue_size_cfg = (val as u16).min(128);
                }
                return;
            }
            0x14 => return, // queue_msix_vector: stored by guest, unused (INTx)
            0x16 => {
                let enable = val & 1 != 0;
                if enable && self.queue_select == 0 {
                    let sz = if self.queue_size_cfg != 0 {
                        self.queue_size_cfg
                    } else {
                        128
                    };
                    self.queue = Some(VirtioQueue::new(
                        sz,
                        self.queue_desc,
                        self.queue_avail,
                        self.queue_used,
                    ));
                } else if !enable {
                    self.queue = None;
                }
                return;
            }
            _ => {}
        }
        let lane = (off & 3) as u32 * 8;
        let mask32 = (lane_mask(size) as u32) << lane;
        let v32 = (val as u32) << lane;
        let merge = |cur: u32, m: u32, v: u32| (cur & !m) | (v & m);
        match off & !3 {
            0x00 => self.feature_select = merge(self.feature_select, mask32, v32),
            0x04 => {} // device_feature read-only
            0x08 => self.driver_feature_select = merge(self.driver_feature_select, mask32, v32),
            0x0C => {
                // driver_feature: two u32 halves selected by select reg
                if self.driver_feature_select == 0 {
                    self.driver_features =
                        (self.driver_features & !0xFFFF_FFFFu64) | merge(0, mask32, v32) as u64;
                    // Preserve proper lane merge on the low half:
                    let cur = self.driver_features as u32;
                    self.driver_features =
                        (self.driver_features & !0xFFFF_FFFFu64) | merge(cur, mask32, v32) as u64;
                } else {
                    let cur = (self.driver_features >> 32) as u32;
                    self.driver_features = (self.driver_features & 0xFFFF_FFFFu64)
                        | ((merge(cur, mask32, v32) as u64) << 32);
                }
            }
            0x10 => {
                let word = merge(
                    ((self.queue_size_cfg as u32) << 16) | self.queue_select as u32,
                    mask32,
                    v32,
                );
                self.queue_select = word as u16;
                if lane == 0 && size >= 2 {
                    // Guest writes queue_size in the high half.
                    let qs = (word >> 16) as u16;
                    if self.queue.is_none() {
                        self.queue_size_cfg = qs.min(128);
                    }
                }
            }
            0x12 => {
                if self.queue.is_none() {
                    self.queue_size_cfg = (v32 >> lane) as u16;
                    self.queue_size_cfg = self.queue_size_cfg.min(128);
                }
            }
            0x16 => {
                let enable = (v32 >> lane) & 0x1 != 0;
                if enable && self.queue_select == 0 {
                    let sz = if self.queue_size_cfg != 0 {
                        self.queue_size_cfg
                    } else {
                        128
                    };
                    self.queue = Some(VirtioQueue::new(
                        sz,
                        self.queue_desc,
                        self.queue_avail,
                        self.queue_used,
                    ));
                } else if !enable {
                    self.queue = None;
                }
            }
            0x20 => self.queue_desc = merge_u64(self.queue_desc, off, size, val),
            0x24 => self.queue_desc = merge_u64(self.queue_desc, off, size, val),
            0x28 => self.queue_avail = merge_u64(self.queue_avail, off, size, val),
            0x2C => self.queue_avail = merge_u64(self.queue_avail, off, size, val),
            0x30 => self.queue_used = merge_u64(self.queue_used, off, size, val),
            0x34 => self.queue_used = merge_u64(self.queue_used, off, size, val),
            _ => {}
        }
    }
}

fn lane_mask(size: u8) -> u64 {
    match size {
        1 => 0xFF,
        2 => 0xFFFF,
        4 => 0xFFFF_FFFF,
        _ => 0xFFFF_FFFF_FFFF_FFFF,
    }
}

/// Merge a partial-width write into a 64-bit queue-address field.
/// `off` is the common-cfg offset; the field starts at `field_base` which
/// the caller encodes by passing already-aligned offsets — here we derive
/// lane position from `off & 7` relative to the 8-byte field boundary as
/// long as callers pass the field's own offset (0x20/0x28/0x30 families).
fn merge_u64(cur: u64, off: u64, size: u8, val: u64) -> u64 {
    // Field base is off rounded down to 8; lane = off%8 in bytes.
    let shift = ((off & 7) as u32) * 8;
    let mask = lane_mask(size) << shift;
    (cur & !mask) | ((val << shift) & mask)
}

impl rqem_core::MmioDevice for VirtioBlkPci {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut rqem_core::BusCtx<'_>) -> u64 {
        match off {
            0x0000..0x1000 => self.common_read(off, size),
            0x2000..0x3000 => {
                let v = self.isr_pending as u64 & lane_mask(size);
                if off == 0x2000 {
                    self.isr_pending = 0; // ISR read acknowledges
                }
                v
            }
            0x3000..0x4000 => {
                let cfg = self.device_config_bytes();
                let i = (off - 0x3000) as usize;
                if i >= cfg.len() {
                    0
                } else {
                    let mut tmp = [0u8; 8];
                    let n = (size as usize).min(8);
                    tmp[..n].copy_from_slice(&cfg[i..(i + n).min(cfg.len())]);
                    u64::from_le_bytes(tmp)
                }
            }
            _ => 0,
        }
    }

    fn mmio_write(&mut self, off: u64, size: u8, val: u64, ctx: &mut rqem_core::BusCtx<'_>) {
        match off {
            0x0000..0x1000 => self.common_write(off, size, val),
            0x1000..0x2000 => {
                // NOTIFY doorbell: value is the queue index.
                let qidx = val as u16;
                if qidx == 0 {
                    if let Some(q) = self.queue.as_mut() {
                        let done = self.blk.process_queue(q, ctx.mem);
                        if done > 0 {
                            self.isr_pending |= 1;
                            ctx.irq.raise(self.irq_line);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl VirtioDevice for VirtioBlkPci {
    fn device_id(&self) -> u16 {
        2
    }
}

// ---------------------------------------------------------------------------
// Modern virtio-net PCI device (1AF4:1041), queues: 0=RX, 1=TX.
// Backend is the rqem-net SLIRP stack behind shared frame queues.
// ---------------------------------------------------------------------------

pub const VIRTIO_NET_F_MAC: u64 = 1 << 5;
pub const VIRTIO_NET_F_MRG_RXBUF: u64 = 1 << 15;
pub const VIRTIO_NET_F_STATUS: u64 = 1 << 16;

pub struct VirtioNetPci {
    handle: rqem_net::SlirpHandle,
    mac: [u8; 6],
    features: u64,
    feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    queues: [Option<VirtioQueue>; 2],
    q_size_cfg: [u16; 2],
    q_desc: [u64; 2],
    q_avail: [u64; 2],
    q_used: [u64; 2],
    isr_pending: u8,
    irq_line: u8,
}

impl VirtioNetPci {
    pub fn new(handle: rqem_net::SlirpHandle, mac: [u8; 6]) -> Self {
        Self {
            handle,
            mac,
            // MAC | MRG_RXBUF | STATUS | VERSION_1
            features: VIRTIO_NET_F_MAC | VIRTIO_NET_F_MRG_RXBUF | VIRTIO_NET_F_STATUS | (1 << 32),
            feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            queues: [None, None],
            q_size_cfg: [0; 2],
            q_desc: [0; 2],
            q_avail: [0; 2],
            q_used: [0; 2],
            isr_pending: 0,
            irq_line: 11,
        }
    }

    fn feature_word(&self) -> u32 {
        if self.feature_select == 0 {
            self.features as u32
        } else {
            (self.features >> 32) as u32
        }
    }
    fn driver_feature_word(&self) -> u32 {
        if self.driver_feature_select == 0 {
            self.driver_features as u32
        } else {
            (self.driver_features >> 32) as u32
        }
    }
    fn queue_size(&self) -> u16 {
        let q = self.queue_select as usize;
        if q >= 2 {
            0
        } else if self.q_size_cfg[q] != 0 {
            self.q_size_cfg[q]
        } else {
            128
        }
    }

    fn device_config_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..6].copy_from_slice(&self.mac);
        b[6..8].copy_from_slice(&1u16.to_le_bytes()); // status: LINK_UP
        b[8..10].copy_from_slice(&1u16.to_le_bytes()); // max_virtqueue_pairs
        b
    }

    fn common_read(&self, off: u64, size: u8) -> u64 {
        let word: u32 = match off & !3 {
            0x00 => self.feature_select,
            0x04 => self.feature_word(),
            0x08 => self.driver_feature_select,
            0x0C => self.driver_feature_word(),
            0x10 => ((self.queue_size() as u32) << 16) | self.queue_select as u32,
            0x14 => {
                let en: u32 =
                    if self.queue_select < 2 && self.queues[self.queue_select as usize].is_some() {
                        1
                    } else {
                        0
                    };
                en << 16
            }
            0x18 => VIRTIO_PCI_NOTIFY_MULTIPLIER,
            0x20 => self.q_field(self.q_desc) as u32,
            0x24 => (self.q_field(self.q_desc) >> 32) as u32,
            0x28 => self.q_field(self.q_avail) as u32,
            0x2C => (self.q_field(self.q_avail) >> 32) as u32,
            0x30 => self.q_field(self.q_used) as u32,
            0x34 => (self.q_field(self.q_used) >> 32) as u32,
            _ => 0,
        };
        let shift = ((off & 3) as u32) * 8;
        ((word >> shift) as u64) & lane_mask(size)
    }

    fn q_field(&self, arr: [u64; 2]) -> u64 {
        let q = self.queue_select as usize;
        if q < 2 {
            arr[q]
        } else {
            0
        }
    }

    fn common_write(&mut self, off: u64, size: u8, val: u64) {
        match off {
            0x10 => {
                self.queue_select = val as u16;
                if size == 4
                    && (self.queue_select as usize) < 2
                    && self.queues[self.queue_select as usize].is_none()
                {
                    self.q_size_cfg[self.queue_select as usize] = ((val >> 16) as u16).min(128);
                }
                return;
            }
            0x12 => {
                let q = self.queue_select as usize;
                if q < 2 && self.queues[q].is_none() {
                    self.q_size_cfg[q] = (val as u16).min(128);
                }
                return;
            }
            0x14 => return,
            0x16 => {
                let q = self.queue_select as usize;
                if q >= 2 {
                    return;
                }
                if val & 1 != 0 {
                    let sz = if self.q_size_cfg[q] != 0 {
                        self.q_size_cfg[q]
                    } else {
                        128
                    };
                    self.queues[q] = Some(VirtioQueue::new(
                        sz,
                        self.q_desc[q],
                        self.q_avail[q],
                        self.q_used[q],
                    ));
                } else {
                    self.queues[q] = None;
                }
                return;
            }
            _ => {}
        }
        let lane = (off & 3) as u32 * 8;
        let mask32 = (lane_mask(size) as u32) << lane;
        let v32 = (val as u32) << lane;
        let merge = |cur: u32, m: u32, v: u32| (cur & !m) | (v & m);
        match off & !3 {
            0x00 => self.feature_select = merge(self.feature_select, mask32, v32),
            0x08 => self.driver_feature_select = merge(self.driver_feature_select, mask32, v32),
            0x0C => {
                if self.driver_feature_select == 0 {
                    let cur = self.driver_features as u32;
                    self.driver_features =
                        (self.driver_features & !0xFFFF_FFFFu64) | merge(cur, mask32, v32) as u64;
                } else {
                    let cur = (self.driver_features >> 32) as u32;
                    self.driver_features = (self.driver_features & 0xFFFF_FFFFu64)
                        | ((merge(cur, mask32, v32) as u64) << 32);
                }
            }
            0x20 | 0x24 => {
                let q = self.queue_select as usize;
                if q < 2 {
                    self.q_desc[q] = merge_u64(self.q_desc[q], off, size, val);
                }
            }
            0x28 | 0x2C => {
                let q = self.queue_select as usize;
                if q < 2 {
                    self.q_avail[q] = merge_u64(self.q_avail[q], off, size, val);
                }
            }
            0x30 | 0x34 => {
                let q = self.queue_select as usize;
                if q < 2 {
                    self.q_used[q] = merge_u64(self.q_used[q], off, size, val);
                }
            }
            _ => {}
        }
    }

    /// Drain TX queue (1): strip virtio_net_hdr, push frames to SLIRP.
    fn drain_tx(&mut self, ctx: &mut rqem_core::BusCtx<'_>) {
        let Some(mut queue) = self.queues[1].take() else {
            return;
        };
        let heads = queue.available_heads(ctx.mem);
        let mut completed = 0u16;
        for head in &heads {
            let chain = queue.chain(ctx.mem, *head);
            if chain.is_empty() {
                continue;
            }
            // Gather descriptor bytes.
            let mut all: Vec<u8> = Vec::new();
            for (_, d) in &chain {
                let mut buf = vec![0u8; d.len as usize];
                if ctx.mem.read_bytes(d.addr, &mut buf).is_ok() {
                    all.extend_from_slice(&buf);
                }
                let _ = d;
            }
            let frame: Vec<u8> = if chain.len() > 1 {
                // First descriptors are the net header; packet follows.
                // (Header descs total >= 12 bytes in practice; strip 12
                // from the concatenated stream's first-descriptor span by
                // re-gathering from desc 1 onwards.)
                let mut pkt = Vec::new();
                let mut skip = 12usize;
                for (_, d) in &chain {
                    let mut buf = vec![0u8; d.len as usize];
                    let _ = ctx.mem.read_bytes(d.addr, &mut buf);
                    if skip >= buf.len() {
                        skip -= buf.len();
                        continue;
                    }
                    pkt.extend_from_slice(&buf[skip..]);
                    skip = 0;
                }
                pkt
            } else if all.len() > 12 {
                all[12..].to_vec()
            } else {
                Vec::new()
            };
            if !frame.is_empty() {
                self.handle.guest_transmit(frame);
            }
            queue.push_used(ctx.mem, *head, 0);
            completed += 1;
        }
        queue.mark_consumed(completed);
        self.queues[1] = Some(queue);
        if completed > 0 {
            self.isr_pending |= 1;
            ctx.irq.raise(self.irq_line);
        }
    }

    /// Fill RX queue (0) from SLIRP-delivered frames.
    fn fill_rx(&mut self, ctx: &mut rqem_core::BusCtx<'_>) {
        let Some(mut queue) = self.queues[0].take() else {
            return;
        };
        let mut delivered = 0u16;
        loop {
            let Some(frame) = self.handle.guest_receive() else {
                break;
            };
            let heads = queue.available_heads(ctx.mem);
            let Some(&head) = heads.first() else {
                // No guest buffer available: put the frame back.
                self.handle.from_stack.lock().unwrap().push_front(frame);
                break;
            };
            let chain = queue.chain(ctx.mem, head);
            if chain.is_empty() {
                self.handle.from_stack.lock().unwrap().push_front(frame);
                break;
            }
            // virtio_net_hdr (12 bytes, modern): flags=0, gso=0 (NONE),
            // hdr_len=0, num_buffers = data-descriptor count (MRG_RXBUF).
            let mut hdr = [0u8; 12];
            let data_descs = &chain[1.min(chain.len())..];
            hdr[10..12].copy_from_slice(&(data_descs.len() as u16).to_le_bytes());
            let mut written_hdr = false;
            let mut remaining = frame.as_slice();
            let mut total_data: u32 = 0;
            for (i, (_, d)) in chain.iter().enumerate() {
                if i == 0 && d.len >= 12 {
                    let _ = ctx.mem.write_bytes(d.addr, &hdr);
                    written_hdr = true;
                    continue;
                }
                if remaining.is_empty() {
                    break;
                }
                let n = remaining.len().min(d.len as usize);
                let _ = ctx.mem.write_bytes(d.addr, &remaining[..n]);
                total_data += n as u32;
                remaining = &remaining[n..];
            }
            if !remaining.is_empty() {
                // Frame did not fit any combination fully written above —
                // partial writes already landed; count dropped remainder
                // by consuming the frame (documented v0.1 behaviour:
                // guest buffers are >= 2KiB in drivers we target).
                let _ = written_hdr;
            }
            let used_len = if written_hdr {
                12 + total_data
            } else {
                total_data
            };
            queue.push_used(ctx.mem, head, used_len);
            delivered += 1;
        }
        queue.mark_consumed(delivered);
        self.queues[0] = Some(queue);
        if delivered > 0 {
            self.isr_pending |= 1;
            ctx.irq.raise(self.irq_line);
        }
    }
}

impl rqem_core::MmioDevice for VirtioNetPci {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut rqem_core::BusCtx<'_>) -> u64 {
        match off {
            0x0000..0x1000 => self.common_read(off, size),
            0x3000..0x4000 => {
                let v = self.isr_pending as u64 & lane_mask(size);
                if off == 0x3000 {
                    self.isr_pending = 0;
                }
                v
            }
            0x4000..0x5000 => {
                let cfg = self.device_config_bytes();
                let i = (off - 0x4000) as usize;
                if i >= cfg.len() {
                    0
                } else {
                    let mut tmp = [0u8; 8];
                    let n = (size as usize).min(8);
                    tmp[..n].copy_from_slice(&cfg[i..(i + n).min(cfg.len())]);
                    u64::from_le_bytes(tmp)
                }
            }
            _ => 0,
        }
    }

    fn mmio_write(&mut self, off: u64, size: u8, val: u64, ctx: &mut rqem_core::BusCtx<'_>) {
        match off {
            0x0000..0x1000 => self.common_write(off, size, val),
            // NOTIFY region: two queue slots at 0x1000 stride (q0 @0x1000,
            // q1 @0x2000); value written is the queue index.
            0x1000..0x3000 => match val as u16 {
                0 => self.fill_rx(ctx),
                1 => self.drain_tx(ctx),
                _ => {}
            },
            _ => {}
        }
    }

    fn tick(&mut self, ctx: &mut rqem_core::BusCtx<'_>) {
        self.fill_rx(ctx);
    }
}

impl VirtioDevice for VirtioNetPci {
    fn device_id(&self) -> u16 {
        1 // VIRTIO_ID_NET
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_block::RawImage;
    use std::io::Write as _;

    #[test]
    fn virtio_blk_read_request() {
        // Backing raw image: sector 0 starts with "RQEM".
        let path = std::env::temp_dir().join(format!("rqem-virtio-{}.img", std::process::id()));
        {
            let mut f = std::fs::File::create(&path).unwrap();
            let mut data = vec![0u8; 8192];
            data[0..4].copy_from_slice(b"RQEM");
            f.write_all(&data).unwrap();
        }
        let mut mem = GuestMemory::new(1024 * 1024);
        // Queue at GPA 0x1000: desc table 0x1000, avail 0x1100, used 0x1200.
        let mut q = VirtioQueue::new(8, 0x1000, 0x1100, 0x1200);
        let put_desc =
            |mem: &mut GuestMemory, idx: u64, addr: u64, len: u32, flags: u16, next: u16| {
                let base = 0x1000 + idx * 16;
                mem.write_uint(base, 8, addr).unwrap();
                mem.write_uint(base + 8, 4, len as u64).unwrap();
                mem.write_uint(base + 12, 2, flags as u64).unwrap();
                mem.write_uint(base + 14, 2, next as u64).unwrap();
            };
        // desc0: header @0x2000 (16B, NEXT) ; desc1: data @0x3000 (512B, WRITE|NEXT) ; desc2: status @0x4000 (1B)
        put_desc(&mut mem, 0, 0x2000, 16, VIRTQ_DESC_F_NEXT, 1);
        put_desc(
            &mut mem,
            1,
            0x3000,
            512,
            VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE,
            2,
        );
        put_desc(&mut mem, 2, 0x4000, 1, 0, 0);
        // Header: type=IN(0), sector=0.
        mem.write_uint(0x2000, 4, 0).unwrap();
        mem.write_uint(0x2008, 8, 0).unwrap();
        // Avail ring: flags=0, idx=1, ring[0]=0.
        mem.write_uint(0x1100, 2, 0).unwrap();
        mem.write_uint(0x1102, 2, 1).unwrap();
        mem.write_uint(0x1104, 2, 0).unwrap();

        let backend = RawImage::open(&path).unwrap();
        let mut dev = VirtioBlk::new(Box::new(backend));
        assert_eq!(dev.process_queue(&mut q, &mut mem), 1);
        let mut buf = [0u8; 4];
        mem.read_bytes(0x3000, &mut buf).unwrap();
        assert_eq!(&buf, b"RQEM");
        assert_eq!(mem.read_uint(0x4000, 1).unwrap(), VIRTIO_BLK_S_OK as u64);
        assert_eq!(mem.read_uint(0x1202, 2).unwrap(), 1, "used.idx advanced");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn virtio_net_negotiation_and_roundtrip() {
        use rqem_core::{BusCtx, IrqRouter, MmioDevice};
        let (slirp, handle) = rqem_net::Slirp::new(rqem_net::DEFAULT_GUEST_MAC);
        drop(slirp); // no poller thread: queue-level roundtrip
        let mut dev = VirtioNetPci::new(handle.clone(), rqem_net::DEFAULT_GUEST_MAC);
        let mut mem = GuestMemory::new(1024 * 1024);
        let mut irq = IrqRouter::default();
        irq.set_mask(11, false);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        let rd = |d: &mut VirtioNetPci, ctx: &mut BusCtx, off: u64, size: u8| -> u64 {
            d.mmio_read(off, size, ctx)
        };
        let wr = |d: &mut VirtioNetPci, ctx: &mut BusCtx, off: u64, size: u8, v: u64| {
            d.mmio_write(off, size, v, ctx);
        };
        // Feature negotiation: VERSION_1 in high word, MAC/MRG/STATUS low.
        wr(&mut dev, &mut ctx, 0x00, 4, 1);
        assert_eq!(rd(&mut dev, &mut ctx, 0x04, 4) & 1, 1, "VERSION_1");
        wr(&mut dev, &mut ctx, 0x00, 4, 0);
        let low = rd(&mut dev, &mut ctx, 0x04, 4);
        assert_ne!(low & (1 << 5), 0, "MAC");
        assert_ne!(low & (1 << 15), 0, "MRG_RXBUF");
        assert_ne!(low & (1 << 16), 0, "STATUS");
        // DEVICE_CFG: mac + link-up status.
        let mac_lo = rd(&mut dev, &mut ctx, 0x4000, 4);
        let mac_hi = rd(&mut dev, &mut ctx, 0x4004, 2);
        assert_eq!(&mac_lo.to_le_bytes()[..4], &[0x52, 0x54, 0x00, 0x12][..]);
        assert_eq!((mac_hi & 0xFFFF) as u16, u16::from_le_bytes([0x34, 0x56]));
        assert_eq!(rd(&mut dev, &mut ctx, 0x4006, 2), 1, "link up");

        // Program queues: RX desc@0x1000 avail@0x1100 used@0x1200;
        // TX desc@0x2000 avail@0x2100 used@0x2200.
        let setup_q =
            |dev: &mut VirtioNetPci, ctx: &mut BusCtx, q: u64, desc: u64, avail: u64, used: u64| {
                wr(dev, ctx, 0x10, 2, q);
                wr(dev, ctx, 0x12, 2, 128);
                wr(dev, ctx, 0x20, 8, desc);
                wr(dev, ctx, 0x28, 8, avail);
                wr(dev, ctx, 0x30, 8, used);
                wr(dev, ctx, 0x16, 2, 1);
            };
        setup_q(&mut dev, &mut ctx, 0, 0x1000, 0x1100, 0x1200);
        setup_q(&mut dev, &mut ctx, 1, 0x2000, 0x2100, 0x2200);

        let put_desc = |mem: &mut GuestMemory,
                        base: u64,
                        idx: u64,
                        addr: u64,
                        len: u32,
                        flags: u16,
                        next: u16| {
            let b = base + idx * 16;
            mem.write_uint(b, 8, addr).unwrap();
            mem.write_uint(b + 8, 4, len as u64).unwrap();
            mem.write_uint(b + 12, 2, flags as u64).unwrap();
            mem.write_uint(b + 14, 2, next as u64).unwrap();
        };

        // TX: one Ethernet frame (42 bytes) hdr desc + data desc.
        let frame: Vec<u8> = (0..42u16).map(|i| i as u8).collect();
        put_desc(&mut ctx.mem, 0x2000, 0, 0x8000, 12, VIRTQ_DESC_F_NEXT, 1);
        put_desc(&mut ctx.mem, 0x2000, 1, 0x8100, frame.len() as u32, 0, 0);
        ctx.mem.write_bytes(0x8100, &frame).unwrap();
        ctx.mem.write_uint(0x2102, 2, 1).unwrap(); // tx avail idx
        ctx.mem.write_uint(0x2104, 2, 0).unwrap(); // ring[0]=0
        wr(&mut dev, &mut ctx, 0x2000, 2, 1); // NOTIFY q1 at 0x1000+1*0x1000
        let sent = handle
            .to_stack
            .lock()
            .unwrap()
            .pop_front()
            .expect("frame reached SLIRP queue");
        assert_eq!(sent, frame, "TX frame intact (hdr stripped)");
        assert_eq!(ctx.mem.read_uint(0x2202, 2).unwrap(), 1, "tx used.idx");

        // RX: SLIRP delivers a frame; tick fills RX queue + raises IRQ11.
        let reply: Vec<u8> = (100..142u16).map(|i| i as u8).collect();
        handle.from_stack.lock().unwrap().push_back(reply.clone());
        put_desc(
            &mut ctx.mem,
            0x1000,
            0,
            0x9000,
            12,
            VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE,
            1,
        );
        put_desc(&mut ctx.mem, 0x1000, 1, 0x9100, 2048, VIRTQ_DESC_F_WRITE, 0);
        ctx.mem.write_uint(0x1102, 2, 1).unwrap();
        ctx.mem.write_uint(0x1104, 2, 0).unwrap();
        dev.tick(&mut ctx);
        let mut got = vec![0u8; reply.len()];
        ctx.mem.read_bytes(0x9100, &mut got).unwrap();
        assert_eq!(got, reply, "RX frame in guest buffer");
        // num_buffers (MRG_RXBUF) = 1 in the received hdr.
        assert_eq!(ctx.mem.read_uint(0x9000 + 10, 2).unwrap(), 1);
        assert_eq!(ctx.mem.read_uint(0x1202, 2).unwrap(), 1, "rx used.idx");
        assert_eq!(ctx.irq.acknowledge(), Some((11, 0x73)));
    }
}
