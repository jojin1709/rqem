//! Extended VirtIO 1.0 PCI devices:
//! - `Virtio9pPci` (`1AF4:1049`): 9P2000.L host shared folder device (`--share <dir>`).
//! - `VirtioSerialPci` (`1AF4:1043`): VirtIO-Serial / Guest Agent bidirectional channel.

use crate::virtio::VirtioQueue;
const VIRTIO_F_VERSION_1: u64 = 1 << 32;
use rqem_core::{BusCtx, GuestMemory, MmioDevice};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const VIRTIO_9P_F_MOUNT_TAG: u64 = 1 << 0;

// 9P2000.L message types
const P9_TSTATFS: u8 = 8;
const P9_TLOPEN: u8 = 12;
const P9_TGETATTR: u8 = 24;
const P9_TVERSION: u8 = 100;
const P9_TATTACH: u8 = 104;
const P9_RLERROR: u8 = 7;
const P9_TWALK: u8 = 110;
const P9_TREAD: u8 = 116;
const P9_TCLUNK: u8 = 120;

const EPERM: u32 = 1;
const ENOENT: u32 = 2;
const EIO: u32 = 5;
const EBADF: u32 = 9;
const EOPNOTSUPP: u32 = 95;

/// Minimal VirtIO 1.0 PCI CommonCfg state shared by `Virtio9pPci` and `VirtioSerialPci`.
struct CommonCfg {
    device_features: u64,
    device_feature_select: u32,
    driver_features: u64,
    driver_feature_select: u32,
    msix_config: u16,
    num_queues: u16,
    status: u8,
    config_generation: u8,
    queue_select: u16,
    queues: Vec<Option<VirtioQueue>>,
    q_size: Vec<u16>,
    q_enable: Vec<u16>,
    q_desc: Vec<u64>,
    q_avail: Vec<u64>,
    q_used: Vec<u64>,
    isr_pending: u8,
    irq_line: u8,
}

impl CommonCfg {
    fn new(device_features: u64, num_queues: u16, irq_line: u8) -> Self {
        let n = num_queues as usize;
        Self {
            device_features: device_features | VIRTIO_F_VERSION_1,
            device_feature_select: 0,
            driver_features: 0,
            driver_feature_select: 0,
            msix_config: 0xFFFF,
            num_queues,
            status: 0,
            config_generation: 0,
            queue_select: 0,
            queues: (0..n).map(|_| None).collect(),
            q_size: vec![64; n],
            q_enable: vec![0; n],
            q_desc: vec![0; n],
            q_avail: vec![0; n],
            q_used: vec![0; n],
            isr_pending: 0,
            irq_line,
        }
    }

    fn read(&mut self, off: u64, size: u8, dev_cfg: &[u8]) -> u64 {
        let qi = (self.queue_select as usize).min(self.queues.len().saturating_sub(1));
        match off {
            0x0000..0x1000 => match off {
                0x00 => self.device_feature_select as u64,
                0x04 => {
                    if self.device_feature_select == 0 {
                        self.device_features & 0xFFFF_FFFF
                    } else {
                        self.device_features >> 32
                    }
                }
                0x08 => self.driver_feature_select as u64,
                0x0C => {
                    if self.driver_feature_select == 0 {
                        self.driver_features & 0xFFFF_FFFF
                    } else {
                        self.driver_features >> 32
                    }
                }
                0x10 => self.msix_config as u64,
                0x12 => self.num_queues as u64,
                0x14 => self.status as u64,
                0x15 => self.config_generation as u64,
                0x16 => self.queue_select as u64,
                0x18 => self.q_size[qi] as u64,
                0x1A => 0xFFFF,
                0x1C => self.q_enable[qi] as u64,
                0x1E => self.queue_select as u64,
                0x20 => self.q_desc[qi] & 0xFFFF_FFFF,
                0x24 => self.q_desc[qi] >> 32,
                0x28 => self.q_avail[qi] & 0xFFFF_FFFF,
                0x2C => self.q_avail[qi] >> 32,
                0x30 => self.q_used[qi] & 0xFFFF_FFFF,
                0x34 => self.q_used[qi] >> 32,
                _ => 0,
            },
            0x2000..0x3000 => {
                let v = self.isr_pending as u64;
                self.isr_pending = 0;
                v
            }
            0x3000..0x4000 => {
                let rel = (off - 0x3000) as usize;
                let mut tmp = [0u8; 8];
                let n = (size as usize).min(8);
                for (i, b) in tmp.iter_mut().take(n).enumerate() {
                    *b = dev_cfg.get(rel + i).copied().unwrap_or(0);
                }
                u64::from_le_bytes(tmp)
            }
            _ => 0,
        }
    }

