//! Windows Hypervisor Platform backend.
//!
//! Partition/VP lifecycle mirrors QEMU's `target/i386/whpx/whpx-all.c`
//! (`whpx_init`, `whpx_vcpu_init`, the run loop in `whpx_cpu_thread_fn`):
//! create partition → set `ProcessorCount` + xAPIC emulation properties →
//! `WHvSetupPartition` → create VP0 → map guest RAM → seed reset registers →
//! `WHvRunVirtualProcessor` loop servicing exits.
//!
//! Divergences from QEMU, by design:
//! - I/O-port and MMIO exits are emulated by Microsoft's WHPX emulator
//!   (`WHvEmulatorTryIoEmulation` / `TryMmioEmulation`) with callbacks into
//!   the Rust [`Machine`], instead of QEMU's built-in x86 instruction
//!   emulator (`target/i386/emulate/`). The callbacks here are the entire
//!   "device model" boundary — no BQL, no C.
//! - CPUID exits (only taken if the partition enables them) are answered
//!   with `WHvGetVirtualProcessorCpuidOutput`.
//! - MSR exits fall back to a small store; register-backed MSRs (EFER,
//!   KernelGSBase) are forwarded to WHPX register writes.

#![cfg(target_os = "windows")]
#![allow(unused_unsafe)] // FFI call sites wrap liberally; the windows crate fns are already `unsafe`

use crate::{HypervisorBackend, RunOptions, RunStats};
use rqem_core::vcpu::{RESET_CS_BASE, RESET_RIP_OFFSET};
use rqem_core::Machine;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::HRESULT;
use windows::Win32::System::Hypervisor::*;

// WHV_EMULATOR_*_ACCESS_INFO.Direction values (WinHvEmulation.h):
// 0 = device read (IN / memory read), 1 = device write (OUT / memory write).
const DIR_READ: u8 = 0;
const DIR_WRITE: u8 = 1;

const VP0: u32 = 0;

/// Cheap availability probe: create + delete a partition.
pub fn probe() -> (bool, String) {
    match unsafe { WHvCreatePartition() } {
        Ok(p) => {
            let _ = unsafe { WHvDeletePartition(p) };
            (true, "WHvCreatePartition succeeded".to_string())
        }
        Err(e) => (false, format!("WHvCreatePartition failed: {e:?}")),
    }
}

/// Cancel a blocked `WHvRunVirtualProcessor` from another thread.
/// `handle` is the raw partition handle from [`HypervisorBackend::cancel_handle`].
pub fn cancel_partition(handle: u64) {
    if handle == 0 {
        return;
    }
    let p = WHV_PARTITION_HANDLE(handle as isize);
    for vp in 0..16u32 {
        let _ = unsafe { WHvCancelRunVirtualProcessor(p, vp, 0) };
    }
}

/// Wake a halted VP (QEMU `whpx_vcpu_kick_out_of_hlt`): cancel the run and
/// clear `HaltSuspend` in the InternalActivityState register, which is what
/// actually unsuspends a VP parked in HLT. Cancel alone does not wake it
/// (observed: exits stop entirely after the guest HLTs in SeaBIOS `yield`).
pub fn kick_partition(handle: u64) {
    if handle == 0 {
        return;
    }
    let p = WHV_PARTITION_HANDLE(handle as isize);
    let mut value = WHV_REGISTER_VALUE::default();
    let name = WHvRegisterInternalActivityState;
    if unsafe { WHvGetVirtualProcessorRegisters(p, VP0, &name, 1, &mut value) }.is_ok() {
        let bits = unsafe { value.InternalActivity.AsUINT64 };
        // Bitfield order (WinHvPlatformDefs.h): StartupSuspend:1,
        // HaltSuspend:1, IdleSuspend:1.
        if bits & 0b010 != 0 {
            unsafe {
                value.InternalActivity.AsUINT64 = bits & !0b010;
            }
            let _ = unsafe { WHvSetVirtualProcessorRegisters(p, VP0, &name, 1, &value) };
        }
    }
    cancel_partition(handle);
}

struct EmuCtx {
    partition: WHV_PARTITION_HANDLE,
    vp_index: u32,
    machine: *mut Machine,
    verbose: bool,
    log_left: u32,
    /// Incremented on every emulator-driven register writeback; used to
    /// detect "emulator executed the instruction despite reporting
    /// unhandled" so fallbacks don't execute it twice.
    set_regs_count: u32,
}

// SAFETY: EmuCtx lives on the stack of `WhpxBackend::run` for the whole run;
// the emulator only calls back into it from the vCPU thread executing
// WHvRunVirtualProcessor on that same stack. `machine` outlives the run.
unsafe fn ctx_mut<'a>(p: *const c_void) -> &'a mut EmuCtx {
    &mut *(p as *mut EmuCtx)
}

unsafe extern "system" fn io_callback(
    context: *const c_void,
    ioaccess: *mut WHV_EMULATOR_IO_ACCESS_INFO,
) -> HRESULT {
    let ctx = unsafe { ctx_mut(context) };
    let info = unsafe { &mut *ioaccess };
    let machine = unsafe { &mut *ctx.machine };
    if ctx.verbose && ctx.log_left > 0 {
        ctx.log_left -= 1;
        eprintln!(
            "[rqem-whpx] io dir={} port={:#x} size={}",
            info.Direction, info.Port, info.AccessSize
        );
    }
    match info.Direction {
        DIR_READ => {
            let v = machine.pio_read(info.Port, info.AccessSize as u8);
            let mask = size_mask(info.AccessSize);
            info.Data = (v as u32) & mask;
        }
        DIR_WRITE => {
            let v = info.Data as u64;
            machine.pio_write(info.Port, info.AccessSize as u8, v);
        }
        _ => return HRESULT(0x8000_4001u32 as i32),
    }
    HRESULT(0)
}

unsafe extern "system" fn memory_callback(
    context: *const c_void,
    memoryaccess: *mut WHV_EMULATOR_MEMORY_ACCESS_INFO,
) -> HRESULT {
    let ctx = unsafe { ctx_mut(context) };
    let info = unsafe { &mut *memoryaccess };
    let machine = unsafe { &mut *ctx.machine };
    let size = info.AccessSize;
    if size == 0 || size > 8 {
        return HRESULT(0x8000_4001u32 as i32);
    }
    if ctx.verbose && ctx.log_left > 0 {
        ctx.log_left -= 1;
        eprintln!(
            "[rqem-whpx] mmio dir={} gpa={:#x} size={}",
            info.Direction, info.GpaAddress, size
        );
    }
    match info.Direction {
        DIR_READ => {
            let v = machine.mmio_read(info.GpaAddress, size);
            let bytes = v.to_le_bytes();
            info.Data[..size as usize].copy_from_slice(&bytes[..size as usize]);
        }
        DIR_WRITE => {
            let mut tmp = [0u8; 8];
            tmp[..size as usize].copy_from_slice(&info.Data[..size as usize]);
            let v = u64::from_le_bytes(tmp);
            if !machine.mmio_write(info.GpaAddress, size, v) {
                return HRESULT(0x8000_4002u32 as i32);
            }
        }
        _ => return HRESULT(0x8000_4001u32 as i32),
    }
    HRESULT(0)
}

