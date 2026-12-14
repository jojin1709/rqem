//! Intel ICH AC97 audio controller (`8086:2415`, class 040100) subset +
//! host audio sinks (cpal WASAPI on Windows, null fallback).
//!
//! Register model follows `qemu-master/hw/audio/ac97.c` / Intel ICH AC97:
//! - BAR0 (IO `0xE000`): AC97 mixer registers (codec regs, u16 lanes).
//! - BAR1 (MMIO): bus-master registers — playback (PO) at `0x10`,
//!   capture (PI) at `0x00` (stored only in v0.1), global control/status
//!   at `0x20/0x24`.
//! - Playback DMA: the device `tick` walks the guest BDL (32 entries,
//!   addr/len-in-frames/flags), reads s16 stereo PCM from guest RAM and
//!   pushes samples to the sink; IOC flags raise IRQ5 and set SR bits.
//! - Host sink: `cpal` output stream at the device's preferred format
//!   (48 kHz stereo s16 requested), falling back to a counting null sink
//!   when no device/format is available (headless/CI safe).

use rqem_core::{BusCtx, MmioDevice, PioDevice};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const AC97_IO_BAR_ADDR: u16 = 0xE000;
pub const AC97_IRQ: u8 = 5;

// Bus-master register offsets (BAR1).
const PI_BDBAR: u64 = 0x00;
const PI_CIV: u64 = 0x04;
const PI_LVI: u64 = 0x05;
const PI_SR: u64 = 0x06;
const PI_PICB: u64 = 0x08;
const PI_PCR: u64 = 0x0A;
const PO_BDBAR: u64 = 0x10;
const PO_CIV: u64 = 0x14;
const PO_LVI: u64 = 0x15;
#[allow(dead_code)]
const PO_SR: u64 = 0x16;
const PO_PICB: u64 = 0x18;
const PO_PCR: u64 = 0x1A;
const GLOB_CNT: u64 = 0x20;
const GLOB_STS: u64 = 0x24;

const SR_DCH: u16 = 0x0002; // DMA controller halted
const SR_IOC: u16 = 0x0008; // interrupt on completion
const PCR_RUN: u8 = 0x02;

pub trait AudioSink: Send {
    fn push_samples(&mut self, samples: &[i16]);
    fn name(&self) -> &str;
}

/// Counting sink for headless runs and tests.
#[derive(Default)]
pub struct NullSink {
    pub samples: Arc<AtomicU64>,
}

impl NullSink {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn counting() -> (Self, Arc<AtomicU64>) {
        let c = Arc::new(AtomicU64::new(0));
        (
            Self {
                samples: Arc::clone(&c),
            },
            c,
        )
    }
}

impl AudioSink for NullSink {
    fn push_samples(&mut self, samples: &[i16]) {
        self.samples
            .fetch_add(samples.len() as u64, Ordering::Relaxed);
    }
    fn name(&self) -> &str {
        "null"
    }
}

/// WASAPI output sink via cpal.
pub struct CpalSink {
    ring: Arc<Mutex<VecDeque<i16>>>,
    label: String,
}

impl CpalSink {
    pub fn try_new() -> Result<Self, String> {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| "no default output device".to_string())?;
        let device_name = device.name().map_err(|e| e.to_string())?;
        // Host default format is often F32; explicitly negotiate an I16
        // config (48 kHz preferred) from the device's supported ranges.
        let mut chosen: Option<cpal::SupportedStreamConfig> = None;
        let ranges = device
            .supported_output_configs()
            .map_err(|e| format!("supported_output_configs: {e}"))?
            .collect::<Vec<_>>();
        for range in &ranges {
            if range.sample_format() != cpal::SampleFormat::I16 {
                continue;
            }
            if let Some(cfg) = range.try_with_sample_rate(cpal::SampleRate(48_000)) {
                chosen = Some(cfg);
                break;
            }
        }
        if chosen.is_none() {
            for range in &ranges {
                if range.sample_format() == cpal::SampleFormat::I16 {
                    chosen = range.try_with_sample_rate(range.min_sample_rate());
                    break;
                }
            }
        }
        let supported = chosen.ok_or_else(|| "no I16 output config supported".to_string())?;
        let config: cpal::StreamConfig = supported.into();
        let ring: Arc<Mutex<VecDeque<i16>>> = Arc::new(Mutex::new(VecDeque::with_capacity(48_000)));
        let ring_cb = Arc::clone(&ring);
        let stream = device
            .build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let mut q = ring_cb.lock().unwrap();
                    for s in data.iter_mut() {
                        *s = q.pop_front().unwrap_or(0);
                    }
                },
                |e| eprintln!("[rqem-audio] cpal stream error: {e}"),
                None,
            )
            .map_err(|e| format!("build stream: {e}"))?;
        stream.play().map_err(|e| format!("play stream: {e}"))?;
        // cpal::Stream is !Send (WASAPI COM threading rules). The sink must
        // be movable into the device (shared with the vCPU thread), so we
        // deliberately leak the stream handle: it keeps playing for the
        // process lifetime while push_samples only touches the ring.
        std::mem::forget(stream);
        Ok(Self {
            ring,
            label: device_name,
        })
    }
}

