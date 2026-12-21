//! Pure-Rust Software TPM 2.0 Command Response Buffer (CRB) MMIO device.
//!
//! Mapped at `0xFED4_0000..0xFED4_5000` (Locality 0). Implements the TCG PC
//! Client Platform TPM Profile (PTP) CRB registers and core TPM 2.0 commands:
//! `Startup`, `Shutdown`, `SelfTest`, `GetCapability`, `PCR_Read`,
//! `PCR_Extend` (with pure-Rust SHA-256), and `GetRandom`.

use rqem_core::{BusCtx, MmioDevice};

pub const TPM_CRB_BASE: u64 = 0xFED4_0000;
pub const TPM_CRB_SIZE: u64 = 0x5000;

const CRB_DATA_OFF: usize = 0x0080;
const CRB_DATA_SIZE: usize = 0x0F80; // 3968 bytes

const TPM2_ST_NO_SESSIONS: u16 = 0x8001;
const TPM2_RC_SUCCESS: u32 = 0x0000_0000;
const TPM2_RC_COMMAND_CODE: u32 = 0x0000_0143;
const TPM2_RC_VALUE: u32 = 0x0000_0084;

const TPM2_CC_SELF_TEST: u32 = 0x0000_0143;
const TPM2_CC_STARTUP: u32 = 0x0000_0144;
const TPM2_CC_SHUTDOWN: u32 = 0x0000_0145;
const TPM2_CC_GET_CAPABILITY: u32 = 0x0000_017A;
const TPM2_CC_GET_RANDOM: u32 = 0x0000_017B;
const TPM2_CC_PCR_READ: u32 = 0x0000_017E;
const TPM2_CC_PCR_EXTEND: u32 = 0x0000_0182;

const TPM_CAP_PCRS: u32 = 0x0000_0005;
const TPM_CAP_TPM_PROPERTIES: u32 = 0x0000_0006;

/// Pure-Rust SHA-256 for `TPM2_CC_PCR_Extend`.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        let vals = [a, b, c, d, e, f, g, hh];
        for (hv, v) in h.iter_mut().zip(vals) {
            *hv = hv.wrapping_add(v);
        }
    }
    let mut out = [0u8; 32];
    for (i, hv) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&hv.to_be_bytes());
    }
    out
}

pub struct Tpm2Crb {
    loc_state: u32,
    loc_sts: u32,
    ctrl_req: u32,
    ctrl_sts: u32,
    ctrl_cancel: u32,
    ctrl_start: u32,
    data: Vec<u8>,
    pcrs: [[u8; 32]; 24],
    rng_seq: u64,
}

impl Default for Tpm2Crb {
    fn default() -> Self {
        Self::new()
    }
}

impl Tpm2Crb {
    pub fn new() -> Self {
        Self {
            // tpmEstablished=1, locAssigned=1, tpmRegValidSts=1
            loc_state: 0x83,
            loc_sts: 0x01,
            ctrl_req: 0,
            ctrl_sts: 0,
            ctrl_cancel: 0,
            ctrl_start: 0,
            data: vec![0u8; CRB_DATA_SIZE],
            pcrs: [[0u8; 32]; 24],
            rng_seq: 0x5251_454D_5450_4D32,
        }
    }

    fn write_resp(&mut self, rc: u32, payload: &[u8]) {
        let total = 10 + payload.len();
        if total > self.data.len() {
            return;
        }
        self.data[0..2].copy_from_slice(&TPM2_ST_NO_SESSIONS.to_be_bytes());
        self.data[2..6].copy_from_slice(&(total as u32).to_be_bytes());
        self.data[6..10].copy_from_slice(&rc.to_be_bytes());
        if !payload.is_empty() {
            self.data[10..10 + payload.len()].copy_from_slice(payload);
        }
    }

