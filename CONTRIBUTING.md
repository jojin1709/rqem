# Contributing to RQEM

Thank you for your interest in contributing to **RQEM (Rust Quick Emulator)**!

## Development Setup

- **OS:** Windows 10/11 (`x86_64`) with Rust **1.85+**
- **Optional:** Enable the *Windows Hypervisor Platform* feature for WHPX acceleration (`--accel tcg` works without it)

## Before Opening a Pull Request

Run the full workspace checks:

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Guidelines

- Keep all code 100% pure Rust (no C dependencies, no MSYS2/GLib).
- Preserve existing copyright notices and GPL-2.0-or-later licensing.
- Add unit tests for new device registers, bus routing, or storage/network edge cases.
- Validate all guest-controlled inputs (descriptor lengths, offsets, resolutions) against host OOM or integer overflow.