    fn write_common(&mut self, off: u64, val: u64) {
        let qi = (self.queue_select as usize).min(self.queues.len().saturating_sub(1));
        match off {
            0x00 => self.device_feature_select = val as u32,
            0x08 => self.driver_feature_select = val as u32,
            0x0C => {
                if self.driver_feature_select == 0 {
                    self.driver_features =
                        (self.driver_features & !0xFFFF_FFFF) | (val & 0xFFFF_FFFF);
                } else {
                    self.driver_features =
                        (self.driver_features & 0xFFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32);
                }
            }
            0x10 => self.msix_config = val as u16,
            0x14 => {
                self.status = val as u8;
                if self.status == 0 {
                    self.isr_pending = 0;
                    self.queues.fill(None);
                    self.q_enable.fill(0);
                }
            }
            0x16 => {
                if (val as usize) < self.queues.len() {
                    self.queue_select = val as u16;
                }
            }
            0x18 => self.q_size[qi] = (val as u16).clamp(1, 256),
            0x1C => {
                self.q_enable[qi] = val as u16;
                if val != 0 {
                    self.queues[qi] = Some(VirtioQueue::new(
                        self.q_size[qi],
                        self.q_desc[qi],
                        self.q_avail[qi],
                        self.q_used[qi],
                    ));
                }
            }
            0x20 => self.q_desc[qi] = (self.q_desc[qi] & !0xFFFF_FFFF) | (val & 0xFFFF_FFFF),
            0x24 => self.q_desc[qi] = (self.q_desc[qi] & 0xFFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32),
            0x28 => self.q_avail[qi] = (self.q_avail[qi] & !0xFFFF_FFFF) | (val & 0xFFFF_FFFF),
            0x2C => {
                self.q_avail[qi] = (self.q_avail[qi] & 0xFFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32)
            }
            0x30 => self.q_used[qi] = (self.q_used[qi] & !0xFFFF_FFFF) | (val & 0xFFFF_FFFF),
            0x34 => self.q_used[qi] = (self.q_used[qi] & 0xFFFF_FFFF) | ((val & 0xFFFF_FFFF) << 32),
            _ => {}
        }
    }
}

/// VirtIO 9P2000.L PCI device (`1AF4:1049`) sharing a host folder read-only/safely.
pub struct Virtio9pPci {
    cfg: CommonCfg,
    dev_cfg: Vec<u8>,
    root: PathBuf,
    fids: HashMap<u32, PathBuf>,
}

impl Virtio9pPci {
    pub fn new(root: PathBuf, mount_tag: &str) -> Self {
        let canonical = std::fs::canonicalize(&root).unwrap_or(root);
        let tag_bytes = mount_tag.as_bytes();
        let mut dev_cfg = Vec::with_capacity(2 + tag_bytes.len());
        dev_cfg.extend_from_slice(&(tag_bytes.len() as u16).to_le_bytes());
        dev_cfg.extend_from_slice(tag_bytes);
        Self {
            cfg: CommonCfg::new(VIRTIO_9P_F_MOUNT_TAG, 1, 10),
            dev_cfg,
            root: canonical,
            fids: HashMap::new(),
        }
    }

    fn resolve_child(&self, base: &Path, comp: &str) -> Result<PathBuf, u32> {
        if comp.is_empty() || comp == "." {
            return Ok(base.to_path_buf());
        }
        if comp == ".." || comp.contains('/') || comp.contains('\\') {
            return Err(EPERM);
        }
        let cand = base.join(comp);
        let canon = std::fs::canonicalize(&cand).map_err(|_| ENOENT)?;
        if !canon.starts_with(&self.root) {
            return Err(EPERM);
        }
        Ok(canon)
    }

