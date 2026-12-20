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

#[test]
#[ignore = "requires firmware/edk2-x86_64-code.fd plus Windows WHPX"]
fn edk2_uefi_boots_to_dxe_bds_whpx() {
    let exe = env!("CARGO_BIN_EXE_rqem");
    let fw = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("firmware")
        .join("edk2-x86_64-code.fd");
    assert!(fw.exists(), "missing {}", fw.display());

    let out = Command::new(exe)
        .args([
            "run",
            "--nographic",
            "--uefi-code",
            fw.to_str().unwrap(),
            "--accel",
            "whpx",
            "--memory-mib",
            "256",
            "--max-exits",
            "300000",
        ])
        .output()
        .expect("spawn rqem for UEFI test");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("SecCoreStartupWithStack"),
        "EDK II SEC did not start; stderr={stderr}"
    );
    assert!(
        stdout.contains("QemuFwCfgProbe: Supported 1, DMA 1"),
        "EDK II did not detect fw_cfg; stderr={stderr}"
    );
    assert!(
        stdout.contains("[Bds] Entry..."),
        "EDK II did not reach BDS; stderr={stderr}"
    );
}

/// Build a minimal valid x86_64 PE32+ EFI application (`IMAGE_SUBSYSTEM_EFI_APPLICATION`)
/// that writes `RQEM_UEFI_DISK_OK\r\n` to COM1 (`0x3F8`) and returns `EFI_SUCCESS`.
fn build_tiny_efi_app() -> Vec<u8> {
    let mut pe = vec![0u8; 0x400];
    // DOS header: MZ + e_lfanew = 0x40.
    pe[0..2].copy_from_slice(b"MZ");
    pe[0x3C..0x40].copy_from_slice(&0x40u32.to_le_bytes());
    // PE\0\0 + COFF File Header (0x44..0x58).
    pe[0x40..0x44].copy_from_slice(b"PE\0\0");
    pe[0x44..0x46].copy_from_slice(&0x8664u16.to_le_bytes()); // Machine: AMD64
    pe[0x46..0x48].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    pe[0x54..0x56].copy_from_slice(&0xF0u16.to_le_bytes()); // SizeOfOptionalHeader
    pe[0x56..0x58].copy_from_slice(&0x0023u16.to_le_bytes()); // RELOCS_STRIPPED | EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE
                                                              // Optional Header PE32+ (0x58..0x148).
    pe[0x58..0x5A].copy_from_slice(&0x020Bu16.to_le_bytes()); // Magic: PE32+
    pe[0x68..0x6C].copy_from_slice(&0x1000u32.to_le_bytes()); // AddressOfEntryPoint
    pe[0x70..0x78].copy_from_slice(&0x0040_0000u64.to_le_bytes()); // ImageBase
    pe[0x78..0x7C].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
    pe[0x7C..0x80].copy_from_slice(&0x0200u32.to_le_bytes()); // FileAlignment
    pe[0x90..0x94].copy_from_slice(&0x2000u32.to_le_bytes()); // SizeOfImage
    pe[0x94..0x98].copy_from_slice(&0x0200u32.to_le_bytes()); // SizeOfHeaders
    pe[0x9C..0x9E].copy_from_slice(&10u16.to_le_bytes()); // Subsystem: EFI_APPLICATION
    pe[0xC4..0xC8].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
                                                          // Section Header ".text" (0x148..0x170).
    pe[0x148..0x150].copy_from_slice(b".text\0\0\0");
    pe[0x150..0x154].copy_from_slice(&0x0200u32.to_le_bytes()); // VirtualSize
    pe[0x154..0x158].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
    pe[0x158..0x15C].copy_from_slice(&0x0200u32.to_le_bytes()); // SizeOfRawData
    pe[0x15C..0x160].copy_from_slice(&0x0200u32.to_le_bytes()); // PointerToRawData
    pe[0x16C..0x170].copy_from_slice(&0x6000_0020u32.to_le_bytes()); // CODE | EXECUTE | READ
                                                                     // .text machine code at 0x200: write "RQEM_UEFI_DISK_OK\r\n" to COM1 (0x3F8) and return 0.
    let mut code = vec![0x66, 0xBA, 0xF8, 0x03]; // mov dx, 0x3f8
    for &b in b"RQEM_UEFI_DISK_OK\r\n" {
        code.push(0xB0); // mov al, imm8
        code.push(b);
        code.push(0xEE); // out dx, al
    }
    code.extend_from_slice(&[0x31, 0xC0, 0xC3]); // xor eax, eax; ret
    pe[0x200..0x200 + code.len()].copy_from_slice(&code);
    pe
}

