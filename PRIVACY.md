# Privacy Policy — RQEM

**Last updated:** 2026  
**Developer:** Jojin John

RQEM (**Rust Quick Emulator**) is a local-only, open-source virtual machine monitor.

## 1. No Telemetry or Data Collection
- RQEM **does not** collect, log, or transmit analytics, crash reports, hardware identifiers, or usage telemetry.
- RQEM **does not** require an account, login, or license server.

## 2. Local Files & Storage
- Disk images (`.qcow2`, `.raw`), CD-ROM ISOs (`.iso`), kernel/initrd images, and VM settings stay entirely on your local machine.
- Firmware binaries (`bios-256k.bin`, `vgabios-stdvga.bin`) are bundled locally in `firmware/`.

## 3. Networking (SLIRP NAT)
- When guest networking is enabled (`--net user` or Networking: ON), RQEM provides a local user-mode NAT stack (`10.0.2.2` gateway, `10.0.2.15` guest IP).
- Outbound TCP/UDP connections initiated by your **guest OS** are proxied through your host network stack (including DNS queries to `10.0.2.3` forwarded to `8.8.8.8:53` unless networking is disabled with `--net none` or Networking: OFF).
- RQEM itself makes no background network requests.

## 4. Contact
Questions regarding this privacy policy can be sent to **jojinn1709@gmail.com** or opened at [github.com/jojin1709/rqem/issues](https://github.com/jojin1709/rqem/issues).