    fn encode_qid(path: &Path) -> [u8; 13] {
        let mut qid = [0u8; 13];
        qid[0] = if path.is_dir() { 0x80 } else { 0x00 };
        let mut h: u64 = 0x5251_454D_3950_0001;
        for b in path.to_string_lossy().as_bytes() {
            h = h.wrapping_mul(1099511628211).wrapping_add(*b as u64);
        }
        qid[5..13].copy_from_slice(&h.to_le_bytes());
        qid
    }

    fn handle_9p_request(&mut self, req: &[u8]) -> Vec<u8> {
        if req.len() < 7 {
            return Self::err_reply(0, EIO);
        }
        let msg_type = req[4];
        let tag = u16::from_le_bytes([req[5], req[6]]);
        let body = &req[7..];

        match msg_type {
            P9_TVERSION => {
                let msize = if body.len() >= 4 {
                    u32::from_le_bytes(body[0..4].try_into().unwrap()).min(65536)
                } else {
                    8192
                };
                let ver = b"9P2000.L";
                let mut out = Vec::new();
                out.extend_from_slice(&msize.to_le_bytes());
                out.extend_from_slice(&(ver.len() as u16).to_le_bytes());
                out.extend_from_slice(ver);
                Self::wrap_reply(msg_type + 1, tag, &out)
            }
            P9_TATTACH if body.len() >= 8 => {
                let fid = u32::from_le_bytes(body[0..4].try_into().unwrap());
                self.fids.insert(fid, self.root.clone());
                let qid = Self::encode_qid(&self.root);
                Self::wrap_reply(msg_type + 1, tag, &qid)
            }
            P9_TWALK if body.len() >= 10 => {
                let fid = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let newfid = u32::from_le_bytes(body[4..8].try_into().unwrap());
                let nwname = u16::from_le_bytes(body[8..10].try_into().unwrap()) as usize;
                let Some(mut cur) = self.fids.get(&fid).cloned() else {
                    return Self::err_reply(tag, EBADF);
                };
                let mut pos = 10usize;
                let mut qids = Vec::new();
                for _ in 0..nwname.min(16) {
                    if pos + 2 > body.len() {
                        return Self::err_reply(tag, EIO);
                    }
                    let nlen = u16::from_le_bytes([body[pos], body[pos + 1]]) as usize;
                    pos += 2;
                    if pos + nlen > body.len() {
                        return Self::err_reply(tag, EIO);
                    }
                    let name = String::from_utf8_lossy(&body[pos..pos + nlen]);
                    pos += nlen;
                    match self.resolve_child(&cur, &name) {
                        Ok(next) => {
                            qids.extend_from_slice(&Self::encode_qid(&next));
                            cur = next;
                        }
                        Err(e) => return Self::err_reply(tag, e),
                    }
                }
                self.fids.insert(newfid, cur);
                let mut out = Vec::with_capacity(2 + qids.len());
                out.extend_from_slice(&((qids.len() / 13) as u16).to_le_bytes());
                out.extend_from_slice(&qids);
                Self::wrap_reply(msg_type + 1, tag, &out)
            }
            P9_TLOPEN if body.len() >= 4 => {
                let fid = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let Some(path) = self.fids.get(&fid) else {
                    return Self::err_reply(tag, EBADF);
                };
                let mut out = Vec::with_capacity(17);
                out.extend_from_slice(&Self::encode_qid(path));
                out.extend_from_slice(&4096u32.to_le_bytes()); // iounit
                Self::wrap_reply(msg_type + 1, tag, &out)
            }
            P9_TREAD if body.len() >= 16 => {
                let fid = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let offset = u64::from_le_bytes(body[4..12].try_into().unwrap());
                let count =
                    u32::from_le_bytes(body[12..16].try_into().unwrap()).min(32768) as usize;
                let Some(path) = self.fids.get(&fid) else {
                    return Self::err_reply(tag, EBADF);
                };
                let Ok(mut f) = File::open(path) else {
                    return Self::err_reply(tag, EIO);
                };
                if f.seek(SeekFrom::Start(offset)).is_err() {
                    return Self::err_reply(tag, EIO);
                }
                let mut data = vec![0u8; count];
                let n = f.read(&mut data).unwrap_or(0);
                data.truncate(n);
                let mut out = Vec::with_capacity(4 + n);
                out.extend_from_slice(&(n as u32).to_le_bytes());
                out.extend_from_slice(&data);
                Self::wrap_reply(msg_type + 1, tag, &out)
            }
            P9_TGETATTR if body.len() >= 4 => {
                let fid = u32::from_le_bytes(body[0..4].try_into().unwrap());
                let Some(path) = self.fids.get(&fid) else {
                    return Self::err_reply(tag, EBADF);
                };
                let meta = std::fs::metadata(path);
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let mode: u32 = if path.is_dir() { 0o040755 } else { 0o100644 };
                let mut out = vec![0u8; 152];
                out[0..8].copy_from_slice(&0x07FFu64.to_le_bytes()); // valid mask
                out[8..21].copy_from_slice(&Self::encode_qid(path));
                out[21..25].copy_from_slice(&mode.to_le_bytes());
                out[53..61].copy_from_slice(&size.to_le_bytes());
                out[61..69].copy_from_slice(&4096u64.to_le_bytes());
                Self::wrap_reply(msg_type + 1, tag, &out)
            }
            P9_TCLUNK if body.len() >= 4 => {
                let fid = u32::from_le_bytes(body[0..4].try_into().unwrap());
                self.fids.remove(&fid);
                Self::wrap_reply(msg_type + 1, tag, &[])
            }
            P9_TSTATFS => {
                let mut out = vec![0u8; 72];
                out[0..4].copy_from_slice(&0x0102_1997u32.to_le_bytes()); // V9FS_MAGIC
                out[4..8].copy_from_slice(&4096u32.to_le_bytes());
                Self::wrap_reply(msg_type + 1, tag, &out)
            }
            _ => Self::err_reply(tag, EOPNOTSUPP),
        }
    }