unsafe extern "system" fn get_regs_callback(
    context: *const c_void,
    registernames: *const WHV_REGISTER_NAME,
    registercount: u32,
    registervalues: *mut WHV_REGISTER_VALUE,
) -> HRESULT {
    let ctx = unsafe { ctx_mut(context) };
    if ctx.verbose && ctx.log_left > 0 {
        let names = unsafe { std::slice::from_raw_parts(registernames, registercount as usize) };
        eprintln!(
            "[rqem-whpx] emu get_regs count={} names={:?}",
            registercount,
            names.iter().map(|n| n.0).collect::<Vec<_>>()
        );
    }
    match unsafe {
        WHvGetVirtualProcessorRegisters(
            ctx.partition,
            ctx.vp_index,
            registernames,
            registercount,
            registervalues,
        )
    } {
        Ok(()) => HRESULT(0),
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn set_regs_callback(
    context: *const c_void,
    registernames: *const WHV_REGISTER_NAME,
    registercount: u32,
    registervalues: *const WHV_REGISTER_VALUE,
) -> HRESULT {
    let ctx = unsafe { ctx_mut(context) };
    ctx.set_regs_count += 1;
    match unsafe {
        WHvSetVirtualProcessorRegisters(
            ctx.partition,
            ctx.vp_index,
            registernames,
            registercount,
            registervalues,
        )
    } {
        Ok(()) => HRESULT(0),
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn translate_callback(
    context: *const c_void,
    gva: u64,
    translateflags: WHV_TRANSLATE_GVA_FLAGS,
    translationresult: *mut WHV_TRANSLATE_GVA_RESULT_CODE,
    gpa: *mut u64,
) -> HRESULT {
    let ctx = unsafe { ctx_mut(context) };
    if ctx.verbose && ctx.log_left > 0 {
        eprintln!("[rqem-whpx] emu translate gva={gva:#x}");
    }
    // Check CR0.PG: when paging is enabled, translate via WHvTranslateGva;
    // otherwise use the v0.1 identity map.
    let mut cr0_val = WHV_REGISTER_VALUE::default();
    let cr0_name = WHvX64RegisterCr0;
    if unsafe {
        WHvGetVirtualProcessorRegisters(ctx.partition, ctx.vp_index, &cr0_name, 1, &mut cr0_val)
    }
    .is_ok()
        && (unsafe { cr0_val.Reg64 } & 0x8000_0000) != 0
    {
        let mut res = WHV_TRANSLATE_GVA_RESULT::default();
        let mut out_gpa = 0u64;
        return match unsafe {
            WHvTranslateGva(
                ctx.partition,
                ctx.vp_index,
                gva,
                translateflags,
                &mut res,
                &mut out_gpa,
            )
        } {
            Ok(()) => {
                unsafe {
                    *gpa = out_gpa;
                    *translationresult = res.ResultCode;
                }
                HRESULT(0)
            }
            Err(e) => e.code(),
        };
    }
    unsafe {
        *gpa = gva;
        *translationresult = WHvTranslateGvaResultSuccess;
    }
    HRESULT(0)
}

fn size_mask(size: u16) -> u32 {
    match size {
        1 => 0xFF,
        2 => 0xFFFF,
        _ => 0xFFFF_FFFF,
    }
}

fn reg_u64(name: WHV_REGISTER_NAME, value: u64) -> (WHV_REGISTER_NAME, WHV_REGISTER_VALUE) {
    let mut v = WHV_REGISTER_VALUE::default();
    unsafe {
        v.Reg64 = value;
    }
    (name, v)
}

fn reg_segment(
    name: WHV_REGISTER_NAME,
    base: u64,
    limit: u32,
    selector: u16,
    attributes: u16,
) -> (WHV_REGISTER_NAME, WHV_REGISTER_VALUE) {
    let mut v = WHV_REGISTER_VALUE::default();
    unsafe {
        v.Segment.Base = base;
        v.Segment.Limit = limit;
        v.Segment.Selector = selector;
        v.Segment.Anonymous.Attributes = attributes;
    }
    (name, v)
}

fn set_regs_vp(
    partition: WHV_PARTITION_HANDLE,
    vp: u32,
    regs: &[(WHV_REGISTER_NAME, WHV_REGISTER_VALUE)],
) -> Result<(), String> {
    let names: Vec<WHV_REGISTER_NAME> = regs.iter().map(|(n, _)| *n).collect();
    let values: Vec<WHV_REGISTER_VALUE> = regs.iter().map(|(_, v)| *v).collect();
    unsafe {
        WHvSetVirtualProcessorRegisters(
            partition,
            vp,
            names.as_ptr(),
            names.len() as u32,
            values.as_ptr(),
        )
    }
    .map_err(|e| format!("WHvSetVirtualProcessorRegisters(vp={vp}) failed: {e:?}"))
}

fn get_regs_vp(
    partition: WHV_PARTITION_HANDLE,
    vp: u32,
    names: &[WHV_REGISTER_NAME],
) -> Result<Vec<WHV_REGISTER_VALUE>, String> {
    let mut values = vec![WHV_REGISTER_VALUE::default(); names.len()];
    unsafe {
        WHvGetVirtualProcessorRegisters(
            partition,
            vp,
            names.as_ptr(),
            names.len() as u32,
            values.as_mut_ptr(),
        )
    }
    .map_err(|e| format!("WHvGetVirtualProcessorRegisters(vp={vp}) failed: {e:?}"))?;
    Ok(values)
}

fn set_regs(
    partition: WHV_PARTITION_HANDLE,
    regs: &[(WHV_REGISTER_NAME, WHV_REGISTER_VALUE)],
) -> Result<(), String> {
    set_regs_vp(partition, VP0, regs)
}

fn get_regs(
    partition: WHV_PARTITION_HANDLE,
    names: &[WHV_REGISTER_NAME],
) -> Result<Vec<WHV_REGISTER_VALUE>, String> {
    get_regs_vp(partition, VP0, names)
}

pub struct WhpxBackend {
    partition: WHV_PARTITION_HANDLE,
    emulator: *mut c_void,
    cpu_count: u8,
    msr_store: HashMap<u32, u64>,
}

// SAFETY: the partition/emulator handles are only *used* on the vCPU thread
// that runs `run()` (plus a raw-value read for `cancel_handle`, which only
// copies the integer handle). Moving the backend between threads (tokio's
// blocking pool) does not create aliasing because no run is active while
// the value moves.
unsafe impl Send for WhpxBackend {}

impl WhpxBackend {
    pub fn new() -> Result<Self, String> {
        Self::new_with_cpus(1)
    }

    pub fn new_with_cpus(cpu_count: u8) -> Result<Self, String> {
        let cpu_count = cpu_count.clamp(1, 16);
        let partition = unsafe { WHvCreatePartition() }.map_err(|e| {
            format!("WHvCreatePartition failed: {e:?} (is the HypervisorPlatform feature enabled?)")
        })?;

        let setup = |partition| -> Result<*mut c_void, String> {
            // ProcessorCount (must be set before WHvSetupPartition).
            let mut prop = WHV_PARTITION_PROPERTY::default();
            unsafe {
                prop.ProcessorCount = cpu_count as u32;
            }
            unsafe {
                WHvSetPartitionProperty(
                    partition,
                    WHvPartitionPropertyCodeProcessorCount,
                    &prop as *const _ as *const c_void,
                    4,
                )
            }
            .map_err(|e| format!("set ProcessorCount: {e:?}"))?;

            // xAPIC emulation in-kernel (LAPIC accesses don't exit).
            let mut prop2 = WHV_PARTITION_PROPERTY::default();
            unsafe {
                prop2.LocalApicEmulationMode = WHvX64LocalApicEmulationModeXApic;
            }
            unsafe {
                WHvSetPartitionProperty(
                    partition,
                    WHvPartitionPropertyCodeLocalApicEmulationMode,
                    &prop2 as *const _ as *const c_void,
                    4,
                )
            }
            .map_err(|e| format!("set LocalApicEmulationMode: {e:?}"))?;

            unsafe { WHvSetupPartition(partition) }
                .map_err(|e| format!("WHvSetupPartition failed: {e:?}"))?;

            for vp in 0..cpu_count as u32 {
                unsafe { WHvCreateVirtualProcessor(partition, vp, 0) }
                    .map_err(|e| format!("WHvCreateVirtualProcessor(vp={vp}) failed: {e:?}"))?;
            }

            // Instruction emulator with callbacks into the Rust Machine.
            let callbacks = WHV_EMULATOR_CALLBACKS {
                Size: std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
                Reserved: 0,
                WHvEmulatorIoPortCallback: Some(io_callback),
                WHvEmulatorMemoryCallback: Some(memory_callback),
                WHvEmulatorGetVirtualProcessorRegisters: Some(get_regs_callback),
                WHvEmulatorSetVirtualProcessorRegisters: Some(set_regs_callback),
                WHvEmulatorTranslateGvaPage: Some(translate_callback),
            };
            let mut emulator: *mut c_void = std::ptr::null_mut();
            unsafe { WHvEmulatorCreateEmulator(&callbacks, &mut emulator) }
                .map_err(|e| format!("WHvEmulatorCreateEmulator failed: {e:?}"))?;
            Ok(emulator)
        };

        match setup(partition) {
            Ok(emulator) => Ok(Self {
                partition,
                emulator,
                cpu_count,
                msr_store: HashMap::new(),
            }),
            Err(e) => {
                let _ = unsafe { WHvDeletePartition(partition) };
                Err(e)
            }
        }
    }

    fn map_guest_memory(&self, machine: &Machine) -> Result<(), String> {
        // WHV_MAP_GPA_RANGE_FLAGS bits: Read=1, Write=2, Execute=4.
        let flags = WHV_MAP_GPA_RANGE_FLAGS(1 | 2 | 4);
        unsafe {
            WHvMapGpaRange(
                self.partition,
                machine.memory.as_ptr() as *const c_void,
                0,
                machine.ram_size(),
                flags,
            )
        }
        .map_err(|e| format!("WHvMapGpaRange(RAM) failed: {e:?}"))?;

        // Carved holes (legacy VGA window): unmap so accesses exit to the
        // emulator/MMIO router instead of landing in RAM.
        for (base, len) in machine.memory_holes() {
            if let Err(e) = unsafe { WHvUnmapGpaRange(self.partition, *base, *len) } {
                eprintln!("[rqem-whpx] warning: unmap hole {base:#x}+{len:#x} failed: {e:?}");
            }
        }

        // i440FX firmware alias window at the top of 4 GiB.
        if let Some((alias_gpa, ram_offset, len)) = machine.bios_alias {
            if len % 0x1000 == 0 {
                let host_ptr = unsafe { machine.memory.as_ptr().add(ram_offset as usize) };
                if let Err(e) = unsafe {
                    WHvMapGpaRange(
                        self.partition,
                        host_ptr as *const c_void,
                        alias_gpa,
                        len,
                        WHV_MAP_GPA_RANGE_FLAGS(1 | 4), // Read|Execute
                    )
                } {
                    // Non-fatal: SeaBIOS also runs via the legacy 0xC0000 alias.
                    eprintln!(
                        "[rqem-whpx] warning: BIOS alias map at {alias_gpa:#x} failed: {e:?}"
                    );
                }
            }
        }
        if let Some(flash) = &machine.uefi_flash {
            unsafe {
                WHvMapGpaRange(
                    self.partition,
                    flash.data.as_ptr() as *const c_void,
                    flash.base_gpa,
                    flash.data.size(),
                    WHV_MAP_GPA_RANGE_FLAGS(1 | 4), // Read|Execute
                )
            }
            .map_err(|e| {
                format!(
                    "WHvMapGpaRange(UEFI flash @ {:#x}) failed: {e:?}",
                    flash.base_gpa
                )
            })?;
        }
        if let Some(vars) = &machine.uefi_vars {
            unsafe {
                WHvMapGpaRange(
                    self.partition,
                    vars.data.as_ptr() as *const c_void,
                    vars.base_gpa,
                    vars.data.size(),
                    WHV_MAP_GPA_RANGE_FLAGS(1 | 2), // Read|Write
                )
            }
            .map_err(|e| {
                format!(
                    "WHvMapGpaRange(UEFI vars @ {:#x}) failed: {e:?}",
                    vars.base_gpa
                )
            })?;
        }
        if let Some(fb) = &machine.vga_fb {
            unsafe {
                WHvMapGpaRange(
                    self.partition,
                    fb.data.as_ptr() as *const c_void,
                    fb.base_gpa,
                    fb.data.size(),
                    WHV_MAP_GPA_RANGE_FLAGS(1 | 2), // Read|Write
                )
            }
            .map_err(|e| format!("WHvMapGpaRange(VGA FB @ {:#x}) failed: {e:?}", fb.base_gpa))?;
        }
        Ok(())
    }

    fn seed_reset_registers(&self, cs_base: u64, verbose: bool) -> Result<(), String> {
        self.seed_reset_registers_vp(VP0, cs_base, verbose)
    }

    fn seed_reset_registers_vp(&self, vp: u32, cs_base: u64, verbose: bool) -> Result<(), String> {
        // Segment attribute packs (WHV_X64_SEGMENT_REGISTER bitfield order:
        // type|nonsystem|dpl|present|reserved|available|long|default|granularity):
        // code, 16-bit: type=0xB, nonsystem=1, present=1 -> 0x9B
        // data, 16-bit: type=0x3, nonsystem=1, present=1 -> 0x93
        let regs = vec![
            reg_u64(WHvX64RegisterRip, RESET_RIP_OFFSET),
            reg_u64(WHvX64RegisterRsp, 0x9_0000),
            reg_u64(WHvX64RegisterRax, 0),
            reg_u64(WHvX64RegisterRbx, 0),
            reg_u64(WHvX64RegisterRcx, 0),
            reg_u64(WHvX64RegisterRdx, 0),
            reg_u64(WHvX64RegisterRsi, 0),
            reg_u64(WHvX64RegisterRdi, 0),
            reg_u64(WHvX64RegisterRbp, 0),
            reg_u64(WHvX64RegisterRflags, 0x0002),
            reg_segment(WHvX64RegisterCs, cs_base, 0xFFFF, 0xF000, 0x9B),
            reg_segment(WHvX64RegisterSs, 0, 0xFFFF, 0x0000, 0x93),
        ];
        set_regs_vp(self.partition, vp, &regs)?;
        if vp > 0 {
            // Park APs in StartupSuspend until BSP sends INIT-SIPI-SIPI via LAPIC ICR.
            let mut act = WHV_REGISTER_VALUE::default();
            unsafe {
                act.InternalActivity.AsUINT64 = 1;
            }
            set_regs_vp(
                self.partition,
                vp,
                &[(WHvRegisterInternalActivityState, act)],
            )?;
        }
        if verbose && vp == VP0 {
            let read = get_regs(self.partition, &[WHvX64RegisterRip, WHvX64RegisterCs])?;
            unsafe {
                eprintln!(
                    "[rqem-whpx] reset state: rip_offset={:#x} cs_base={:#x} cs_selector={:#x} cs_attrs={:#x}",
                    read[0].Reg64,
                    read[1].Segment.Base,
                    read[1].Segment.Selector,
                    read[1].Segment.Anonymous.Attributes
                );
            }
        }
        Ok(())
    }

    /// Seed direct protected-mode Linux entry (kernel `startup_32`):
    /// flat CS/DS/ES/SS, GDTR -> loader GDT, CR0.PE=1 (PG=0), ESI=boot_params,
    /// RIP=code32_start. Mirrors what QEMU's linuxboot option ROM leaves
    /// behind after its setup-code run, minus the real-mode setup execution.
    fn seed_linux_entry(
        &self,
        e: &rqem_core::linux_boot::LinuxEntry,
        verbose: bool,
    ) -> Result<(), String> {
        // WHV_X64_SEGMENT_REGISTER_ATTRIBUTES layout (WinHvPlatformDefs.h):
        // SegmentType:4 | NonSystem:1 | DPL:2 | Present:1 | Reserved:4 |
        // Available:1 | Long:1 | Default:1 | Granularity:1.
        // code32: 0xB|0x10|0x80|0x4000|0x8000 = 0xC09B; data32: 0xC093.
        // (Reserved bits 8..11 must be zero or entry fails with
        // InvalidVpRegisterValue.)
        let mut regs = vec![
            reg_u64(WHvX64RegisterRip, e.rip),
            reg_u64(WHvX64RegisterRsp, e.rsp),
            reg_u64(WHvX64RegisterRsi, e.boot_params),
            reg_u64(WHvX64RegisterRax, 0),
            reg_u64(WHvX64RegisterRbx, 0),
            reg_u64(WHvX64RegisterRcx, 0),
            reg_u64(WHvX64RegisterRdx, 0),
            reg_u64(WHvX64RegisterRdi, 0),
            reg_u64(WHvX64RegisterRbp, 0),
            reg_u64(WHvX64RegisterRflags, 0x0002),
            reg_segment(WHvX64RegisterCs, 0, 0xFFFF_FFFF, 0x08, 0xC09B),
            reg_segment(WHvX64RegisterDs, 0, 0xFFFF_FFFF, 0x10, 0xC093),
            reg_segment(WHvX64RegisterEs, 0, 0xFFFF_FFFF, 0x10, 0xC093),
            reg_segment(WHvX64RegisterSs, 0, 0xFFFF_FFFF, 0x10, 0xC093),
            // FS/GS left at hypervisor reset state (null selectors with
            // present descriptors are rejected as InvalidVpRegisterValue).
        ];
        // CR0: PE=1, ET=1, PG=0, CD/NW=0 (startup_32 programs its own CR0).
        let cr0 = get_regs(self.partition, &[WHvX64RegisterCr0])?;
        let cur = unsafe { cr0[0].Reg64 };
        let new_cr0 = (cur & !(0x8000_0000u64 | 0x6000_0000 | 0x1)) | 0x11;
        regs.push(reg_u64(WHvX64RegisterCr0, new_cr0));

        // GDTR first, in its own call: VM-entry validates the CS selector
        // against the GDT, so it must point at our flat GDT before the
        // segment registers are programmed.
        let mut gdtr = WHV_REGISTER_VALUE::default();
        unsafe {
            gdtr.Table.Limit = e.gdt_limit;
            gdtr.Table.Base = e.gdt_base;
        }
        set_regs(self.partition, &[(WHvX64RegisterGdtr, gdtr)])?;
        if verbose {
            let read = get_regs(self.partition, &[WHvX64RegisterGdtr])?;
            unsafe {
                eprintln!(
                    "[rqem-whpx] gdtr limit={} base={:#x}",
                    read[0].Table.Limit, read[0].Table.Base
                );
            }
        }

        set_regs(self.partition, &regs)?;
        if verbose {
            let read = get_regs(
                self.partition,
                &[WHvX64RegisterRip, WHvX64RegisterRsi, WHvX64RegisterCr0],
            )?;
            unsafe {
                eprintln!(
                    "[rqem-whpx] linux entry: rip={:#x} esi(boot_params)={:#x} cr0={:#x}",
                    read[0].Reg64, read[1].Reg64, read[2].Reg64
                );
            }
        }
        Ok(())
    }

    fn msr_read_vp(msr_store: &HashMap<u32, u64>, vp: u32, msr: u32) -> u64 {
        match msr {
            0x0000_001B => {
                if vp == 0 {
                    0xFEE0_0900 // IA32_APIC_BASE: BSP=1, APIC_EN=1
                } else {
                    0xFEE0_0800 // IA32_APIC_BASE: BSP=0, APIC_EN=1
                }
            }
            0x0000_001E => 0, // IA32_INIT_COUNT (AP)
            0xC000_0080 => *msr_store.get(&msr).unwrap_or(&0x500), // EFER-ish
            // Hyper-V synthetic MSRs (for Windows 10/11 and Hyper-V-aware guests)
            0x4000_0002 => vp as u64, // HV_X64_MSR_VP_INDEX
            0x4000_0020 => {
                // HV_X64_MSR_TIME_REF_COUNT (100ns ticks)
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| (d.as_nanos() / 100) as u64)
                    .unwrap_or(0)
            }
            _ => *msr_store.get(&msr).unwrap_or(&0),
        }
    }

    fn msr_read(&self, msr: u32) -> u64 {
        Self::msr_read_vp(&self.msr_store, VP0, msr)
    }

    fn bump_rip_vp(
        partition: WHV_PARTITION_HANDLE,
        vp: u32,
        exit: &WHV_RUN_VP_EXIT_CONTEXT,
        fallback: u64,
    ) -> Result<(), String> {
        let len = (exit.VpContext._bitfield & 0xF) as u64;
        let len = if len == 0 { fallback } else { len };
        let rip = exit.VpContext.Rip;
        set_regs_vp(
            partition,
            vp,
            &[reg_u64(WHvX64RegisterRip, rip.wrapping_add(len))],
        )
    }

    fn bump_rip(&self, exit: &WHV_RUN_VP_EXIT_CONTEXT, fallback: u64) -> Result<(), String> {
        Self::bump_rip_vp(self.partition, VP0, exit, fallback)
    }

    /// Execute the single faulting instruction with the rqem-tcg interpreter
    /// and write the resulting register state (incl. RIP offset + ZF) back.
    /// Used only when the WHPX emulator declined an MMIO instruction
    /// without executing it. Linear-address model: `linear = CS.base + RIP`.
    fn interp_fallback(
        &self,
        exit: &WHV_RUN_VP_EXIT_CONTEXT,
        machine: &mut Machine,
    ) -> Result<(), String> {
        use rqem_tcg::interp::Interpreter;

        let cs_base = exit.VpContext.Cs.Base;
        let linear = cs_base.wrapping_add(exit.VpContext.Rip);
        let names = [
            WHvX64RegisterRax,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRbx,
            WHvX64RegisterRsp,
            WHvX64RegisterRbp,
            WHvX64RegisterRsi,
            WHvX64RegisterRdi,
            WHvX64RegisterR8,
            WHvX64RegisterR9,
            WHvX64RegisterR10,
            WHvX64RegisterR11,
            WHvX64RegisterR12,
            WHvX64RegisterR13,
            WHvX64RegisterR14,
            WHvX64RegisterR15,
            WHvX64RegisterRflags,
        ];
        let current = get_regs(self.partition, &names)?;
        let mut cpu = Interpreter::new_with_rip(linear);
        for i in 0..16 {
            cpu.regs.gpr[i] = unsafe { current[i].Reg64 };
        }
        let cur_rflags = unsafe { current[16].Reg64 };
        cpu.regs.rflags = cur_rflags;
        cpu.step(machine)
            .map_err(|e| format!("interpreter step at {linear:#x}: {e}"))?;

        let mut out = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            if i < 16 {
                out.push(reg_u64(*name, cpu.regs.gpr[i]));
            }
        }
        // Merge ZF back into RFLAGS (interpreter tracks flags separately).
        let new_rflags = (cur_rflags & !0x40) | if cpu.zf { 0x40 } else { 0 };
        out.push(reg_u64(WHvX64RegisterRflags, new_rflags));
        out.push(reg_u64(
            WHvX64RegisterRip,
            cpu.regs.rip.wrapping_sub(cs_base),
        ));
        set_regs(self.partition, &out)
    }

    /// Clear `HaltSuspend` (QEMU `whpx_vcpu_kick_out_of_hlt`), called on
    /// the vCPU thread between runs only.
    fn clear_halt_suspend_vp(partition: WHV_PARTITION_HANDLE, vp: u32) {
        if let Ok(mut values) = get_regs_vp(partition, vp, &[WHvRegisterInternalActivityState]) {
            let bits = unsafe { values[0].InternalActivity.AsUINT64 };
            if bits & 0b010 != 0 {
                unsafe {
                    values[0].InternalActivity.AsUINT64 = bits & !0b010;
                }
                let _ = set_regs_vp(
                    partition,
                    vp,
                    &[(WHvRegisterInternalActivityState, values[0])],
                );
            }
        }
    }

    fn clear_halt_suspend(&self) {
        Self::clear_halt_suspend_vp(self.partition, VP0);
    }

    fn request_external_interrupt(&self, vector: u8) -> Result<(), String> {
        // QEMU's userspace-PIC path (`whpx-all.c`, whpx_vcpu_pre_run):
        // inject via WHvRegisterPendingInterruption. Bitfield layout
        // (WinHvPlatformDefs.h): InterruptionPending:1 | Type:3 (=0,
        // WHvX64PendingInterrupt) | DeliverErrorCode:1 | InstructionLength:4
        // | NestedEvent:1 | Reserved:6 | InterruptionVector:16 | ErrorCode:u32.
        // (WHvRequestInterrupt returned HV_STATUS_INVALID_PARAMETER on this
        // host with an all-zero control word — likely needs initialized
        // in-kernel APIC state, which the PendingInterruption path avoids.)
        let mut value = WHV_REGISTER_VALUE::default();
        unsafe {
            value.PendingInterruption.Anonymous._bitfield = 1 | ((vector as u32) << 16);
            value.PendingInterruption.Anonymous.ErrorCode = 0;
        }
        set_regs(self.partition, &[(WHvRegisterPendingInterruption, value)])
            .map_err(|e| format!("inject vec={vector:#x} via PendingInterruption: {e}"))
    }
}

impl Drop for WhpxBackend {
    fn drop(&mut self) {
        if !self.emulator.is_null() {
            let _ = unsafe { WHvEmulatorDestroyEmulator(self.emulator as *const c_void) };
        }
        for vp in 0..self.cpu_count as u32 {
            let _ = unsafe { WHvDeleteVirtualProcessor(self.partition, vp) };
        }
        let _ = unsafe { WHvDeletePartition(self.partition) };
    }
}

impl HypervisorBackend for WhpxBackend {
    fn name(&self) -> &str {
        "whpx"
    }

    fn probe(&self) -> Result<bool, String> {
        Ok(true)
    }

    fn cancel_handle(&self) -> u64 {
        self.partition.0 as u64
    }

    fn run(&mut self, machine: &mut Machine, opts: &RunOptions) -> Result<RunStats, String> {
        struct GpaMapGuard {
            partition: WHV_PARTITION_HANDLE,
            ram_size: u64,
            bios_alias: Option<(u64, u64)>,
            uefi_flash: Option<(u64, u64)>,
            uefi_vars: Option<(u64, u64)>,
            vga_fb: Option<(u64, u64)>,
        }
        impl Drop for GpaMapGuard {
            fn drop(&mut self) {
                let _ = unsafe { WHvUnmapGpaRange(self.partition, 0, self.ram_size) };
                if let Some((gpa, len)) = self.bios_alias {
                    let _ = unsafe { WHvUnmapGpaRange(self.partition, gpa, len) };
                }
                if let Some((gpa, len)) = self.uefi_flash {
                    let _ = unsafe { WHvUnmapGpaRange(self.partition, gpa, len) };
                }
                if let Some((gpa, len)) = self.uefi_vars {
                    let _ = unsafe { WHvUnmapGpaRange(self.partition, gpa, len) };
                }
                if let Some((gpa, len)) = self.vga_fb {
                    let _ = unsafe { WHvUnmapGpaRange(self.partition, gpa, len) };
                }
            }
        }

        self.map_guest_memory(machine)?;
        let _gpa_guard = GpaMapGuard {
            partition: self.partition,
            ram_size: machine.ram_size(),
            bios_alias: machine.bios_alias.and_then(|(gpa, _, len)| {
                if len % 0x1000 == 0 {
                    Some((gpa, len))
                } else {
                    None
                }
            }),
            uefi_flash: machine
                .uefi_flash
                .as_ref()
                .map(|f| (f.base_gpa, f.data.size())),
            uefi_vars: machine
                .uefi_vars
                .as_ref()
                .map(|f| (f.base_gpa, f.data.size())),
            vga_fb: machine.vga_fb.as_ref().map(|f| (f.base_gpa, f.data.size())),
        };
        match opts.entry {
            rqem_core::linux_boot::EntryPoint::BiosReset => {
                let cs_base = if machine.uefi_flash.is_some() {
                    0xFFFF_0000
                } else {
                    RESET_CS_BASE
                };
                self.seed_reset_registers(cs_base, opts.verbose)?;
            }
            rqem_core::linux_boot::EntryPoint::Linux(entry) => {
                self.seed_linux_entry(&entry, opts.verbose)?;
            }
        }

        let mut emu_ctx = EmuCtx {
            partition: self.partition,
            vp_index: VP0,
            machine: machine as *mut Machine,
            verbose: opts.verbose,
            log_left: 25,
            set_regs_count: 0,
        };
        let emu_ctx_ptr = &mut emu_ctx as *mut EmuCtx as *const c_void;

        // If SMP > 1, seed APs (in StartupSuspend waiting for INIT-SIPI-SIPI)
        // and spawn dedicated host threads per AP sharing `machine` via a
        // lightweight exit-only Mutex.
        if self.cpu_count > 1 {
            for vp in 1..self.cpu_count as u32 {
                self.seed_reset_registers_vp(vp, 0xFFFF_0000, false)?;
            }
            return self.run_smp(machine, opts);
        }

        let mut stats = RunStats::default();
        let mut irq_error_logged = false;
        // Last observed guest RFLAGS.IF + execution-state bits from exit
        // contexts. Injection is gated exactly like QEMU's
        // `whpx_vcpu_pre_run`: IF set, no interrupt shadow, and the
        // hypervisor not already holding a pending interruption. Setting
        // PendingInterruption in the shadow window fails the next entry
        // with WHvRunVpExitReasonInvalidVpRegisterValue (observed).
        let mut guest_if = false;
        let mut exec_interruption_pending = false;
        let mut exec_interrupt_shadow = false;
        // Diagnostics: what is the guest polling? (periodic log counters)
        let mut io_pit_reads: u64 = 0;
        let mut io_ps2_reads: u64 = 0;
        let mut io_pic_writes: u64 = 0;
        let mut inject_count: u64 = 0;

        // Watchdog: a guest spinning/HLTed inside the hypervisor never
        // returns from WHvRunVirtualProcessor, so nobody would tick the PIT
        // or inject IRQ0 (SeaBIOS boot-menu wait hits exactly this). Like
        // QEMU's vcpu kick (`whpx_vcpu_kick_out_of_hlt`), periodically
        // cancel the run from another thread; the Canceled exit unwinds to
        // the loop top where timers tick and interrupts inject.
        let watchdog_done = std::sync::Arc::new(AtomicBool::new(false));
        struct DoneGuard {
            done: std::sync::Arc<AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for DoneGuard {
            fn drop(&mut self) {
                self.done.store(true, Ordering::Relaxed);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
        let watchdog_thread = {
            let done = std::sync::Arc::clone(&watchdog_done);
            let handle = self.cancel_handle();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    if !done.load(Ordering::Relaxed) {
                        // Cancel ONLY from this thread: concurrent register
                        // get/set while the VP is running is not safe
                        // (observed process death). HaltSuspend clearing
                        // happens on the vCPU thread between runs, like QEMU.
                        cancel_partition(handle);
                    }
                }
            })
        };
        let _done_guard = DoneGuard {
            done: watchdog_done,
            handle: Some(watchdog_thread),
        };

        let cap_pct = opts.cpu_cap_pct.clamp(1, 100);
        let mut cap_slice_start = std::time::Instant::now();
        loop {
            if opts.stop.load(Ordering::Relaxed) {
                stats.end_reason = "stopped by request".into();
                return Ok(stats);
            }
            if cap_pct < 100 {
                let elapsed = cap_slice_start.elapsed();
                if elapsed >= std::time::Duration::from_millis(10) {
                    let sleep_ms = ((elapsed.as_secs_f64() * (100 - cap_pct) as f64)
                        / cap_pct as f64
                        * 1000.0)
                        .clamp(0.0, 100.0) as u64;
                    if sleep_ms > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
                    }
                    cap_slice_start = std::time::Instant::now();
                }
            }
            if let Some(max) = opts.max_exits {
                if stats.exits >= max {
                    stats.end_reason = format!("exit limit ({max}) reached");
                    return Ok(stats);
                }
            }

            machine.tick_devices();
            if guest_if && !exec_interrupt_shadow && !exec_interruption_pending {
                if let Some((irq_line, vector)) = machine.irq.acknowledge() {
                    inject_count += 1;
                    if opts.verbose && stats.exits < 100000 {
                        eprintln!(
                            "[rqem-whpx] inject irq={} vec={vector:#x} after {} exits",
                            irq_line, stats.exits
                        );
                    }
                    if let Err(e) = self.request_external_interrupt(vector) {
                        if !irq_error_logged {
                            eprintln!("[rqem-whpx] warning: {e} (further IRQ errors suppressed)");
                            irq_error_logged = true;
                        }
                        // Re-queue so the interrupt is not lost.
                        machine.irq.eoi(irq_line);
                        machine.irq.raise(irq_line);
                    }
                }
            }

            let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
            let hr = unsafe {
                WHvRunVirtualProcessor(
                    self.partition,
                    VP0,
                    &mut exit as *mut _ as *mut c_void,
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )
            };
            if let Err(e) = hr {
                return Err(format!(
                    "WHvRunVirtualProcessor failed after {} exits: {e:?}",
                    stats.exits
                ));
            }
            stats.exits += 1;
            if opts.verbose && stats.exits % 2_000 == 0 {
                eprintln!(
                    "[rqem-whpx] periodic: exits={} rip={:#x} cs_base={:#x} rflags={:#x} pit_reads={} ps2_reads={} pic_writes={} injects={}",
                    stats.exits, exit.VpContext.Rip, exit.VpContext.Cs.Base, exit.VpContext.Rflags,
                    io_pit_reads, io_ps2_reads, io_pic_writes, inject_count
                );
            }
            guest_if = exit.VpContext.Rflags & 0x200 != 0;
            // WHV_X64_VP_EXECUTION_STATE bits: InterruptionPending=bit6,
            // InterruptShadow=bit12 (WinHvPlatformDefs.h).
            let exec_bits = unsafe { exit.VpContext.ExecutionState.AsUINT16 };
            exec_interruption_pending = exec_bits & 0x40 != 0;
            exec_interrupt_shadow = exec_bits & 0x1000 != 0;
            if opts.verbose && stats.exits <= 10 {
                eprintln!(
                    "[rqem-whpx] exit #{} reason={} rip={:#x} cs_base={:#x}",
                    stats.exits, exit.ExitReason.0, exit.VpContext.Rip, exit.VpContext.Cs.Base
                );
            }

            match exit.ExitReason {
                x if x == WHvRunVpExitReasonX64IoPortAccess => {
                    stats.io_exits += 1;
                    let ctx = unsafe { &exit.Anonymous.IoPortAccess };
                    // WHV_X64_IO_PORT_ACCESS_INFO bitfield layout (WinHvPlatform.h):
                    // IsWrite:1 | AccessSize:3 | StringOp:1 | Reserved...
                    // (Verified empirically: first SeaBIOS exit is `out 0x70,al`
                    // -> raw=0b011 = write + size 1.)
                    let info = unsafe { ctx.AccessInfo.AsUINT32 };
                    let is_write = info & 1 != 0;
                    let access_size = ((info >> 1) & 0x7) as u8;
                    let string_op = (info >> 4) & 1 != 0;
                    if opts.verbose && stats.io_exits <= 3 {
                        eprintln!(
                            "[rqem-whpx] io raw_info={info:#x} write={is_write} size={access_size} string={string_op} vp_bitfield={:#x} port={:#x}",
                            exit.VpContext._bitfield, ctx.PortNumber
                        );
                    }
                    if string_op {
                        // INS/OUTS: no manual path in v0.1; emulator only.
                        let status = unsafe {
                            WHvEmulatorTryIoEmulation(
                                self.emulator as *const c_void,
                                emu_ctx_ptr,
                                &exit.VpContext,
                                ctx,
                            )
                        }
                        .map_err(|e| format!("WHvEmulatorTryIoEmulation failed: {e:?}"))?;
                        let raw_status = unsafe { status.AsUINT32 };
                        let ok = (raw_status & 1) != 0;
                        if !ok {
                            return Err(format!(
                                "string I/O emulation unhandled (status={raw_status:#x}) port={:#x} after {} exits",
                                ctx.PortNumber, stats.exits
                            ));
                        }
                    } else if !(1..=4).contains(&access_size) {
                        return Err(format!(
                            "I/O exit with implausible access size {access_size} (raw_info={info:#x}) port={:#x}",
                            ctx.PortNumber
                        ));
                    } else if is_write {
                        if matches!(ctx.PortNumber, 0x20 | 0x21 | 0xA0 | 0xA1) {
                            io_pic_writes += 1;
                        }
                        machine.pio_write(ctx.PortNumber, access_size, ctx.Rax);
                        self.bump_rip(&exit, 2)?;
                    } else {
                        match ctx.PortNumber {
                            0x40 | 0x43 => io_pit_reads += 1,
                            0x60 | 0x64 => io_ps2_reads += 1,
                            _ => {}
                        }
                        let v = machine.pio_read(ctx.PortNumber, access_size);
                        let new_rax = match access_size {
                            1 => (ctx.Rax & !0xFF) | (v & 0xFF),
                            2 => (ctx.Rax & !0xFFFF) | (v & 0xFFFF),
                            _ => v & 0xFFFF_FFFF,
                        };
                        set_regs(self.partition, &[reg_u64(WHvX64RegisterRax, new_rax)])?;
                        self.bump_rip(&exit, 2)?;
                    }
                }
                x if x == WHvRunVpExitReasonMemoryAccess => {
                    stats.mmio_exits += 1;
                    let ctx = unsafe { &exit.Anonymous.MemoryAccess };
                    let regs_before = emu_ctx.set_regs_count;
                    let status = unsafe {
                        WHvEmulatorTryMmioEmulation(
                            self.emulator as *const c_void,
                            emu_ctx_ptr,
                            &exit.VpContext,
                            ctx,
                        )
                    }
                    .map_err(|e| format!("WHvEmulatorTryMmioEmulation failed: {e:?}"))?;
                    let raw_status = unsafe { status.AsUINT32 };
                    let ok = (raw_status & 1) != 0;
                    let emulator_ran = emu_ctx.set_regs_count > regs_before;
                    if !ok && !emulator_ran {
                        // Emulator declined without executing: run the single
                        // instruction through the rqem-tcg interpreter, which
                        // routes the same access through Machine.
                        self.interp_fallback(&exit, machine).map_err(|e| {
                            format!(
                                "MMIO emulation unhandled (status={raw_status:#x}) gpa={:#x} gva={:#x}, interpreter fallback failed: {e}",
                                ctx.Gpa, ctx.Gva
                            )
                        })?;
                    } else if !ok && opts.verbose {
                        eprintln!(
                            "[rqem-whpx] warning: MMIO emulator status={raw_status:#x} but register writeback observed; assuming executed gpa={:#x}",
                            ctx.Gpa
                        );
                    }
                }
                x if x == WHvRunVpExitReasonX64Cpuid => {
                    stats.cpuid_exits += 1;
                    let ctx = unsafe { exit.Anonymous.CpuidAccess };
                    let out = unsafe {
                        WHvGetVirtualProcessorCpuidOutput(
                            self.partition,
                            VP0,
                            ctx.Rax as u32,
                            ctx.Rcx as u32,
                        )
                    }
                    .map_err(|e| format!("WHvGetVirtualProcessorCpuidOutput failed: {e:?}"))?;
                    set_regs(
                        self.partition,
                        &[
                            reg_u64(WHvX64RegisterRax, out.Eax as u64),
                            reg_u64(WHvX64RegisterRbx, out.Ebx as u64),
                            reg_u64(WHvX64RegisterRcx, out.Ecx as u64),
                            reg_u64(WHvX64RegisterRdx, out.Edx as u64),
                        ],
                    )?;
                    self.bump_rip(&exit, 2)?;
                }
                x if x == WHvRunVpExitReasonX64MsrAccess => {
                    stats.msr_exits += 1;
                    let ctx = unsafe { exit.Anonymous.MsrAccess };
                    let is_write = unsafe { ctx.AccessInfo.AsUINT32 } & 1 != 0;
                    if is_write {
                        let value = ctx.Rax | (ctx.Rdx << 32);
                        self.msr_store.insert(ctx.MsrNumber, value);
                        // Forward register-backed MSRs when we know them.
                        match ctx.MsrNumber {
                            0xC000_0080 => {
                                let _ =
                                    set_regs(self.partition, &[reg_u64(WHvX64RegisterEfer, value)]);
                            }
                            0xC000_0102 => {
                                let _ = set_regs(
                                    self.partition,
                                    &[reg_u64(WHvX64RegisterKernelGsBase, value)],
                                );
                            }
                            _ => {}
                        }
                    } else {
                        let value = self.msr_read(ctx.MsrNumber);
                        set_regs(
                            self.partition,
                            &[
                                reg_u64(WHvX64RegisterRax, value & 0xFFFF_FFFF),
                                reg_u64(WHvX64RegisterRdx, value >> 32),
                            ],
                        )?;
                    }
                    self.bump_rip(&exit, 2)?;
                }
                x if x == WHvRunVpExitReasonX64Halt => {
                    if opts.verbose {
                        eprintln!(
                            "[rqem-whpx] HLT exit: guest_if={guest_if} pending={}",
                            machine.irq.has_pending()
                        );
                    }
                    // HLT is a yield point in v0.1 (SeaBIOS poll loops):
                    // unsuspend and resume; the loop top ticks the PIT and
                    // injects any due IRQ. Throttle when nothing is pending
                    // so an idle guest does not spin at 100% CPU.
                    self.clear_halt_suspend();
                    if !machine.irq.has_pending() {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                x if x == WHvRunVpExitReasonX64ApicEoi => {
                    let vector = unsafe { exit.Anonymous.ApicEoi.InterruptVector };
                    machine.irq.eoi_vector(vector as u8);
                }
                x if x == WHvRunVpExitReasonException => {
                    let ctx = unsafe { &exit.Anonymous.VpException };
                    return Err(format!(
                        "guest exception type={} error_code={:#x} parameter={:#x} rip={:#x} after {} exits",
                        ctx.ExceptionType, ctx.ErrorCode, ctx.ExceptionParameter, exit.VpContext.Rip, stats.exits
                    ));
                }
                x if x == WHvRunVpExitReasonUnrecoverableException => {
                    return Err(format!(
                        "unrecoverable guest exception at rip={:#x} after {} exits",
                        exit.VpContext.Rip, stats.exits
                    ));
                }
                x if x == WHvRunVpExitReasonUnsupportedFeature => {
                    let ctx = unsafe { &exit.Anonymous.UnsupportedFeature };
                    return Err(format!(
                        "WHPX unsupported feature code={} param={:#x} rip={:#x}",
                        ctx.FeatureCode.0, ctx.FeatureParameter, exit.VpContext.Rip
                    ));
                }
                x if x == WHvRunVpExitReasonCanceled => {
                    // Watchdog/Ctrl-C kick: unsuspend a halted VP, then loop
                    // top checks the stop flag, ticks timers and resumes.
                    self.clear_halt_suspend();
                }
                x if x == WHvRunVpExitReasonX64InterruptWindow
                    || x == WHvRunVpExitReasonX64Rdtsc =>
                {
                    // Not expected without extended-exit opt-ins; continue
                    // rather than corrupting RIP. If this repeats forever
                    // the exit limit (if set) bounds it.
                }
                x if x == WHvRunVpExitReasonInvalidVpRegisterValue => {
                    return Err(format!(
                        "invalid VP register value on entry (rip={:#x}) after {} exits — \
                         check seeded segment/GDTR/CR0 state",
                        exit.VpContext.Rip, stats.exits
                    ));
                }
                other => {
                    return Err(format!(
                        "unexpected WHPX exit reason {} at rip={:#x} after {} exits",
                        other.0, exit.VpContext.Rip, stats.exits
                    ));
                }
            }
        }
    }
}

impl WhpxBackend {
    fn interp_fallback_vp(
        partition: WHV_PARTITION_HANDLE,
        vp: u32,
        exit: &WHV_RUN_VP_EXIT_CONTEXT,
        machine: &mut Machine,
    ) -> Result<(), String> {
        use rqem_tcg::interp::Interpreter;

        let cs_base = exit.VpContext.Cs.Base;
        let linear = cs_base.wrapping_add(exit.VpContext.Rip);
        let names = [
            WHvX64RegisterRax,
            WHvX64RegisterRcx,
            WHvX64RegisterRdx,
            WHvX64RegisterRbx,
            WHvX64RegisterRsp,
            WHvX64RegisterRbp,
            WHvX64RegisterRsi,
            WHvX64RegisterRdi,
            WHvX64RegisterR8,
            WHvX64RegisterR9,
            WHvX64RegisterR10,
            WHvX64RegisterR11,
            WHvX64RegisterR12,
            WHvX64RegisterR13,
            WHvX64RegisterR14,
            WHvX64RegisterR15,
            WHvX64RegisterRflags,
        ];
        let current = get_regs_vp(partition, vp, &names)?;
        let mut cpu = Interpreter::new_with_rip(linear);
        for i in 0..16 {
            cpu.regs.gpr[i] = unsafe { current[i].Reg64 };
        }
        let cur_rflags = unsafe { current[16].Reg64 };
        cpu.regs.rflags = cur_rflags;
        cpu.step(machine)
            .map_err(|e| format!("interpreter step at {linear:#x}: {e}"))?;

        let mut out = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            if i < 16 {
                out.push(reg_u64(*name, cpu.regs.gpr[i]));
            }
        }
        let new_rflags = (cur_rflags & !0x40) | if cpu.zf { 0x40 } else { 0 };
        out.push(reg_u64(WHvX64RegisterRflags, new_rflags));
        out.push(reg_u64(
            WHvX64RegisterRip,
            cpu.regs.rip.wrapping_sub(cs_base),
        ));
        set_regs_vp(partition, vp, &out)
    }

    fn run_smp(&mut self, machine: &mut Machine, opts: &RunOptions) -> Result<RunStats, String> {
        let watchdog_done = std::sync::Arc::new(AtomicBool::new(false));
        struct SmpDoneGuard {
            done: std::sync::Arc<AtomicBool>,
            cancel_handle: u64,
            handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for SmpDoneGuard {
            fn drop(&mut self) {
                self.done.store(true, Ordering::Relaxed);
                cancel_partition(self.cancel_handle);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
        let cancel_h = self.cancel_handle();
        let watchdog_thread = {
            let done = std::sync::Arc::clone(&watchdog_done);
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    if !done.load(Ordering::Relaxed) {
                        cancel_partition(cancel_h);
                    }
                }
            })
        };
        let _done_guard = SmpDoneGuard {
            done: watchdog_done,
            cancel_handle: cancel_h,
            handle: Some(watchdog_thread),
        };

        let partition_raw = self.partition.0 as usize;
        let cpu_count = self.cpu_count;
        let machine_lock = std::sync::Mutex::new(machine);
        let msr_lock = std::sync::Mutex::new(&mut self.msr_store);
        let ap_stop = AtomicBool::new(false);

        let bsp_res = std::thread::scope(|s| {
            let mut ap_handles = Vec::new();
            for vp in 1..cpu_count as u32 {
                let m_ref = &machine_lock;
                let msr_ref = &msr_lock;
                let stop_ref = &ap_stop;
                ap_handles.push(s.spawn(move || {
                    let p = WHV_PARTITION_HANDLE(partition_raw as isize);
                    Self::run_vp_smp(p, vp, false, m_ref, msr_ref, opts, stop_ref)
                }));
            }

            let p = WHV_PARTITION_HANDLE(partition_raw as isize);
            let res = Self::run_vp_smp(p, VP0, true, &machine_lock, &msr_lock, opts, &ap_stop);
            ap_stop.store(true, Ordering::Relaxed);
            cancel_partition(cancel_h);
            for h in ap_handles {
                let _ = h.join();
            }
            res
        });

        bsp_res
    }

    fn run_vp_smp(
        partition: WHV_PARTITION_HANDLE,
        vp: u32,
        is_bsp: bool,
        machine_lock: &std::sync::Mutex<&mut Machine>,
        msr_lock: &std::sync::Mutex<&mut HashMap<u32, u64>>,
        opts: &RunOptions,
        ap_stop: &AtomicBool,
    ) -> Result<RunStats, String> {
        let callbacks = WHV_EMULATOR_CALLBACKS {
            Size: std::mem::size_of::<WHV_EMULATOR_CALLBACKS>() as u32,
            Reserved: 0,
            WHvEmulatorIoPortCallback: Some(io_callback),
            WHvEmulatorMemoryCallback: Some(memory_callback),
            WHvEmulatorGetVirtualProcessorRegisters: Some(get_regs_callback),
            WHvEmulatorSetVirtualProcessorRegisters: Some(set_regs_callback),
            WHvEmulatorTranslateGvaPage: Some(translate_callback),
        };
        let mut emulator: *mut c_void = std::ptr::null_mut();
        unsafe { WHvEmulatorCreateEmulator(&callbacks, &mut emulator) }
            .map_err(|e| format!("WHvEmulatorCreateEmulator(vp={vp}) failed: {e:?}"))?;
        struct EmuGuard(*mut c_void);
        impl Drop for EmuGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    let _ = unsafe { WHvEmulatorDestroyEmulator(self.0 as *const c_void) };
                }
            }
        }
        let _emu_guard = EmuGuard(emulator);

        let mut stats = RunStats::default();
        let mut guest_if = false;
        let mut exec_interruption_pending = false;
        let mut exec_interrupt_shadow = false;

        loop {
            if opts.stop.load(Ordering::Relaxed) || ap_stop.load(Ordering::Relaxed) {
                stats.end_reason = "stopped by request".into();
                return Ok(stats);
            }
            if is_bsp {
                if let Some(max) = opts.max_exits {
                    if stats.exits >= max {
                        stats.end_reason = format!("exit limit ({max}) reached");
                        return Ok(stats);
                    }
                }
                let mut m = machine_lock.lock().map_err(|_| "machine lock poisoned")?;
                m.tick_devices();
                if guest_if && !exec_interrupt_shadow && !exec_interruption_pending {
                    if let Some((irq_line, vector)) = m.irq.acknowledge() {
                        let mut value = WHV_REGISTER_VALUE::default();
                        unsafe {
                            value.PendingInterruption.Anonymous._bitfield =
                                1 | ((vector as u32) << 16);
                            value.PendingInterruption.Anonymous.ErrorCode = 0;
                        }
                        if set_regs_vp(partition, vp, &[(WHvRegisterPendingInterruption, value)])
                            .is_err()
                        {
                            m.irq.eoi(irq_line);
                            m.irq.raise(irq_line);
                        }
                    }
                }
            }

            let mut exit = WHV_RUN_VP_EXIT_CONTEXT::default();
            let hr = unsafe {
                WHvRunVirtualProcessor(
                    partition,
                    vp,
                    &mut exit as *mut _ as *mut c_void,
                    std::mem::size_of::<WHV_RUN_VP_EXIT_CONTEXT>() as u32,
                )
            };
            if let Err(e) = hr {
                return Err(format!(
                    "WHvRunVirtualProcessor(vp={vp}) failed after {} exits: {e:?}",
                    stats.exits
                ));
            }
            stats.exits += 1;
            guest_if = exit.VpContext.Rflags & 0x200 != 0;
            let exec_bits = unsafe { exit.VpContext.ExecutionState.AsUINT16 };
            exec_interruption_pending = exec_bits & 0x40 != 0;
            exec_interrupt_shadow = exec_bits & 0x1000 != 0;

            match exit.ExitReason {
                x if x == WHvRunVpExitReasonX64IoPortAccess => {
                    stats.io_exits += 1;
                    let ctx = unsafe { &exit.Anonymous.IoPortAccess };
                    let info = unsafe { ctx.AccessInfo.AsUINT32 };
                    let is_write = info & 1 != 0;
                    let access_size = ((info >> 1) & 0x7) as u8;
                    let string_op = (info >> 4) & 1 != 0;
                    let mut m = machine_lock.lock().map_err(|_| "machine lock poisoned")?;
                    if string_op {
                        let mut emu_ctx = EmuCtx {
                            partition,
                            vp_index: vp,
                            machine: &mut **m as *mut Machine,
                            verbose: opts.verbose,
                            log_left: 0,
                            set_regs_count: 0,
                        };
                        let status = unsafe {
                            WHvEmulatorTryIoEmulation(
                                emulator as *const c_void,
                                &mut emu_ctx as *mut EmuCtx as *const c_void,
                                &exit.VpContext,
                                ctx,
                            )
                        }
                        .map_err(|e| format!("WHvEmulatorTryIoEmulation(vp={vp}): {e:?}"))?;
                        if (unsafe { status.AsUINT32 } & 1) == 0 {
                            return Err(format!(
                                "string I/O unhandled on vp={vp} port={:#x}",
                                ctx.PortNumber
                            ));
                        }
                    } else if is_write {
                        m.pio_write(ctx.PortNumber, access_size, ctx.Rax);
                        Self::bump_rip_vp(partition, vp, &exit, 2)?;
                    } else {
                        let v = m.pio_read(ctx.PortNumber, access_size);
                        let new_rax = match access_size {
                            1 => (ctx.Rax & !0xFF) | (v & 0xFF),
                            2 => (ctx.Rax & !0xFFFF) | (v & 0xFFFF),
                            _ => v & 0xFFFF_FFFF,
                        };
                        set_regs_vp(partition, vp, &[reg_u64(WHvX64RegisterRax, new_rax)])?;
                        Self::bump_rip_vp(partition, vp, &exit, 2)?;
                    }
                }
                x if x == WHvRunVpExitReasonMemoryAccess => {
                    stats.mmio_exits += 1;
                    let ctx = unsafe { &exit.Anonymous.MemoryAccess };
                    let mut m = machine_lock.lock().map_err(|_| "machine lock poisoned")?;
                    let mut emu_ctx = EmuCtx {
                        partition,
                        vp_index: vp,
                        machine: &mut **m as *mut Machine,
                        verbose: opts.verbose,
                        log_left: 0,
                        set_regs_count: 0,
                    };
                    let regs_before = emu_ctx.set_regs_count;
                    let status = unsafe {
                        WHvEmulatorTryMmioEmulation(
                            emulator as *const c_void,
                            &mut emu_ctx as *mut EmuCtx as *const c_void,
                            &exit.VpContext,
                            ctx,
                        )
                    }
                    .map_err(|e| format!("WHvEmulatorTryMmioEmulation(vp={vp}): {e:?}"))?;
                    let ok = (unsafe { status.AsUINT32 } & 1) != 0;
                    if !ok && emu_ctx.set_regs_count == regs_before {
                        Self::interp_fallback_vp(partition, vp, &exit, &mut m)?;
                    }
                }
                x if x == WHvRunVpExitReasonX64Cpuid => {
                    stats.cpuid_exits += 1;
                    let ctx = unsafe { exit.Anonymous.CpuidAccess };
                    let out = unsafe {
                        WHvGetVirtualProcessorCpuidOutput(
                            partition,
                            vp,
                            ctx.Rax as u32,
                            ctx.Rcx as u32,
                        )
                    }
                    .map_err(|e| format!("WHvGetVirtualProcessorCpuidOutput(vp={vp}): {e:?}"))?;
                    set_regs_vp(
                        partition,
                        vp,
                        &[
                            reg_u64(WHvX64RegisterRax, out.Eax as u64),
                            reg_u64(WHvX64RegisterRbx, out.Ebx as u64),
                            reg_u64(WHvX64RegisterRcx, out.Ecx as u64),
                            reg_u64(WHvX64RegisterRdx, out.Edx as u64),
                        ],
                    )?;
                    Self::bump_rip_vp(partition, vp, &exit, 2)?;
                }
                x if x == WHvRunVpExitReasonX64MsrAccess => {
                    stats.msr_exits += 1;
                    let ctx = unsafe { exit.Anonymous.MsrAccess };
                    let is_write = unsafe { ctx.AccessInfo.AsUINT32 } & 1 != 0;
                    let mut store = msr_lock.lock().map_err(|_| "msr lock poisoned")?;
                    if is_write {
                        let value = ctx.Rax | (ctx.Rdx << 32);
                        store.insert(ctx.MsrNumber, value);
                        match ctx.MsrNumber {
                            0xC000_0080 => {
                                let _ = set_regs_vp(
                                    partition,
                                    vp,
                                    &[reg_u64(WHvX64RegisterEfer, value)],
                                );
                            }
                            0xC000_0102 => {
                                let _ = set_regs_vp(
                                    partition,
                                    vp,
                                    &[reg_u64(WHvX64RegisterKernelGsBase, value)],
                                );
                            }
                            _ => {}
                        }
                    } else {
                        let value = Self::msr_read_vp(&store, vp, ctx.MsrNumber);
                        set_regs_vp(
                            partition,
                            vp,
                            &[
                                reg_u64(WHvX64RegisterRax, value & 0xFFFF_FFFF),
                                reg_u64(WHvX64RegisterRdx, value >> 32),
                            ],
                        )?;
                    }
                    Self::bump_rip_vp(partition, vp, &exit, 2)?;
                }
                x if x == WHvRunVpExitReasonX64Halt => {
                    Self::clear_halt_suspend_vp(partition, vp);
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                x if x == WHvRunVpExitReasonX64ApicEoi => {
                    let vector = unsafe { exit.Anonymous.ApicEoi.InterruptVector };
                    let mut m = machine_lock.lock().map_err(|_| "machine lock poisoned")?;
                    m.irq.eoi_vector(vector as u8);
                }
                x if x == WHvRunVpExitReasonCanceled => {
                    Self::clear_halt_suspend_vp(partition, vp);
                }
                x if x == WHvRunVpExitReasonX64InterruptWindow
                    || x == WHvRunVpExitReasonX64Rdtsc => {}
                x if x == WHvRunVpExitReasonException => {
                    let ctx = unsafe { &exit.Anonymous.VpException };
                    return Err(format!(
                        "vp={vp} guest exception type={} rip={:#x}",
                        ctx.ExceptionType, exit.VpContext.Rip
                    ));
                }
                x if x == WHvRunVpExitReasonUnrecoverableException => {
                    return Err(format!(
                        "vp={vp} unrecoverable exception at rip={:#x}",
                        exit.VpContext.Rip
                    ));
                }
                other => {
                    return Err(format!(
                        "vp={vp} unexpected WHPX exit {} at rip={:#x}",
                        other.0, exit.VpContext.Rip
                    ));
                }
            }
        }
    }
}