    fn execute_command(&mut self) {
        if self.data.len() < 10 {
            return;
        }
        let cmd_size = u32::from_be_bytes(self.data[2..6].try_into().unwrap()) as usize;
        let cc = u32::from_be_bytes(self.data[6..10].try_into().unwrap());
        if !(10..=self.data.len()).contains(&cmd_size) {
            self.write_resp(TPM2_RC_VALUE, &[]);
            return;
        }
        let body = self.data[10..cmd_size].to_vec();

        match cc {
            TPM2_CC_STARTUP => {
                if body.len() >= 2 && u16::from_be_bytes([body[0], body[1]]) == 0 {
                    // TPM_SU_CLEAR: reset PCRs 0..16
                    for p in &mut self.pcrs[..16] {
                        p.fill(0);
                    }
                }
                self.write_resp(TPM2_RC_SUCCESS, &[]);
            }
            TPM2_CC_SHUTDOWN | TPM2_CC_SELF_TEST => {
                self.write_resp(TPM2_RC_SUCCESS, &[]);
            }
            TPM2_CC_GET_CAPABILITY => {
                if body.len() < 12 {
                    self.write_resp(TPM2_RC_VALUE, &[]);
                    return;
                }
                let cap = u32::from_be_bytes(body[0..4].try_into().unwrap());
                let prop = u32::from_be_bytes(body[4..8].try_into().unwrap());
                let mut resp = Vec::new();
                resp.push(0); // moreData = NO
                resp.extend_from_slice(&cap.to_be_bytes());
                match cap {
                    TPM_CAP_PCRS => {
                        // TPML_PCR_SELECTION: count=1, SHA256 (0x000B), sizeofSelect=3, 24 bits set
                        resp.extend_from_slice(&1u32.to_be_bytes());
                        resp.extend_from_slice(&0x000Bu16.to_be_bytes());
                        resp.push(3);
                        resp.extend_from_slice(&[0xFF, 0xFF, 0xFF]);
                    }
                    TPM_CAP_TPM_PROPERTIES => {
                        // Return requested property or TPM_PT_FAMILY_INDICATOR ("2.0\0")
                        let (pt, val) = match prop {
                            0x100 => (0x100u32, u32::from_be_bytes(*b"2.0\0")),
                            0x112 => (0x112u32, 24u32), // TPM_PT_PCR_COUNT
                            other => (other, 0u32),
                        };
                        resp.extend_from_slice(&1u32.to_be_bytes());
                        resp.extend_from_slice(&pt.to_be_bytes());
                        resp.extend_from_slice(&val.to_be_bytes());
                    }
                    _ => {
                        resp.extend_from_slice(&0u32.to_be_bytes());
                    }
                }
                self.write_resp(TPM2_RC_SUCCESS, &resp);
            }
            TPM2_CC_PCR_READ => {
                // Parse first TPMS_PCR_SELECTION (count, alg, size, bitmap)
                if body.len() < 10 {
                    self.write_resp(TPM2_RC_VALUE, &[]);
                    return;
                }
                let pcr_idx = body[7..10]
                    .iter()
                    .enumerate()
                    .find_map(|(byte_i, &b)| {
                        if b != 0 {
                            Some(byte_i * 8 + b.trailing_zeros() as usize)
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0)
                    .min(23);
                let mut resp = Vec::new();
                resp.extend_from_slice(&1u32.to_be_bytes()); // pcrUpdateCounter
                resp.extend_from_slice(&1u32.to_be_bytes()); // pcrSelectionOut.count
                resp.extend_from_slice(&0x000Bu16.to_be_bytes()); // SHA256
                resp.push(3);
                let mut sel = [0u8; 3];
                sel[pcr_idx / 8] = 1 << (pcr_idx % 8);
                resp.extend_from_slice(&sel);
                resp.extend_from_slice(&1u32.to_be_bytes()); // digests.count
                resp.extend_from_slice(&32u16.to_be_bytes()); // digest.size
                resp.extend_from_slice(&self.pcrs[pcr_idx]);
                self.write_resp(TPM2_RC_SUCCESS, &resp);
            }
            TPM2_CC_PCR_EXTEND => {
                // Body starts with TPML_DIGEST_VALUES after handle+auth; support simple raw extend
                // Handle (4) + AuthSize (4) + ... or direct digest at end
                if body.len() < 36 {
                    self.write_resp(TPM2_RC_VALUE, &[]);
                    return;
                }
                let pcr_idx = (u32::from_be_bytes(body[0..4].try_into().unwrap()) as usize).min(23);
                let digest_start = body.len() - 32;
                let mut buf = [0u8; 64];
                buf[..32].copy_from_slice(&self.pcrs[pcr_idx]);
                buf[32..].copy_from_slice(&body[digest_start..]);
                self.pcrs[pcr_idx] = sha256(&buf);
                self.write_resp(TPM2_RC_SUCCESS, &[]);
            }
            TPM2_CC_GET_RANDOM => {
                if body.len() < 2 {
                    self.write_resp(TPM2_RC_VALUE, &[]);
                    return;
                }
                let n = (u16::from_be_bytes([body[0], body[1]]) as usize).min(64);
                let mut resp = Vec::with_capacity(2 + n);
                resp.extend_from_slice(&(n as u16).to_be_bytes());
                for _ in 0..n {
                    self.rng_seq = self
                        .rng_seq
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    resp.push((self.rng_seq >> 32) as u8);
                }
                self.write_resp(TPM2_RC_SUCCESS, &resp);
            }
            _ => {
                self.write_resp(TPM2_RC_COMMAND_CODE, &[]);
            }
        }
    }
}

impl MmioDevice for Tpm2Crb {
    fn mmio_read(&mut self, offset: u64, size: u8, _ctx: &mut BusCtx<'_>) -> u64 {
        let off = offset as usize;
        if off >= CRB_DATA_OFF && off + (size as usize) <= CRB_DATA_OFF + CRB_DATA_SIZE {
            let rel = off - CRB_DATA_OFF;
            let mut b = [0u8; 8];
            let n = (size as usize).min(8);
            b[..n].copy_from_slice(&self.data[rel..rel + n]);
            return u64::from_le_bytes(b);
        }
        let val: u32 = match off {
            0x0000 => self.loc_state,
            0x0008 => 0,
            0x000C => self.loc_sts,
            0x0030 => 0x0000_0001, // INTF_ID: CRB interface (type 1)
            0x0034 => 0x0000_0000,
            0x0040 => self.ctrl_req,
            0x0044 => self.ctrl_sts,
            0x0048 => self.ctrl_cancel,
            0x004C => self.ctrl_start,
            0x0058 => CRB_DATA_SIZE as u32,
            0x005C => (TPM_CRB_BASE as u32) + CRB_DATA_OFF as u32,
            0x0060 => 0,
            0x0064 => CRB_DATA_SIZE as u32,
            0x0068 => (TPM_CRB_BASE as u32) + CRB_DATA_OFF as u32,
            0x006C => 0,
            _ => 0,
        };
        let shift = (off & 3) * 8;
        (val >> shift) as u64
    }

    fn mmio_write(&mut self, offset: u64, size: u8, val: u64, _ctx: &mut BusCtx<'_>) {
        let off = offset as usize;
        if off >= CRB_DATA_OFF && off + (size as usize) <= CRB_DATA_OFF + CRB_DATA_SIZE {
            let rel = off - CRB_DATA_OFF;
            let bytes = val.to_le_bytes();
            let n = (size as usize).min(8);
            self.data[rel..rel + n].copy_from_slice(&bytes[..n]);
            return;
        }
        match off {
            0x0008 => {
                // LOC_CTRL: requestUse (bit 0) / relinquish (bit 1)
                if val & 1 != 0 {
                    self.loc_state |= 0x02; // locAssigned
                    self.loc_sts |= 0x01;
                } else if val & 2 != 0 {
                    self.loc_state &= !0x02;
                }
            }
            0x0040 => {
                // CRB_CTRL_REQ: cmdReady (bit 0) / goIdle (bit 1)
                self.ctrl_req = 0;
            }
            0x0048 => self.ctrl_cancel = val as u32,
            0x004C if (val & 1) != 0 => {
                self.execute_command();
                self.ctrl_start = 0; // Completed synchronously
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rqem_core::{GuestMemory, IrqRouter};

    fn run_cmd(tpm: &mut Tpm2Crb, cmd: &[u8]) -> Vec<u8> {
        let mut ram = GuestMemory::new(0x1000);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            mem: &mut ram,
            irq: &mut irq,
        };
        for (i, &b) in cmd.iter().enumerate() {
            tpm.mmio_write(CRB_DATA_OFF as u64 + i as u64, 1, b as u64, &mut ctx);
        }
        tpm.mmio_write(0x004C, 4, 1, &mut ctx);
        assert_eq!(tpm.mmio_read(0x004C, 4, &mut ctx), 0);
        let resp_len = u32::from_be_bytes(tpm.data[2..6].try_into().unwrap()) as usize;
        tpm.data[..resp_len].to_vec()
    }

    #[test]
    fn tpm2_crb_locality_and_startup_self_test() {
        let mut tpm = Tpm2Crb::new();
        let mut ram = GuestMemory::new(0x1000);
        let mut irq = IrqRouter::default();
        let mut ctx = BusCtx {
            mem: &mut ram,
            irq: &mut irq,
        };
        assert_eq!(tpm.mmio_read(0x0030, 4, &mut ctx) & 0xF, 1);

        // TPM2_CC_Startup(TPM_SU_CLEAR = 0)
        let mut startup = vec![0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x44, 0, 0];
        let resp = run_cmd(&mut tpm, &startup);
        assert_eq!(&resp[6..10], &[0, 0, 0, 0]);

        // TPM2_CC_SelfTest
        startup[2..6].copy_from_slice(&11u32.to_be_bytes());
        startup[6..10].copy_from_slice(&TPM2_CC_SELF_TEST.to_be_bytes());
        startup[10] = 1;
        let resp2 = run_cmd(&mut tpm, &startup[..11]);
        assert_eq!(&resp2[6..10], &[0, 0, 0, 0]);
    }

    #[test]
    fn tpm2_crb_get_capability_and_pcr_extend_read() {
        let mut tpm = Tpm2Crb::new();
        // GetCapability(TPM_CAP_TPM_PROPERTIES, prop=0x100, count=1)
        let mut get_cap = Vec::new();
        get_cap.extend_from_slice(&TPM2_ST_NO_SESSIONS.to_be_bytes());
        get_cap.extend_from_slice(&22u32.to_be_bytes());
        get_cap.extend_from_slice(&TPM2_CC_GET_CAPABILITY.to_be_bytes());
        get_cap.extend_from_slice(&TPM_CAP_TPM_PROPERTIES.to_be_bytes());
        get_cap.extend_from_slice(&0x100u32.to_be_bytes());
        get_cap.extend_from_slice(&1u32.to_be_bytes());
        let resp = run_cmd(&mut tpm, &get_cap);
        assert_eq!(&resp[6..10], &[0, 0, 0, 0]);
        assert_eq!(&resp[23..27], b"2.0\0");

        // Extend PCR 0 with 32 bytes of 0xAA, then read PCR 0
        let mut ext = Vec::new();
        ext.extend_from_slice(&TPM2_ST_NO_SESSIONS.to_be_bytes());
        ext.extend_from_slice(&46u32.to_be_bytes());
        ext.extend_from_slice(&TPM2_CC_PCR_EXTEND.to_be_bytes());
        ext.extend_from_slice(&0u32.to_be_bytes()); // PCR 0
        ext.extend_from_slice(&[0xAA; 32]);
        let r_ext = run_cmd(&mut tpm, &ext);
        assert_eq!(&r_ext[6..10], &[0, 0, 0, 0]);

        let mut read_pcr = Vec::new();
        read_pcr.extend_from_slice(&TPM2_ST_NO_SESSIONS.to_be_bytes());
        read_pcr.extend_from_slice(&20u32.to_be_bytes());
        read_pcr.extend_from_slice(&TPM2_CC_PCR_READ.to_be_bytes());
        read_pcr.extend_from_slice(&1u32.to_be_bytes()); // count=1
        read_pcr.extend_from_slice(&0x000Bu16.to_be_bytes()); // SHA256
        read_pcr.push(3);
        read_pcr.extend_from_slice(&[0x01, 0x00, 0x00]); // PCR 0
        let r_read = run_cmd(&mut tpm, &read_pcr);
        assert_eq!(&r_read[6..10], &[0, 0, 0, 0]);
        assert_ne!(&r_read[r_read.len() - 32..], &[0u8; 32]);
    }
}