    fn wrap_reply(msg_type: u8, tag: u16, body: &[u8]) -> Vec<u8> {
        let len = (7 + body.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_le_bytes());
        out.push(msg_type);
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(body);
        out
    }

    fn err_reply(tag: u16, ecode: u32) -> Vec<u8> {
        Self::wrap_reply(P9_RLERROR, tag, &ecode.to_le_bytes())
    }

    fn process_queue(&mut self, mem: &mut GuestMemory) -> usize {
        let Some(mut q) = self.cfg.queues[0].take() else {
            return 0;
        };
        let heads = q.available_heads(mem);
        let mut done = 0usize;
        for head in heads {
            q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
            let mut req_buf = Vec::new();
            let mut out_segs = Vec::new();
            let mut idx = Some(head);
            let mut steps = 0usize;
            while let Some(i) = idx {
                steps += 1;
                if steps > 64 {
                    break;
                }
                let Some(d) = q.read_desc(mem, i) else {
                    break;
                };
                if (d.flags & 2) == 0 {
                    let mut tmp = vec![0u8; d.len.min(65536) as usize];
                    if mem.read_bytes(d.addr, &mut tmp).is_ok() {
                        req_buf.extend_from_slice(&tmp);
                    }
                } else {
                    out_segs.push((d.addr, d.len as usize));
                }
                idx = if (d.flags & 1) != 0 {
                    Some(d.next)
                } else {
                    None
                };
            }

            let resp = self.handle_9p_request(&req_buf);
            let mut written = 0usize;
            for (addr, cap) in out_segs {
                if written >= resp.len() {
                    break;
                }
                let take = (resp.len() - written).min(cap);
                if mem
                    .write_bytes(addr, &resp[written..written + take])
                    .is_ok()
                {
                    written += take;
                }
            }
            q.push_used(mem, head, written as u32);
            done += 1;
        }
        self.cfg.queues[0] = Some(q);
        done
    }
}

impl MmioDevice for Virtio9pPci {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        self.cfg.read(off, size, &self.dev_cfg)
    }

    fn mmio_write(&mut self, off: u64, _size: u8, val: u64, ctx: &mut BusCtx<'_>) {
        match off {
            0x0000..0x1000 => self.cfg.write_common(off, val),
            0x1000..0x2000 if val as u16 == 0 && self.process_queue(ctx.mem) > 0 => {
                self.cfg.isr_pending |= 1;
                ctx.irq.raise(self.cfg.irq_line);
            }
            _ => {}
        }
    }
}

