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
/// Maximum single descriptor length accepted from a guest (16 MiB) to prevent
/// guest-triggered host OOM.
pub const MAX_DESC_LEN: u32 = 16 * 1024 * 1024;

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
        if last.len == 0 {
            return VIRTIO_BLK_S_IOERR;
        }
        let Some(status_addr) = last.addr.checked_add(last.len as u64 - 1) else {
            return VIRTIO_BLK_S_IOERR;
        };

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
                        if desc.len > MAX_DESC_LEN {
                            return Err(VIRTIO_BLK_S_IOERR);
                        }
                        let off = sector
                            .checked_mul(SECTOR_SIZE)
                            .and_then(|b| b.checked_add(done))
                            .ok_or(VIRTIO_BLK_S_IOERR)?;
                        let mut buf = vec![0u8; desc.len as usize];
                        self.backend
                            .read_at(off, &mut buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        mem.write_bytes(desc.addr, &buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        done = done
                            .checked_add(desc.len as u64)
                            .ok_or(VIRTIO_BLK_S_IOERR)?;
                    }
                    Ok(())
                }
                VIRTIO_BLK_T_OUT => {
                    if self.readonly {
                        return Err(VIRTIO_BLK_S_UNSUPP);
                    }
                    let mut done = 0u64;
                    for (_, desc) in &chain[1..chain.len() - 1] {
                        if desc.len > MAX_DESC_LEN {
                            return Err(VIRTIO_BLK_S_IOERR);
                        }
                        let off = sector
                            .checked_mul(SECTOR_SIZE)
                            .and_then(|b| b.checked_add(done))
                            .ok_or(VIRTIO_BLK_S_IOERR)?;
                        let mut buf = vec![0u8; desc.len as usize];
                        mem.read_bytes(desc.addr, &mut buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        self.backend
                            .write_at(off, &buf)
                            .map_err(|_| VIRTIO_BLK_S_IOERR)?;
                        done = done
                            .checked_add(desc.len as u64)
                            .ok_or(VIRTIO_BLK_S_IOERR)?;
                    }
                    Ok(())
                }
                VIRTIO_BLK_T_FLUSH => self.backend.flush().map_err(|_| VIRTIO_BLK_S_IOERR),
                VIRTIO_BLK_T_GET_ID => {
                    // Serial number into the data descriptors (zero-padded
                    // to each descriptor's length).
                    let mut remaining = self.serial.as_bytes();
                    for (_, desc) in &chain[1..chain.len() - 1] {
                        if desc.len > MAX_DESC_LEN {
                            return Err(VIRTIO_BLK_S_IOERR);
                        }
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
        let _ = BlockError::Io(std::io::Error::other("unused"));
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
    msix_config: u16,
    device_status: u8,
    queue_msix_vector: u16,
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
            msix_config: 0xFFFF,
            device_status: 0,
            queue_msix_vector: 0xFFFF,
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
            // 0x10: msix_config (u16), 0x12: num_queues (u16 = 1)
            0x10 => (1u32 << 16) | (self.msix_config as u32),
            // 0x14: device_status (u8), 0x15: config_generation (u8 = 0), 0x16: queue_select (u16)
            0x14 => ((self.queue_select as u32) << 16) | (self.device_status as u32),
            // 0x18: queue_size (u16), 0x1A: queue_msix_vector (u16)
            0x18 => ((self.queue_msix_vector as u32) << 16) | (self.queue_size() as u32),
            // 0x1C: queue_enable (u16), 0x1E: queue_notify_off (u16 = 0)
            0x1C => {
                if self.queue.is_some() && self.queue_select == 0 {
                    1
                } else {
                    0
                }
            }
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
                if mask32 & 0xFFFF != 0 {
                    self.msix_config = merge(self.msix_config as u32, mask32 & 0xFFFF, v32) as u16;
                }
            }
            0x14 => {
                if mask32 & 0xFF != 0 {
                    self.device_status = (v32 & 0xFF) as u8;
                    if self.device_status == 0 {
                        // VirtIO 1.0 reset
                        self.driver_features = 0;
                        self.queue = None;
                        self.queue_size_cfg = 0;
                        self.queue_desc = 0;
                        self.queue_avail = 0;
                        self.queue_used = 0;
                        self.msix_config = 0xFFFF;
                        self.queue_msix_vector = 0xFFFF;
                        self.isr_pending = 0;
                    }
                }
                if mask32 & 0xFFFF_0000 != 0 {
                    self.queue_select =
                        (merge((self.queue_select as u32) << 16, mask32, v32) >> 16) as u16;
                }
            }
            0x18 => {
                if mask32 & 0xFFFF != 0 && self.queue.is_none() && self.queue_select == 0 {
                    let qs = merge(self.queue_size_cfg as u32, mask32 & 0xFFFF, v32) as u16;
                    self.queue_size_cfg = qs.min(128);
                }
                if mask32 & 0xFFFF_0000 != 0 {
                    self.queue_msix_vector =
                        (merge((self.queue_msix_vector as u32) << 16, mask32, v32) >> 16) as u16;
                }
            }
            0x1C => {
                if mask32 & 0xFFFF != 0 {
                    let enable = (v32 & 0x1) != 0;
                    if enable
                        && self.queue_select == 0
                        && self.queue_desc != 0
                        && self.queue_avail != 0
                        && self.queue_used != 0
                    {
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
            }
            0x20 | 0x24 => self.queue_desc = merge_u64(self.queue_desc, off, size, val),
            0x28 | 0x2C => self.queue_avail = merge_u64(self.queue_avail, off, size, val),
            0x30 | 0x34 => self.queue_used = merge_u64(self.queue_used, off, size, val),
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
    fn mmio_read(&mut self, off: u64, size: u8, ctx: &mut rqem_core::BusCtx<'_>) -> u64 {
        match off {
            0x0000..0x1000 => self.common_read(off, size),
            0x2000..0x3000 => {
                let v = self.isr_pending as u64 & lane_mask(size);
                if off == 0x2000 {
                    self.isr_pending = 0; // ISR read acknowledges
                    ctx.irq.lower(self.irq_line);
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
                    let n = (size as usize).min(8).min(cfg.len() - i);
                    tmp[..n].copy_from_slice(&cfg[i..i + n]);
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
    msix_config: u16,
    device_status: u8,
    q_msix_vector: [u16; 2],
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
            msix_config: 0xFFFF,
            device_status: 0,
            q_msix_vector: [0xFFFF; 2],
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
        let q = self.queue_select as usize;
        let word: u32 = match off & !3 {
            0x00 => self.feature_select,
            0x04 => self.feature_word(),
            0x08 => self.driver_feature_select,
            0x0C => self.driver_feature_word(),
            // 0x10: msix_config (u16), 0x12: num_queues (u16 = 2)
            0x10 => (2u32 << 16) | (self.msix_config as u32),
            // 0x14: device_status (u8), 0x15: config_generation (u8 = 0), 0x16: queue_select (u16)
            0x14 => ((self.queue_select as u32) << 16) | (self.device_status as u32),
            // 0x18: queue_size (u16), 0x1A: queue_msix_vector (u16)
            0x18 => {
                let vec = if q < 2 { self.q_msix_vector[q] } else { 0xFFFF };
                ((vec as u32) << 16) | (self.queue_size() as u32)
            }
            // 0x1C: queue_enable (u16), 0x1E: queue_notify_off (u16 = queue_select)
            0x1C => {
                let en: u32 = if q < 2 && self.queues[q].is_some() {
                    1
                } else {
                    0
                };
                let notify_off: u32 = if q < 2 { q as u32 } else { 0 };
                (notify_off << 16) | en
            }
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
            0x10 => {
                if mask32 & 0xFFFF != 0 {
                    self.msix_config = merge(self.msix_config as u32, mask32 & 0xFFFF, v32) as u16;
                }
            }
            0x14 => {
                if mask32 & 0xFF != 0 {
                    self.device_status = (v32 & 0xFF) as u8;
                    if self.device_status == 0 {
                        // VirtIO 1.0 reset
                        self.driver_features = 0;
                        self.queues = [None, None];
                        self.q_size_cfg = [0; 2];
                        self.q_desc = [0; 2];
                        self.q_avail = [0; 2];
                        self.q_used = [0; 2];
                        self.msix_config = 0xFFFF;
                        self.q_msix_vector = [0xFFFF; 2];
                        self.isr_pending = 0;
                    }
                }
                if mask32 & 0xFFFF_0000 != 0 {
                    self.queue_select =
                        (merge((self.queue_select as u32) << 16, mask32, v32) >> 16) as u16;
                }
            }
            0x18 => {
                let q = self.queue_select as usize;
                if mask32 & 0xFFFF != 0 && q < 2 && self.queues[q].is_none() {
                    let qs = merge(self.q_size_cfg[q] as u32, mask32 & 0xFFFF, v32) as u16;
                    self.q_size_cfg[q] = qs.min(128);
                }
                if mask32 & 0xFFFF_0000 != 0 && q < 2 {
                    self.q_msix_vector[q] =
                        (merge((self.q_msix_vector[q] as u32) << 16, mask32, v32) >> 16) as u16;
                }
            }
            0x1C => {
                let q = self.queue_select as usize;
                if mask32 & 0xFFFF != 0 && q < 2 {
                    if (v32 & 0x1) != 0
                        && self.q_desc[q] != 0
                        && self.q_avail[q] != 0
                        && self.q_used[q] != 0
                    {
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
            let mut all: Vec<u8> = Vec::new();
            let mut oversized = false;
            for (_, d) in &chain {
                if d.len > MAX_DESC_LEN
                    || all.len().saturating_add(d.len as usize) > MAX_DESC_LEN as usize
                {
                    oversized = true;
                    break;
                }
                let mut buf = vec![0u8; d.len as usize];
                if ctx.mem.read_bytes(d.addr, &mut buf).is_ok() {
                    all.extend_from_slice(&buf);
                }
            }
            let frame: Vec<u8> = if !oversized && all.len() > 12 {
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
        while let Some(frame) = self.handle.guest_receive() {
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
    fn mmio_read(&mut self, off: u64, size: u8, ctx: &mut rqem_core::BusCtx<'_>) -> u64 {
        match off {
            0x0000..0x1000 => self.common_read(off, size),
            0x3000..0x4000 => {
                let v = self.isr_pending as u64 & lane_mask(size);
                if off == 0x3000 {
                    self.isr_pending = 0;
                    ctx.irq.lower(self.irq_line);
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
                    let n = (size as usize).min(8).min(cfg.len() - i);
                    tmp[..n].copy_from_slice(&cfg[i..i + n]);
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
                wr(dev, ctx, 0x16, 2, q);
                wr(dev, ctx, 0x18, 2, 128);
                wr(dev, ctx, 0x20, 8, desc);
                wr(dev, ctx, 0x28, 8, avail);
                wr(dev, ctx, 0x30, 8, used);
                wr(dev, ctx, 0x1C, 2, 1);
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
        put_desc(ctx.mem, 0x2000, 0, 0x8000, 12, VIRTQ_DESC_F_NEXT, 1);
        put_desc(ctx.mem, 0x2000, 1, 0x8100, frame.len() as u32, 0, 0);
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
            ctx.mem,
            0x1000,
            0,
            0x9000,
            12,
            VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE,
            1,
        );
        put_desc(ctx.mem, 0x1000, 1, 0x9100, 2048, VIRTQ_DESC_F_WRITE, 0);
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

    #[test]
    fn virtio_common_cfg_spec_offsets() {
        use rqem_core::{BusCtx, IrqRouter, MmioDevice};
        let path = std::env::temp_dir().join(format!("rqem-virtio-cfg-{}.img", std::process::id()));
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let backend = RawImage::open(&path).unwrap();
        let mut blk = VirtioBlkPci::new(Box::new(backend), false, "TEST");

        let (_slirp, handle) = rqem_net::Slirp::new(rqem_net::DEFAULT_GUEST_MAC);
        let mut net = VirtioNetPci::new(handle, rqem_net::DEFAULT_GUEST_MAC);

        let mut mem = GuestMemory::new(4096);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };

        // Check blk common_cfg offsets 0x10..=0x30
        blk.mmio_write(0x10, 2, 0x0002, &mut ctx);
        assert_eq!(blk.mmio_read(0x10, 2, &mut ctx), 0x0002, "blk msix_config");
        assert_eq!(blk.mmio_read(0x12, 2, &mut ctx), 1, "blk num_queues");
        blk.mmio_write(0x14, 1, 0x0F, &mut ctx);
        assert_eq!(blk.mmio_read(0x14, 1, &mut ctx), 0x0F, "blk device_status");
        assert_eq!(blk.mmio_read(0x15, 1, &mut ctx), 0, "blk config_generation");
        blk.mmio_write(0x16, 2, 0, &mut ctx);
        assert_eq!(blk.mmio_read(0x16, 2, &mut ctx), 0, "blk queue_select");
        blk.mmio_write(0x18, 2, 64, &mut ctx);
        assert_eq!(blk.mmio_read(0x18, 2, &mut ctx), 64, "blk queue_size");
        blk.mmio_write(0x1A, 2, 3, &mut ctx);
        assert_eq!(blk.mmio_read(0x1A, 2, &mut ctx), 3, "blk queue_msix_vector");
        blk.mmio_write(0x20, 8, 0x1000, &mut ctx);
        assert_eq!(blk.mmio_read(0x20, 8, &mut ctx), 0x1000, "blk queue_desc");
        blk.mmio_write(0x28, 8, 0x2000, &mut ctx);
        assert_eq!(blk.mmio_read(0x28, 8, &mut ctx), 0x2000, "blk queue_driver");
        blk.mmio_write(0x30, 8, 0x3000, &mut ctx);
        assert_eq!(blk.mmio_read(0x30, 8, &mut ctx), 0x3000, "blk queue_device");
        blk.mmio_write(0x1C, 2, 1, &mut ctx);
        assert_eq!(blk.mmio_read(0x1C, 2, &mut ctx), 1, "blk queue_enable");
        assert_eq!(blk.mmio_read(0x1E, 2, &mut ctx), 0, "blk queue_notify_off");
        // Reset via device_status = 0 clears queue addresses and MSI-X vectors.
        blk.mmio_write(0x14, 1, 0, &mut ctx);
        assert_eq!(
            blk.mmio_read(0x1C, 2, &mut ctx),
            0,
            "blk reset disables queue"
        );
        assert_eq!(blk.mmio_read(0x20, 8, &mut ctx), 0, "blk reset clears desc");
        assert_eq!(
            blk.mmio_read(0x10, 2, &mut ctx),
            0xFFFF,
            "blk reset msix_config"
        );
        assert_eq!(
            blk.mmio_read(0x1A, 2, &mut ctx),
            0xFFFF,
            "blk reset queue_msix"
        );
        // Enabling a queue with zero ring addresses must be ignored.
        blk.mmio_write(0x1C, 2, 1, &mut ctx);
        assert_eq!(
            blk.mmio_read(0x1C, 2, &mut ctx),
            0,
            "zero-addr queue stays disabled"
        );

        // Check net common_cfg offsets 0x10..=0x30 across both queues
        net.mmio_write(0x10, 2, 0x0001, &mut ctx);
        assert_eq!(net.mmio_read(0x10, 2, &mut ctx), 0x0001, "net msix_config");
        assert_eq!(net.mmio_read(0x12, 2, &mut ctx), 2, "net num_queues");
        net.mmio_write(0x14, 1, 0x07, &mut ctx);
        assert_eq!(net.mmio_read(0x14, 1, &mut ctx), 0x07, "net device_status");
        assert_eq!(net.mmio_read(0x15, 1, &mut ctx), 0, "net config_generation");
        net.mmio_write(0x16, 2, 1, &mut ctx);
        assert_eq!(net.mmio_read(0x16, 2, &mut ctx), 1, "net queue_select=1");
        net.mmio_write(0x18, 2, 32, &mut ctx);
        assert_eq!(net.mmio_read(0x18, 2, &mut ctx), 32, "net queue_size");
        net.mmio_write(0x1A, 2, 4, &mut ctx);
        assert_eq!(net.mmio_read(0x1A, 2, &mut ctx), 4, "net queue_msix_vector");
        net.mmio_write(0x20, 8, 0x4000, &mut ctx);
        assert_eq!(net.mmio_read(0x20, 8, &mut ctx), 0x4000, "net queue_desc");
        net.mmio_write(0x28, 8, 0x5000, &mut ctx);
        assert_eq!(net.mmio_read(0x28, 8, &mut ctx), 0x5000, "net queue_driver");
        net.mmio_write(0x30, 8, 0x6000, &mut ctx);
        assert_eq!(net.mmio_read(0x30, 8, &mut ctx), 0x6000, "net queue_device");
        net.mmio_write(0x1C, 2, 1, &mut ctx);
        assert_eq!(net.mmio_read(0x1C, 2, &mut ctx), 1, "net queue_enable");
        assert_eq!(net.mmio_read(0x1E, 2, &mut ctx), 1, "net queue_notify_off");
        net.mmio_write(0x14, 1, 0, &mut ctx);
        assert_eq!(
            net.mmio_read(0x1C, 2, &mut ctx),
            0,
            "net reset disables queue"
        );
        assert_eq!(net.mmio_read(0x20, 8, &mut ctx), 0, "net reset clears desc");
        assert_eq!(
            net.mmio_read(0x1A, 2, &mut ctx),
            0xFFFF,
            "net reset queue_msix"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn virtio_blk_handles_adversarial_descriptor_chains_safely() {
        use rqem_core::MmioDevice;
        let path = std::env::temp_dir().join(format!("rqem-vblk-fuzz-{}.img", std::process::id()));
        std::fs::write(&path, vec![0xAAu8; 4096]).unwrap();
        let backend = rqem_block::RawImage::open(&path).unwrap();
        let mut blk = VirtioBlkPci::new(Box::new(backend), false, "FUZZ");
        let mut mem = rqem_core::GuestMemory::new(64 * 1024);
        let mut irq = rqem_core::IrqRouter::default();
        let mut ctx = rqem_core::BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };

        // Configure queue 0: desc=0x1000, avail=0x2000, used=0x3000, size=8.
        blk.mmio_write(0x16, 2, 0, &mut ctx);
        blk.mmio_write(0x18, 2, 8, &mut ctx);
        blk.mmio_write(0x20, 8, 0x1000, &mut ctx);
        blk.mmio_write(0x28, 8, 0x2000, &mut ctx);
        blk.mmio_write(0x30, 8, 0x3000, &mut ctx);
        blk.mmio_write(0x1C, 2, 1, &mut ctx);

        // Desc 0: self-looping NEXT chain with huge length (must terminate safely, no OOM/panic).
        ctx.mem.write_uint(0x1000, 8, 0x4000).unwrap();
        ctx.mem.write_uint(0x1008, 4, u32::MAX as u64).unwrap();
        ctx.mem
            .write_uint(0x100C, 2, VIRTQ_DESC_F_NEXT as u64)
            .unwrap();
        ctx.mem.write_uint(0x100E, 2, 0).unwrap();

        // Desc 1: out-of-bounds GPA.
        ctx.mem
            .write_uint(0x1010, 8, 0xFFFF_FFFF_FFFF_0000)
            .unwrap();
        ctx.mem.write_uint(0x1018, 4, 512).unwrap();
        ctx.mem.write_uint(0x101C, 2, 0).unwrap();
        ctx.mem.write_uint(0x101E, 2, 0).unwrap();

        // Submit both heads (0 and 1) and notify.
        ctx.mem.write_uint(0x2002, 2, 2).unwrap();
        ctx.mem.write_uint(0x2004, 2, 0).unwrap();
        ctx.mem.write_uint(0x2006, 2, 1).unwrap();
        blk.mmio_write(0x1000, 2, 0, &mut ctx);

        let _ = std::fs::remove_file(path);
    }
}
