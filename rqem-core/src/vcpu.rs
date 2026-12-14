//! vCPU state.
//!
//! [`CpuRegs`] mirrors the architectural register file the interpreter in
//! `rqem-tcg` needs and the subset the WHPX backend seeds with
//! `WHvSetVirtualProcessorRegisters`. Segment registers are only seeded for
//! WHPX; the interpreter works on linear addresses in v0.1 (no paging).

/// Register indices into [`CpuRegs::gpr`], in `rex`-encoded order.
pub const RAX: usize = 0;
pub const RCX: usize = 1;
pub const RDX: usize = 2;
pub const RBX: usize = 3;
pub const RSP: usize = 4;
pub const RBP: usize = 5;
pub const RSI: usize = 6;
pub const RDI: usize = 7;
// R8..R15 are indices 8..16.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuRegs {
    pub gpr: [u64; 16],
    pub rip: u64,
    pub rflags: u64,
}

impl Default for CpuRegs {
    fn default() -> Self {
        Self {
            gpr: [0; 16],
            // x86 reset state: CS base 0xF0000, RIP offset 0xFFF0.
            rip: RESET_RIP_OFFSET,
            // Reserved bit 1 always reads as 1.
            rflags: 0x0002,
        }
    }
}

/// Linear address of the legacy reset vector (`F000:FFF0`).
pub const RESET_VECTOR_LINEAR: u64 = 0xFFFF0;
/// RIP *offset* to program into WHPX (`WHvX64RegisterRip` is CS-relative).
pub const RESET_RIP_OFFSET: u64 = 0xFFF0;
/// CS base at reset.
pub const RESET_CS_BASE: u64 = 0xF0000;

impl CpuRegs {
    pub fn rsp(&self) -> u64 {
        self.gpr[RSP]
    }
    pub fn set_rsp(&mut self, v: u64) {
        self.gpr[RSP] = v;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcpuState {
    Created,
    Running,
    Paused,
    Halted,
}

#[derive(Debug, Clone)]
pub struct Vcpu {
    pub id: u32,
    pub regs: CpuRegs,
    pub state: VcpuState,
}

impl Vcpu {
    pub fn new(id: u32) -> Self {
        Self {
            id,
            regs: CpuRegs::default(),
            state: VcpuState::Created,
        }
    }
}