impl AudioSink for CpalSink {
    fn push_samples(&mut self, samples: &[i16]) {
        let mut q = self.ring.lock().unwrap();
        // Bound the ring (~2 s of audio): drop oldest on overflow rather
        // than growing without limit when the guest outruns the device.
        if q.len() > 48_000 * 2 {
            let drop_n = q.len() - 48_000;
            q.drain(..drop_n);
        }
        q.extend(samples.iter().copied());
    }
    fn name(&self) -> &str {
        &self.label
    }
}

pub type SharedSink = Arc<Mutex<dyn AudioSink>>;

pub struct Ac97State {
    /// Mixer register space (IO BAR0), byte lanes.
    pub mixer: [u8; 256],
    // Playback channel.
    po_bdl: u32,
    po_civ: u8,
    po_lvi: u8,
    po_sr: u16,
    po_picb: u16,
    po_pcr: u8,
    // Capture channel (stored registers only in v0.1).
    pi_bdl: u32,
    pi_civ: u8,
    pi_lvi: u8,
    pi_sr: u16,
    pi_picb: u16,
    pi_pcr: u8,
    glob_cnt: u32,
    pub sink: SharedSink,
    pub irq_line: u8,
}

impl Ac97State {
    pub fn new(sink: SharedSink) -> Self {
        let mut s = Self {
            mixer: [0; 256],
            po_bdl: 0,
            po_civ: 0,
            po_lvi: 0,
            po_sr: SR_DCH,
            po_picb: 0,
            po_pcr: 0,
            pi_bdl: 0,
            pi_civ: 0,
            pi_lvi: 0,
            pi_sr: SR_DCH,
            pi_picb: 0,
            pi_pcr: 0,
            glob_cnt: 0,
            sink,
            irq_line: AC97_IRQ,
        };
        // Codec ID registers (read via mixer port): AD1980-ish values.
        s.mixer_write16(0x00, 0x8384);
        s.mixer_write16(0x02, 0x7600);
        // Master volume muted-ish default 0x8000 (left/right muted at 0dB? stored as-is).
        s.mixer_write16(0x04, 0x8000);
        s
    }