/// Shared bidirectional channel for `VirtioSerialPci` guest-agent traffic.
#[derive(Default)]
pub struct VirtioSerialChannel {
    pub host_to_guest: VecDeque<u8>,
    pub guest_to_host: VecDeque<u8>,
}

/// VirtIO-Serial PCI device (`1AF4:1043`, queues: 0=RX, 1=TX).
pub struct VirtioSerialPci {
    cfg: CommonCfg,
    dev_cfg: [u8; 8],
    channel: Arc<Mutex<VirtioSerialChannel>>,
}

impl VirtioSerialPci {
    pub fn new(channel: Arc<Mutex<VirtioSerialChannel>>) -> Self {
        let mut dev_cfg = [0u8; 8];
        dev_cfg[0..2].copy_from_slice(&80u16.to_le_bytes()); // cols
        dev_cfg[2..4].copy_from_slice(&25u16.to_le_bytes()); // rows
        dev_cfg[4..8].copy_from_slice(&1u32.to_le_bytes()); // max_nr_ports
        Self {
            cfg: CommonCfg::new(0, 2, 11),
            dev_cfg,
            channel,
        }
    }

    fn drain_tx(&mut self, mem: &mut GuestMemory) -> usize {
        let Some(mut q) = self.cfg.queues[1].take() else {
            return 0;
        };
        let heads = q.available_heads(mem);
        let mut done = 0usize;
        for head in heads {
            q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
            if let Some(d) = q.read_desc(mem, head) {
                let mut buf = vec![0u8; d.len.min(4096) as usize];
                if mem.read_bytes(d.addr, &mut buf).is_ok() {
                    let mut ch = self.channel.lock().unwrap();
                    ch.guest_to_host.extend(buf);
                }
            }
            q.push_used(mem, head, 0);
            done += 1;
        }
        self.cfg.queues[1] = Some(q);
        done
    }

    fn fill_rx(&mut self, mem: &mut GuestMemory) -> usize {
        let Some(mut q) = self.cfg.queues[0].take() else {
            return 0;
        };
        let heads = q.available_heads(mem);
        let mut done = 0usize;
        for head in heads {
            if self.channel.lock().unwrap().host_to_guest.is_empty() {
                break;
            }
            q.last_avail_idx = q.last_avail_idx.wrapping_add(1);
            let mut written = 0u32;
            if let Some(d) = q.read_desc(mem, head) {
                if (d.flags & 2) != 0 {
                    let mut ch = self.channel.lock().unwrap();
                    let n = ch.host_to_guest.len().min(d.len as usize);
                    let data: Vec<u8> = ch.host_to_guest.drain(..n).collect();
                    if mem.write_bytes(d.addr, &data).is_ok() {
                        written = n as u32;
                    }
                }
            }
            q.push_used(mem, head, written);
            done += 1;
        }
        self.cfg.queues[0] = Some(q);
        done
    }
}

