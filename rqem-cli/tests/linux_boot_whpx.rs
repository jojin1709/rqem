//! Automated Linux bzImage + initramfs boot test under WHPX.
//!
//! Run manually with:
//! `RQEM_LINUX_KERNEL=... RQEM_LINUX_INITRD=... cargo test -p rqem-cli --test linux_boot_whpx -- --ignored --nocapture`

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
#[ignore = "requires RQEM_LINUX_KERNEL and RQEM_LINUX_INITRD plus Windows WHPX"]
fn alpine_linux_boots_to_serial_shell_whpx() {
    let kernel =
        std::env::var("RQEM_LINUX_KERNEL").expect("set RQEM_LINUX_KERNEL to a x86_64 bzImage path");
    let initrd =
        std::env::var("RQEM_LINUX_INITRD").expect("set RQEM_LINUX_INITRD to an initramfs path");

    let exe = env!("CARGO_BIN_EXE_rqem");
    let mut child = Command::new(exe)
        .args([
            "run",
            "--nographic",
            "--accel",
            "whpx",
            "--memory-mib",
            "512",
            "--kernel",
            &kernel,
            "--initrd",
            &initrd,
            "--append",
            "console=ttyS0 rdinit=/bin/sh",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("failed to spawn rqem");

    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel::<String>();

    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    let start = Instant::now();
    let deadline = start + Duration::from_secs(150);
    let mut saw_init = false;
    let mut saw_marker = false;

    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                if !saw_init && line.contains("Run /bin/sh as init process") {
                    saw_init = true;
                    std::thread::sleep(Duration::from_millis(500));
                    writeln!(stdin, "echo RQEM_BOOT_OK").expect("write to guest stdin");
                    stdin.flush().expect("flush guest stdin");
                } else if saw_init && line.trim() == "RQEM_BOOT_OK" {
                    saw_marker = true;
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = child.kill();
    let _ = child.wait();

    assert!(saw_init, "guest never reached /bin/sh init");
    assert!(saw_marker, "guest serial shell did not echo RQEM_BOOT_OK");
}

#[test]
#[ignore = "requires RQEM_LINUX_KERNEL and RQEM_LINUX_INITRD plus Windows WHPX"]
fn repeated_whpx_vm_boot_shutdown_cycles() {
    let kernel =
        std::env::var("RQEM_LINUX_KERNEL").expect("set RQEM_LINUX_KERNEL to a x86_64 bzImage path");
    let initrd =
        std::env::var("RQEM_LINUX_INITRD").expect("set RQEM_LINUX_INITRD to an initramfs path");
    let exe = env!("CARGO_BIN_EXE_rqem");

    // 1. Verify failed startup cleans up and exits non-zero cleanly without hanging.
    let bad = Command::new(exe)
        .args([
            "run",
            "--nographic",
            "--accel",
            "whpx",
            "--memory-mib",
            "128",
            "--kernel",
            "nonexistent_vmlinuz_for_lifecycle_test",
        ])
        .output()
        .expect("spawn rqem for failed startup check");
    assert!(!bad.status.success(), "missing kernel must return failure");

    // 2. Run 3 consecutive WHPX VM boot/shutdown cycles and verify clean exit each time.
    for cycle in 1..=3 {
        let out = Command::new(exe)
            .args([
                "run",
                "--nographic",
                "--accel",
                "whpx",
                "--memory-mib",
                "256",
                "--max-exits",
                "25000",
                "--kernel",
                &kernel,
                "--initrd",
                &initrd,
                "--append",
                "console=ttyS0 rdinit=/bin/sh",
            ])
            .output()
            .unwrap_or_else(|e| panic!("cycle {cycle} spawn failed: {e}"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stdout.contains("Linux version"),
            "cycle {cycle} did not boot Linux kernel; stderr={stderr}"
        );
        assert!(
            stderr.contains("exit limit (25000) reached"),
            "cycle {cycle} did not shut down cleanly at exit limit; stderr={stderr}"
        );
    }
}