/// Build a 32 MiB MBR-partitioned FAT16 EFI System Partition containing `\EFI\BOOT\BOOTX64.EFI`.
fn build_fat16_esp_image(bootx64: &[u8]) -> Vec<u8> {
    let total_sectors = 65536usize;
    let part_lba = 2048usize;
    let part_sectors = total_sectors - part_lba; // 63488
    let mut img = vec![0u8; total_sectors * 512];

    // MBR partition 1: bootable EFI System Partition (0xEF).
    let pe_off = 446;
    img[pe_off] = 0x80;
    img[pe_off + 4] = 0xEF;
    img[pe_off + 8..pe_off + 12].copy_from_slice(&(part_lba as u32).to_le_bytes());
    img[pe_off + 12..pe_off + 16].copy_from_slice(&(part_sectors as u32).to_le_bytes());
    img[510] = 0x55;
    img[511] = 0xAA;

    // FAT16 BPB at LBA 2048 (4096-byte clusters, 32-sector FATs, 512 root entries).
    let bpb = part_lba * 512;
    img[bpb..bpb + 3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    img[bpb + 3..bpb + 11].copy_from_slice(b"MSDOS5.0");
    img[bpb + 11..bpb + 13].copy_from_slice(&512u16.to_le_bytes()); // bytes/sector
    img[bpb + 13] = 8; // sectors/cluster
    img[bpb + 14..bpb + 16].copy_from_slice(&1u16.to_le_bytes()); // reserved
    img[bpb + 16] = 2; // FATs
    img[bpb + 17..bpb + 19].copy_from_slice(&512u16.to_le_bytes()); // root entries
    img[bpb + 21] = 0xF8; // media
    img[bpb + 22..bpb + 24].copy_from_slice(&32u16.to_le_bytes()); // sectors/FAT
    img[bpb + 32..bpb + 36].copy_from_slice(&(part_sectors as u32).to_le_bytes());
    img[bpb + 54..bpb + 62].copy_from_slice(b"FAT16   ");
    img[bpb + 510] = 0x55;
    img[bpb + 511] = 0xAA;

    let fat1 = bpb + 512;
    let fat2 = fat1 + 32 * 512;
    let root = fat2 + 32 * 512;
    let data = root + 512 * 32;
    let clus_off = |c: usize| data + (c - 2) * 4096;

    // FAT entries: 0..1 reserved, 2 = EFI dir, 3 = BOOT dir, 4 = BOOTX64.EFI (<= 4 KiB).
    for fat in [fat1, fat2] {
        img[fat..fat + 2].copy_from_slice(&0xFFF8u16.to_le_bytes());
        img[fat + 2..fat + 4].copy_from_slice(&0xFFFFu16.to_le_bytes());
        img[fat + 4..fat + 6].copy_from_slice(&0xFFFFu16.to_le_bytes());
        img[fat + 6..fat + 8].copy_from_slice(&0xFFFFu16.to_le_bytes());
        img[fat + 8..fat + 10].copy_from_slice(&0xFFFFu16.to_le_bytes());
    }

    let write_dirent =
        |buf: &mut [u8], off: usize, name: &[u8; 11], attr: u8, clus: u16, sz: u32| {
            buf[off..off + 11].copy_from_slice(name);
            buf[off + 11] = attr;
            buf[off + 26..off + 28].copy_from_slice(&clus.to_le_bytes());
            buf[off + 28..off + 32].copy_from_slice(&sz.to_le_bytes());
        };

    // Root -> EFI (cluster 2)
    write_dirent(&mut img, root, b"EFI        ", 0x10, 2, 0);
    // EFI -> ., .., BOOT (cluster 3)
    let c2 = clus_off(2);
    write_dirent(&mut img, c2, b".          ", 0x10, 2, 0);
    write_dirent(&mut img, c2 + 32, b"..         ", 0x10, 0, 0);
    write_dirent(&mut img, c2 + 64, b"BOOT       ", 0x10, 3, 0);
    // BOOT -> ., .., BOOTX64.EFI (cluster 4)
    let c3 = clus_off(3);
    write_dirent(&mut img, c3, b".          ", 0x10, 3, 0);
    write_dirent(&mut img, c3 + 32, b"..         ", 0x10, 2, 0);
    write_dirent(
        &mut img,
        c3 + 64,
        b"BOOTX64 EFI",
        0x20,
        4,
        bootx64.len() as u32,
    );
    // Cluster 4 -> BOOTX64.EFI payload
    let c4 = clus_off(4);
    img[c4..c4 + bootx64.len()].copy_from_slice(bootx64);
    img
}

#[test]
#[ignore = "requires firmware/edk2-x86_64-code.fd plus Windows WHPX"]
fn edk2_uefi_executes_bootx64_from_virtio_blk_whpx() {
    let exe = env!("CARGO_BIN_EXE_rqem");
    let fw = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("firmware")
        .join("edk2-x86_64-code.fd");
    assert!(fw.exists(), "missing {}", fw.display());

    let efi_app = build_tiny_efi_app();
    let img_bytes = build_fat16_esp_image(&efi_app);
    let img_path = std::env::temp_dir().join(format!("rqem_uefi_esp_{}.img", std::process::id()));
    std::fs::write(&img_path, &img_bytes).expect("write temp FAT16 ESP");

    let mut child = Command::new(exe)
        .args([
            "run",
            "--nographic",
            "--uefi-code",
            fw.to_str().unwrap(),
            "--accel",
            "whpx",
            "--memory-mib",
            "256",
            "--disk",
            img_path.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rqem for UEFI disk boot test");

    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });

    let deadline = Instant::now() + Duration::from_secs(180);
    let mut saw_expand = false;
    let mut saw_marker = false;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                if line.contains(r"FSOpen: Open '\EFI\BOOT\BOOTX64.EFI' Success") {
                    saw_expand = true;
                }
                if line.contains("RQEM_UEFI_DISK_OK") {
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
    let _ = std::fs::remove_file(&img_path);

    assert!(saw_expand, "EDK II did not open \\EFI\\BOOT\\BOOTX64.EFI");
    assert!(
        saw_marker,
        "EDK II did not execute BOOTX64.EFI from virtio-blk"
    );
}

#[test]
#[ignore = "requires RQEM_LINUX_KERNEL and RQEM_LINUX_INITRD plus Windows WHPX"]
fn alpine_linux_discovers_acpi_and_uses_ioapic_whpx() {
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

    let deadline = Instant::now() + Duration::from_secs(150);
    let mut saw_acpi_madt = false;
    let mut saw_ioapic = false;
    let mut saw_init = false;
    let mut saw_ioapic_irq = false;

    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                if line.contains("ACPI: APIC") || line.contains("ACPI: LAPIC") {
                    saw_acpi_madt = true;
                }
                if line.contains("IOAPIC[0]") {
                    saw_ioapic = true;
                }
                if !saw_init && line.contains("Run /bin/sh as init process") {
                    saw_init = true;
                    std::thread::sleep(Duration::from_millis(500));
                    writeln!(
                        stdin,
                        "/bin/busybox mkdir -p /proc && /bin/busybox mount -t proc proc /proc && /bin/busybox cat /proc/interrupts; echo RQEM_IOAPIC_DONE"
                    )
                    .expect("write to guest stdin");
                    stdin.flush().expect("flush guest stdin");
                } else if saw_init && line.contains("IO-APIC") {
                    saw_ioapic_irq = true;
                } else if saw_init && line.trim() == "RQEM_IOAPIC_DONE" {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let _ = child.kill();
    let _ = child.wait();

    assert!(saw_acpi_madt, "Linux did not discover ACPI MADT");
    assert!(saw_ioapic, "Linux did not detect IOAPIC[0]");
    assert!(saw_init, "guest never reached /bin/sh init");
    assert!(
        saw_ioapic_irq,
        "/proc/interrupts did not show IO-APIC routed interrupts"
    );
}