impl MmioDevice for VirtioSerialPci {
    fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        if self.fill_rx(ctx.mem) > 0 {
            self.cfg.isr_pending |= 1;
            ctx.irq.raise(self.cfg.irq_line);
        }
    }

    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        self.cfg.read(off, size, &self.dev_cfg)
    }

    fn mmio_write(&mut self, off: u64, _size: u8, val: u64, ctx: &mut BusCtx<'_>) {
        match off {
            0x0000..0x1000 => self.cfg.write_common(off, val),
            0x1000..0x2000 => {
                let qidx = val as u16;
                let raised = if qidx == 1 {
                    self.drain_tx(ctx.mem) > 0
                } else if qidx == 0 {
                    self.fill_rx(ctx.mem) > 0
                } else {
                    false
                };
                if raised {
                    self.cfg.isr_pending |= 1;
                    ctx.irq.raise(self.cfg.irq_line);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::IrqRouter;

    #[test]
    fn virtio_9p_version_attach_walk_read_and_traversal_blocked() {
        let dir = std::env::temp_dir().join("rqem_9p_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), b"hello-from-host").unwrap();

        let mut dev = Virtio9pPci::new(dir.clone(), "rqem-share");
        // Config space exposes tag_len + "rqem-share"
        let mut ram = GuestMemory::new(0x1000);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            mem: &mut ram,
            irq: &mut irq,
        };
        assert_eq!(dev.mmio_read(0x3000, 2, &mut ctx), 10);

        // Tversion
        let mut tv = vec![0, 0, 0, 0, P9_TVERSION, 1, 0];
        tv.extend_from_slice(&8192u32.to_le_bytes());
        let rv = dev.handle_9p_request(&tv);
        assert_eq!(rv[4], P9_TVERSION + 1);

        // Tattach fid=1
        let mut ta = vec![0, 0, 0, 0, P9_TATTACH, 2, 0];
        ta.extend_from_slice(&1u32.to_le_bytes());
        ta.extend_from_slice(&u32::MAX.to_le_bytes());
        let ra = dev.handle_9p_request(&ta);
        assert_eq!(ra[4], P9_TATTACH + 1);

        // Twalk traversal attempt ".." -> EPERM
        let mut tw_bad = vec![0, 0, 0, 0, P9_TWALK, 3, 0];
        tw_bad.extend_from_slice(&1u32.to_le_bytes());
        tw_bad.extend_from_slice(&2u32.to_le_bytes());
        tw_bad.extend_from_slice(&1u16.to_le_bytes());
        tw_bad.extend_from_slice(&2u16.to_le_bytes());
        tw_bad.extend_from_slice(b"..");
        let r_bad = dev.handle_9p_request(&tw_bad);
        assert_eq!(r_bad[4], P9_RLERROR);

        // Twalk "hello.txt" -> Tread
        let mut tw_ok = vec![0, 0, 0, 0, P9_TWALK, 4, 0];
        tw_ok.extend_from_slice(&1u32.to_le_bytes());
        tw_ok.extend_from_slice(&2u32.to_le_bytes());
        tw_ok.extend_from_slice(&1u16.to_le_bytes());
        tw_ok.extend_from_slice(&9u16.to_le_bytes());
        tw_ok.extend_from_slice(b"hello.txt");
        let r_ok = dev.handle_9p_request(&tw_ok);
        assert_eq!(r_ok[4], P9_TWALK + 1);

        let mut tr = vec![0, 0, 0, 0, P9_TREAD, 5, 0];
        tr.extend_from_slice(&2u32.to_le_bytes());
        tr.extend_from_slice(&0u64.to_le_bytes());
        tr.extend_from_slice(&64u32.to_le_bytes());
        let r_read = dev.handle_9p_request(&tr);
        assert_eq!(r_read[4], P9_TREAD + 1);
        assert_eq!(&r_read[11..], b"hello-from-host");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtio_serial_channel_tx_rx_roundtrip() {
        let ch = Arc::new(Mutex::new(VirtioSerialChannel::default()));
        let mut serial = VirtioSerialPci::new(Arc::clone(&ch));
        let mut ram = GuestMemory::new(0x10_000);
        let mut irq = IrqRouter::default();

        // Setup RX queue (q0) at 0x1000..0x3000
        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            serial.mmio_write(0x16, 2, 0, &mut ctx);
            serial.mmio_write(0x20, 4, 0x1000, &mut ctx);
            serial.mmio_write(0x28, 4, 0x2000, &mut ctx);
            serial.mmio_write(0x30, 4, 0x3000, &mut ctx);
            serial.mmio_write(0x1C, 2, 1, &mut ctx);
        }

        // Descriptor 0: writeable buffer at 0x4000, len 32
        ram.write_uint(0x1000, 8, 0x4000).unwrap();
        ram.write_uint(0x1008, 4, 32).unwrap();
        ram.write_uint(0x100C, 2, 2).unwrap(); // WRITE
        ram.write_uint(0x2000, 2, 0).unwrap();
        ram.write_uint(0x2002, 2, 1).unwrap(); // idx = 1
        ram.write_uint(0x2004, 2, 0).unwrap(); // head = 0

        ch.lock().unwrap().host_to_guest.extend(b"ping-guest");
        {
            let mut ctx = BusCtx {
                mem: &mut ram,
                irq: &mut irq,
            };
            serial.tick(&mut ctx);
        }
        let mut out = [0u8; 10];
        ram.read_bytes(0x4000, &mut out).unwrap();
        assert_eq!(&out, b"ping-guest");
    }
}
