# RQEM 0.3.0 — Phase 2: Core VM Stability Audit & Fixes

This document records the code-level lifecycle, memory, hypervisor, device, and concurrency audit conducted for **RQEM 0.3.0 (Phase 2)**, together with all fixes applied, regression tests added, observed test results, and remaining known limitations.

---

## 1. Audit Scope

- **VM lifecycle:** creation, startup, shutdown, restart, and destruction (`rqem-cli/src/main.rs`, `rqem-ui/src/lib.rs`)
- **Guest RAM allocation & release:** `GuestMemory` (`rqem-core/src/memory.rs`) and WHPX GPA mappings (`rqem-accel/src/whpx.rs`)
- **vCPU & WHPX resource cleanup:** `WhpxBackend`, `WHvMapGpaRange` / `WHvUnmapGpaRange`, `WHvDeleteVirtualProcessor`, `WHvDeletePartition`, `WHvEmulatorDestroyEmulator`, watchdog thread, and `cancel_partition`
- **Device & interrupt lifecycle:** `IrqRouter` (`rqem-core/src/irq.rs`), `VgaState` (`rqem-devices/src/vga.rs`), `Ps2State` (`rqem-devices/src/ps2.rs`), `Slirp` (`rqem-net/src/lib.rs`)
- **Startup failure & concurrency:** mid-startup `build_machine` failures, launcher restart races, and thread joining

---

## 2. Findings & Fixes

| Severity | Area | Finding | Fix Applied |
| --- | --- | --- | --- |
| **High** | WHPX / CLI (`rqem-cli/src/main.rs`) | `cancel_handle` (`WHV_PARTITION_HANDLE`) stored in `cancel_bg`, direct GUI `cancel_handle`, and Ctrl-C handler was never cleared to `0` when `WhpxBackend` was dropped (`WHvDeletePartition`). Subsequent Stop / window-close / Ctrl-C could call `WHvCancelRunVirtualProcessor` on a deleted partition handle. | Added `ClearOnDrop(Arc<AtomicU64>)` in `launcher_thread`, direct GUI, and `--nographic` `spawn_blocking` runners so the cancel handle is atomically cleared to `0` (`Ordering::Release`) before `WhpxBackend` is dropped. |
| **High** | WHPX Memory (`rqem-accel/src/whpx.rs`) | `WhpxBackend::run()` mapped guest RAM (`0..ram_size`) and `bios_alias` via `WHvMapGpaRange` without unmapping them when `run()` returned, leaving GPA mappings pointing at `GuestMemory` until `WhpxBackend::drop()`. | Added an RAII `GpaMapGuard` in `WhpxBackend::run()` that calls `WHvUnmapGpaRange` for both RAM and `bios_alias` on scope exit (`Ok` or `Err`). |
| **High** | Startup Failure (`rqem-cli/src/main.rs`) | `build_machine()` spawned the SLIRP background thread (`slirp.spawn_stoppable`) before reading kernel, initrd, BIOS, disk, or CD-ROM images. Any `?` failure leaked the SLIRP thread without setting `stop`. | Added an RAII `SlirpCleanupGuard` inside `build_machine()` that sets `stop = true` and joins the SLIRP thread on early error return. |
| **High** | IRQ Delivery (`rqem-core/src/irq.rs`) | `IrqRouter::acknowledge()` always picked `deliverable.trailing_zeros()`, allowing high-rate `IRQ0` (PIT timer under Windows 15.6 ms sleep jitter) to starve `IRQ4` (16550A UART RX) for tens of seconds. | Added rotating priority past `last_acked` in `IrqRouter::acknowledge()`, reducing Alpine Linux serial shell command turnaround from 46–150+ s to ~6–8 s. |
| **Medium** | Device Restart State (`rqem-devices/src/vga.rs`, `rqem-devices/src/ps2.rs`, `rqem-cli/src/main.rs`) | Shared `gui.vga` and `gui.ps2` persisted across VM restarts in Launcher mode, carrying over stale VRAM, VBE mode registers, mouse reporting flags, and unconsumed scancodes. | Added `VgaState::reset()` and `Ps2State::reset()` and invoked them at the start of `build_machine()`. |
| **Medium** | Launcher Race (`rqem-cli/src/main.rs`) | In `launcher_thread`, if the window closed during `build_machine()`, `vcpu` could still be spawned after `stop_bg` was set. | Added a `stop_bg.load(Ordering::Acquire)` check after `build_machine()` before spawning `pick_backend` / `vcpu`, joining SLIRP cleanly on early abort. |

---

## 3. Regression & Lifecycle Tests Added

- `rqem_devices::vga::tests::vga_reset_clears_vram_and_dispi_registers`
- `rqem_devices::ps2::tests::ps2_reset_clears_pending_output_and_mouse_state`
- `rqem_cli::tests::failed_build_machine_stops_and_joins_slirp_without_leaking`
- `rqem_cli` integration tests (`rqem-cli/tests/linux_boot_whpx.rs`, `#[ignore]`d for CI without kernel assets):
  - `alpine_linux_boots_to_serial_shell_whpx`: boots Alpine Linux 3.21 (`Linux 6.12.115-0-virt`) under WHPX, sends `echo RQEM_BOOT_OK`, and verifies `RQEM_BOOT_OK` on `ttyS0`.
  - `repeated_whpx_vm_boot_shutdown_cycles`: tests failed startup cleanup (missing kernel) followed by **3 consecutive WHPX VM boot/shutdown cycles** (`--max-exits 25000`), verifying kernel boot and clean exit on every cycle.

---

## 4. Verification Results

All checks ran after the final code edit:

- `cargo fmt --check`: **passed**
- `cargo clippy --workspace --all-targets -- -D warnings`: **passed** (0 warnings)
- `cargo test --workspace`: **passed** (54 unit tests passed across workspace; 2 WHPX tests ignored by default)
  - `rqem-block`: 5 passed
  - `rqem-cli` unit tests: 4 passed
  - `rqem-core`: 10 passed
  - `rqem-devices`: 26 passed
  - `rqem-net`: 2 passed
  - `rqem-tcg`: 5 passed
  - `rqem-ui`: 2 passed
- `cargo test -p rqem-cli --test linux_boot_whpx -- --ignored --test-threads=1 --nocapture`: **passed** (`2 passed; 0 failed` in `21.28s`, covering `alpine_linux_boots_to_serial_shell_whpx` and `repeated_whpx_vm_boot_shutdown_cycles`)

---

## 5. Remaining Limitations

1. **Process exit cleanup (`std::process::exit(0)`):** `rqem-cli` still uses `std::process::exit` after joining the vCPU and SLIRP threads because `cpal` (WASAPI) and `tokio::io::stdin()` background threads can otherwise block runtime teardown.
2. **Launcher GUI repeated cycles:** `repeated_whpx_vm_boot_shutdown_cycles` exercises repeated headless CLI/WHPX process lifecycles; in-process `eframe` Launcher GUI repeated-run testing remains manual.
3. **SLIRP secondary interface addresses:** As documented in `rqem-net/src/lib.rs`, outbound NAT adds secondary `smoltcp` interface addresses per distinct remote IP for the lifetime of a `Slirp` instance (reclaimed when the VM shuts down and `Slirp` drops).
4. **Windows `Sleep(1)` timer resolution:** On WHPX `HLT` exits without pending IRQs, `std::thread::sleep(1ms)` sleeps ~15.6 ms at default Windows timer resolution; `IrqRouter` rotation prevents `IRQ0` from starving other IRQs, while high-resolution waitable timers remain a future optimization.