    fn mixer_write16(&mut self, off: usize, v: u16) {
        self.mixer[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn mixer_read16(&self, off: usize) -> u16 {
        u16::from_le_bytes([self.mixer[off], self.mixer[off + 1]])
    }

    fn consume_playback(&mut self, ctx: &mut BusCtx<'_>) {
        if self.po_pcr & PCR_RUN == 0 {
            self.po_sr |= SR_DCH;
            return;
        }
        self.po_sr &= !SR_DCH;
        let mut raise = false;
        let mut consumed_any = false;
        for _ in 0..32 {
            if self.po_civ == self.po_lvi.wrapping_add(1) & 0x1F {
                break;
            }
            let entry_addr = self.po_bdl as u64 + (self.po_civ as u64) * 8;
            let Ok(buf_addr) = ctx.mem.read_uint(entry_addr, 4) else {
                break;
            };
            let Ok(frames) = ctx.mem.read_uint(entry_addr + 4, 2) else {
                break;
            };
            let Ok(flags) = ctx.mem.read_uint(entry_addr + 6, 2) else {
                break;
            };
            // BDL length is in frames (stereo s16 samples pairs); clamp to sane bounds.
            let frames = (frames as usize).min(4096);
            let byte_len = frames * 4;
            if byte_len > 0 {
                let mut pcm = vec![0u8; byte_len];
                if ctx.mem.read_bytes(buf_addr, &mut pcm).is_ok() {
                    let mut samples = Vec::with_capacity(byte_len / 2);
                    for c in pcm.as_chunks::<2>().0 {
                        samples.push(i16::from_le_bytes([c[0], c[1]]));
                    }
                    self.sink.lock().unwrap().push_samples(&samples);
                    consumed_any = true;
                }
            }
            self.po_picb = 0; // whole buffer consumed synchronously
            if flags & 0x8000 != 0 {
                // IOC: interrupt on completion
                self.po_sr |= SR_IOC;
                raise = true;
            }
            self.po_civ = (self.po_civ + 1) & 0x1F;
        }
        if raise {
            ctx.irq.raise(self.irq_line);
        }
        let _ = consumed_any;
    }

    fn bm_read(&self, off: u64, size: u8) -> u64 {
        let aligned = off & !3;
        let dword: u32 = match aligned {
            PI_BDBAR => self.pi_bdl,
            x if x == PO_BDBAR => self.po_bdl,
            GLOB_CNT => self.glob_cnt,
            GLOB_STS => 0x0300_0000, // primary+secondary codec ready (bits 24/25)
            _ => {
                // Byte/halfword registers packed into dwords.
                let mut v: u32 = 0;
                // CIV/LVI/SR/PCR area (PI at 0x04.., PO at 0x14..)
                if aligned == PI_CIV & !3 || aligned == 0x04 {
                    v = (self.pi_civ as u32)
                        | ((self.pi_lvi as u32) << 8)
                        | ((self.pi_sr as u32) << 16);
                }
                if aligned == 0x14 {
                    v = (self.po_civ as u32)
                        | ((self.po_lvi as u32) << 8)
                        | ((self.po_sr as u32) << 16);
                }
                if aligned == 0x08 {
                    v = (self.pi_picb as u32) | ((self.pi_pcr as u32) << 16);
                }
                if aligned == 0x18 {
                    v = (self.po_picb as u32) | ((self.po_pcr as u32) << 16);
                }
                v
            }
        };
        let shift = ((off & 3) as u32) * 8;
        ((dword >> shift) as u64)
            & match size {
                1 => 0xFF,
                2 => 0xFFFF,
                _ => 0xFFFF_FFFF,
            }
    }

    fn bm_write(&mut self, off: u64, size: u8, val: u64) {
        let aligned = off & !3;
        let lane = ((off & 3) as u32) * 8;
        let mask: u32 = (match size {
            1 => 0xFFu32,
            2 => 0xFFFF,
            _ => 0xFFFF_FFFF,
        }) << lane;
        let v32 = (val as u32) << lane;
        let merge = |cur: u32, m: u32, v: u32| (cur & !m) | (v & m);
        match aligned {
            PI_BDBAR => self.pi_bdl = merge(self.pi_bdl, mask, v32),
            PO_BDBAR => self.po_bdl = merge(self.po_bdl, mask, v32),
            GLOB_CNT => self.glob_cnt = merge(self.glob_cnt, mask, v32),
            0x04 => {
                // CIV @0x04 (ro), LVI @0x05, SR u16 @0x06.
                if off == 0x05 {
                    self.pi_lvi = val as u8;
                } else if off == 0x06 {
                    let bits = val as u16;
                    if bits & SR_IOC != 0 {
                        self.pi_sr &= !SR_IOC;
                    }
                }
            }
            0x08 => {
                // PICB u16 @0x08, PCR u8 @0x0A (lane 2 of this dword).
                if off == 0x0A {
                    self.pi_pcr = val as u8;
                } else {
                    self.pi_picb = merge(self.pi_picb as u32, mask, v32) as u16;
                }
            }
            0x14 => {
                // CIV @0x14 (ro), LVI @0x15, SR u16 @0x16 (IOC is W1C).
                if off == 0x15 {
                    self.po_lvi = val as u8;
                } else if off == 0x16 {
                    let bits = val as u16;
                    if bits & SR_IOC != 0 {
                        self.po_sr &= !SR_IOC;
                    }
                }
            }
            0x18 => {
                // PICB u16 @0x18, PCR u8 @0x1A (lane 2).
                if off == 0x1A {
                    self.po_pcr = val as u8;
                    if val as u8 & 0x01 != 0 {
                        self.po_civ = 0;
                        self.po_sr = SR_DCH;
                    }
                } else {
                    self.po_picb = merge(self.po_picb as u32, mask, v32) as u16;
                }
            }
            _ => {}
        }
        let _ = (
            PI_CIV, PI_LVI, PI_SR, PI_PICB, PI_PCR, PO_CIV, PO_LVI, PO_PICB, PO_PCR,
        );
    }
}

/// BAR1 (memory) bus-master register handler.
pub struct Ac97BmBar {
    pub state: Arc<Mutex<Ac97State>>,
}

impl MmioDevice for Ac97BmBar {
    fn mmio_read(&mut self, off: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        self.state.lock().unwrap().bm_read(off, size)
    }
    fn mmio_write(&mut self, off: u64, size: u8, val: u64, _ctx: &mut BusCtx<'_>) {
        self.state.lock().unwrap().bm_write(off, size, val);
    }
    fn tick(&mut self, ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap();
        st.consume_playback(ctx);
    }
}

/// BAR0 (IO) mixer register handler at the pre-assigned port base.
pub struct Ac97MixerPort {
    pub state: Arc<Mutex<Ac97State>>,
    pub base: u16,
}

impl PioDevice for Ac97MixerPort {
    fn pio_read(&mut self, port: u16, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let st = self.state.lock().unwrap();
        let off = (port - self.base) as usize;
        if off + 1 >= 256 {
            return 0xFF;
        }
        let v = st.mixer_read16(off & !1);
        let shift = ((off & 1) * 8) as u32;
        ((v >> shift) as u64)
            & match size {
                1 => 0xFF,
                _ => 0xFFFF,
            }
    }
    fn pio_write(&mut self, port: u16, size: u8, value: u64, _ctx: &mut BusCtx<'_>) {
        let mut st = self.state.lock().unwrap();
        let off = (port - self.base) as usize;
        if off + 1 >= 256 {
            return;
        }
        let aligned = off & !1;
        let lane = (off & 1) as u32;
        let cur = st.mixer_read16(aligned);
        let mask: u16 = (match size {
            1 => 0xFFu16,
            _ => 0xFFFF,
        }) << (lane * 8);
        let new = (cur & !mask) | (((value as u16) << (lane * 8)) & mask);
        st.mixer_write16(aligned, new);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::{GuestMemory, IrqRouter};

    #[test]
    fn ac97_playback_consumes_bdl_into_sink() {
        let (null, counter) = NullSink::counting();
        let state = Arc::new(Mutex::new(Ac97State::new(Arc::new(Mutex::new(null)))));
        let mut mem = GuestMemory::new(1024 * 1024);
        let mut irq = IrqRouter::default();
        irq.set_mask(AC97_IRQ, false);
        let mut ctx = BusCtx {
            irq: &mut irq,
            mem: &mut mem,
        };
        // BDL at 0x10000: entry0 -> PCM at 0x20000, 4 frames, IOC set.
        ctx.mem.write_uint(0x10000, 4, 0x20000).unwrap();
        ctx.mem.write_uint(0x10004, 2, 4).unwrap();
        ctx.mem.write_uint(0x10006, 2, 0x8000).unwrap();
        let pcm: [i16; 8] = [100, -200, 300, -400, 500, -600, 700, -800];
        for (i, s) in pcm.iter().enumerate() {
            ctx.mem
                .write_uint(0x20000 + (i * 2) as u64, 2, (*s as u16) as u64)
                .unwrap();
        }
        let mut bm = Ac97BmBar {
            state: Arc::clone(&state),
        };
        // BDBAR=0x10000 (PO at 0x10), LVI=0 (0x15 low byte lane0 of 0x14),
        // PCR run bit (0x1A -> lane... PCR is byte at 0x1A: write size1).
        bm.mmio_write(PO_BDBAR, 4, 0x10000, &mut ctx);
        bm.mmio_write(PO_LVI, 1, 0, &mut ctx);
        bm.mmio_write(PO_PCR, 1, PCR_RUN as u64, &mut ctx);
        bm.tick(&mut ctx);
        assert_eq!(
            counter.load(Ordering::Relaxed),
            8,
            "4 frames stereo = 8 samples"
        );
        // CIV advanced to 1; IOC status set; IRQ5 raised.
        assert_eq!(bm.mmio_read(PO_CIV, 1, &mut ctx), 1);
        assert_ne!(bm.mmio_read(PO_SR, 2, &mut ctx) & SR_IOC as u64, 0);
        assert_eq!(ctx.irq.acknowledge(), Some((AC97_IRQ, 0x0D)));
        // Second tick with run bit still set but no entries left: no-op.
        bm.tick(&mut ctx);
        assert_eq!(counter.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn null_sink_headless_no_panic() {
        let mut s = NullSink::new();
        s.push_samples(&[1, 2, 3]);
        assert_eq!(s.samples.load(Ordering::Relaxed), 3);
        assert_eq!(s.name(), "null");
    }
}
