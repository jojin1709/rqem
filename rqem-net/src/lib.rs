//! `rqem-net` — pure-Rust user-mode NAT (SLIRP) stack for RQEM guests.
//!
//! Modelled on QEMU `-netdev user` addressing:
//! - gateway `10.0.2.2/24` (also answers ARP/ICMP via smoltcp),
//! - guest `10.0.2.15` assigned by the built-in DHCP server below,
//! - DNS proxy endpoint `10.0.2.3` forwarded to the host resolver
//!   (`8.8.8.8` in v0.1).
//!
//! Architecture: a [`smoltcp`] `Interface` on an Ethernet channel device.
//! The virtio-net device pushes guest TX frames into `to_stack` and pops
//! delivered frames from `from_stack` (both shared queues). A poller
//! thread runs `Slirp::poll`.
//!
//! NAT: smoltcp sockets cannot spoof source IPs, so outbound flows are
//! handled by *sniffing* first packets on raw sockets: on a new TCP SYN
//! (or first UDP datagram) to a non-local destination we add the remote
//! IP as a secondary interface address, bind a smoltcp socket to that
//! (IP, port), re-feed the original frame, and bridge the socket to a
//! host `std::net` stream/socket. Unused secondary addresses are reaped once
//! no active TCP or UDP session references them.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant as StdInstant};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{raw, tcp, udp};
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{
    EthernetAddress, HardwareAddress, IpCidr, IpEndpoint, IpListenEndpoint, IpProtocol, IpVersion,
    Ipv4Address,
};

pub fn gateway_ip() -> Ipv4Address {
    Ipv4Address::new(10, 0, 2, 2)
}
pub fn guest_ip() -> Ipv4Address {
    Ipv4Address::new(10, 0, 2, 15)
}
pub fn dns_ip() -> Ipv4Address {
    Ipv4Address::new(10, 0, 2, 3)
}
pub const GATEWAY_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x02];
pub const DEFAULT_GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];

pub type FrameQueue = Arc<Mutex<VecDeque<Vec<u8>>>>;

const MAX_FRAME_QUEUE: usize = 512;
const MAX_PENDING_TO_GUEST: usize = 256 * 1024;

fn frame_queue() -> FrameQueue {
    Arc::new(Mutex::new(VecDeque::new()))
}

/// Host-side handles shared with the virtio-net device.
#[derive(Clone)]
pub struct SlirpHandle {
    /// Guest TX frames -> stack.
    pub to_stack: FrameQueue,
    /// Stack replies -> guest RX.
    pub from_stack: FrameQueue,
    /// Total bytes transmitted by the guest.
    pub tx_bytes: Arc<AtomicU64>,
    /// Total bytes delivered to the guest.
    pub rx_bytes: Arc<AtomicU64>,
}

impl SlirpHandle {
    pub fn guest_transmit(&self, frame: Vec<u8>) {
        let len = frame.len() as u64;
        self.tx_bytes.fetch_add(len, Ordering::Relaxed);
        if let Some(reply) = try_handle_icmpv6(&frame) {
            let mut rx = self.from_stack.lock().unwrap();
            if rx.len() < MAX_FRAME_QUEUE {
                rx.push_back(reply);
            }
            return;
        }
        let mut q = self.to_stack.lock().unwrap();
        if q.len() < MAX_FRAME_QUEUE {
            q.push_back(frame);
        }
    }
    pub fn guest_receive(&self) -> Option<Vec<u8>> {
        let frame = self.from_stack.lock().unwrap().pop_front()?;
        self.rx_bytes
            .fetch_add(frame.len() as u64, Ordering::Relaxed);
        Some(frame)
    }
    /// Returns `(tx_bytes, rx_bytes)` transferred since start.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.tx_bytes.load(Ordering::Relaxed),
            self.rx_bytes.load(Ordering::Relaxed),
        )
    }
}

// --- smoltcp channel device -------------------------------------------------

struct ChanDev {
    inbox: FrameQueue,
    outbox: FrameQueue,
}

struct RxTok(Vec<u8>);
impl RxToken for RxTok {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(mut self, f: F) -> R {
        f(&mut self.0)
    }
}

struct TxTok {
    buf: Vec<u8>,
    outbox: FrameQueue,
}
impl TxToken for TxTok {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let TxTok { mut buf, outbox } = self;
        let r = f(&mut buf[..len]);
        buf.truncate(len);
        let mut q = outbox.lock().unwrap();
        if q.len() < MAX_FRAME_QUEUE {
            q.push_back(buf);
        }
        r
    }
}

impl Device for ChanDev {
    type RxToken<'a> = RxTok;
    type TxToken<'a> = TxTok;

    fn receive(&mut self, _ts: SmolInstant) -> Option<(RxTok, TxTok)> {
        let frame = self.inbox.lock().unwrap().pop_front()?;
        Some((
            RxTok(frame),
            TxTok {
                buf: vec![0; 1514],
                outbox: self.outbox.clone(),
            },
        ))
    }

    fn transmit(&mut self, _ts: SmolInstant) -> Option<TxTok> {
        Some(TxTok {
            buf: vec![0; 1514],
            outbox: self.outbox.clone(),
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ethernet;
        c.max_transmission_unit = 1500;
        c
    }
}

// --- sessions ---------------------------------------------------------------

struct TcpSession {
    handle: SocketHandle,
    peer_ip: Ipv4Address,
    peer_port: u16,
    remote_ip: Ipv4Address,
    remote_port: u16,
    stream_slot: Arc<Mutex<Option<Arc<Mutex<TcpStream>>>>>,
    connect_failed: Arc<AtomicBool>,
    pending_to_guest: Vec<u8>,
}

struct UdpSession {
    handle: SocketHandle,
    peer_ip: Ipv4Address,
    peer_port: u16,
    remote_ip: Ipv4Address,
    remote_port: u16,
    host: UdpSocket,
}

// --- SLIRP ------------------------------------------------------------------

/// Protocol for a SLIRP port forwarding rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ForwardProto {
    #[default]
    Tcp,
    Udp,
}

/// Port forwarding rule: host `127.0.0.1:host_port` -> guest `10.0.2.15:guest_port`.
/// Accepts `"2222:22"` (TCP default), `"tcp:2222:22"`, or `"udp:5353:53"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortForwardRule {
    pub proto: ForwardProto,
    pub host_port: u16,
    pub guest_port: u16,
}

impl PortForwardRule {
    pub fn parse(s: &str) -> Option<Self> {
        let t = s.trim();
        let (proto, rest) = if let Some(r) = t.strip_prefix("tcp:") {
            (ForwardProto::Tcp, r)
        } else if let Some(r) = t.strip_prefix("udp:") {
            (ForwardProto::Udp, r)
        } else {
            (ForwardProto::Tcp, t)
        };
        let (h, g) = rest.split_once(':')?;
        let host_port: u16 = h.trim().parse().ok()?;
        let guest_port: u16 = g.trim().parse().ok()?;
        if host_port == 0 || guest_port == 0 {
            return None;
        }
        Some(Self {
            proto,
            host_port,
            guest_port,
        })
    }

    pub fn format_pair(self) -> String {
        match self.proto {
            ForwardProto::Tcp => format!("{}:{}", self.host_port, self.guest_port),
            ForwardProto::Udp => format!("udp:{}:{}", self.host_port, self.guest_port),
        }
    }
}

struct ForwardListener {
    rule: PortForwardRule,
    listener: TcpListener,
}

struct ForwardSession {
    handle: SocketHandle,
    stream: TcpStream,
    pending_to_guest: Vec<u8>,
}

struct UdpForward {
    rule: PortForwardRule,
    host: UdpSocket,
    handle: SocketHandle,
    last_peer: Option<SocketAddr>,
}

const MAX_FORWARD_SESSIONS: usize = 32;

pub struct Slirp {
    iface: Interface,
    sockets: SocketSet<'static>,
    dev: ChanDev,
    handle: SlirpHandle,
    dhcp_handle: SocketHandle,
    raw_tcp_handle: SocketHandle,
    raw_udp_handle: SocketHandle,
    tcp_sessions: Vec<TcpSession>,
    udp_sessions: Vec<UdpSession>,
    forward_listeners: Vec<ForwardListener>,
    forward_sessions: Vec<ForwardSession>,
    udp_forwards: Vec<UdpForward>,
    next_ephemeral_port: u16,
    secondary_ips: Vec<Ipv4Address>,
    guest_mac: EthernetAddress,
    started: StdInstant,
}

impl Slirp {
    pub fn new(guest_mac: [u8; 6]) -> (Self, SlirpHandle) {
        let to_stack = frame_queue();
        let from_stack = frame_queue();
        let handle = SlirpHandle {
            to_stack: Arc::clone(&to_stack),
            from_stack: Arc::clone(&from_stack),
            tx_bytes: Arc::new(AtomicU64::new(0)),
            rx_bytes: Arc::new(AtomicU64::new(0)),
        };
        let mut dev = ChanDev {
            inbox: to_stack,
            outbox: from_stack,
        };
        let cfg = Config::new(HardwareAddress::Ethernet(EthernetAddress::from_bytes(
            &GATEWAY_MAC,
        )));
        let mut iface = Interface::new(cfg, &mut dev, SmolInstant::now());
        iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(gateway_ip().into(), 24));
            let _ = addrs.push(IpCidr::new(dns_ip().into(), 32));
        });
        let mut sockets = SocketSet::new(vec![]);
        let dhcp = udp::Socket::new(
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0; 2048]),
            udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 8], vec![0; 2048]),
        );
        let dhcp_handle = sockets.add(dhcp);
        sockets
            .get_mut::<udp::Socket>(dhcp_handle)
            .bind(IpListenEndpoint {
                addr: None,
                port: 67,
            })
            .expect("bind dhcp");
        let raw_tcp = raw::Socket::new(
            IpVersion::Ipv4,
            IpProtocol::Tcp,
            raw::PacketBuffer::new(vec![raw::PacketMetadata::EMPTY; 8], vec![0; 2048]),
            raw::PacketBuffer::new(vec![raw::PacketMetadata::EMPTY; 8], vec![0; 2048]),
        );
        let raw_udp = raw::Socket::new(
            IpVersion::Ipv4,
            IpProtocol::Udp,
            raw::PacketBuffer::new(vec![raw::PacketMetadata::EMPTY; 8], vec![0; 2048]),
            raw::PacketBuffer::new(vec![raw::PacketMetadata::EMPTY; 8], vec![0; 2048]),
        );
        let raw_tcp_handle = sockets.add(raw_tcp);
        let raw_udp_handle = sockets.add(raw_udp);
        let ret_handle = handle.clone();
        (
            Self {
                iface,
                sockets,
                dev,
                handle,
                dhcp_handle,
                raw_tcp_handle,
                raw_udp_handle,
                tcp_sessions: Vec::new(),
                udp_sessions: Vec::new(),
                forward_listeners: Vec::new(),
                forward_sessions: Vec::new(),
                udp_forwards: Vec::new(),
                next_ephemeral_port: 49152,
                secondary_ips: Vec::new(),
                guest_mac: EthernetAddress::from_bytes(&guest_mac),
                started: StdInstant::now(),
            },
            ret_handle,
        )
    }

    /// Replace the shared TX/RX byte counters (used to feed live GUI stats).
    pub fn set_counters(&mut self, tx: Arc<AtomicU64>, rx: Arc<AtomicU64>) {
        self.handle.tx_bytes = tx;
        self.handle.rx_bytes = rx;
    }

    /// Spawn the poller thread; returns immediately with a device handle.
    pub fn spawn(self) -> SlirpHandle {
        let stop = Arc::new(AtomicBool::new(false));
        let (handle, _join) = self.spawn_stoppable(stop);
        handle
    }

    /// Spawn the poller thread with a stop signal and return `(SlirpHandle, JoinHandle)`.
    pub fn spawn_stoppable(
        self,
        stop: Arc<AtomicBool>,
    ) -> (SlirpHandle, std::thread::JoinHandle<()>) {
        let handle = self.handle.clone();
        let join = std::thread::spawn(move || {
            let mut slirp = self;
            while !stop.load(Ordering::Relaxed) {
                slirp.poll();
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        (handle, join)
    }

    fn now(&self) -> SmolInstant {
        SmolInstant::from_millis(self.started.elapsed().as_millis() as i64)
    }

    /// Bind host TCP/UDP listeners (`127.0.0.1:host_port`) that forward into
    /// guest `10.0.2.15:guest_port`. Bind errors are returned as warnings
    /// without failing valid rules.
    pub fn set_port_forwards(&mut self, rules: &[PortForwardRule]) -> Vec<String> {
        self.forward_listeners.clear();
        for uf in self.udp_forwards.drain(..) {
            self.sockets.remove(uf.handle);
        }
        let mut errs = Vec::new();
        for &rule in rules {
            match rule.proto {
                ForwardProto::Tcp => match TcpListener::bind(("127.0.0.1", rule.host_port)) {
                    Ok(listener) => {
                        let _ = listener.set_nonblocking(true);
                        self.forward_listeners
                            .push(ForwardListener { rule, listener });
                    }
                    Err(e) => errs.push(format!("tcp port {}: {e}", rule.host_port)),
                },
                ForwardProto::Udp => match UdpSocket::bind(("127.0.0.1", rule.host_port)) {
                    Ok(host) => {
                        let _ = host.set_nonblocking(true);
                        let local_port = self.next_ephemeral_port;
                        self.next_ephemeral_port = if self.next_ephemeral_port >= 65000 {
                            49152
                        } else {
                            self.next_ephemeral_port + 1
                        };
                        let mut sock = udp::Socket::new(
                            udp::PacketBuffer::new(
                                vec![udp::PacketMetadata::EMPTY; 16],
                                vec![0; 4096],
                            ),
                            udp::PacketBuffer::new(
                                vec![udp::PacketMetadata::EMPTY; 16],
                                vec![0; 4096],
                            ),
                        );
                        if sock
                            .bind(IpListenEndpoint {
                                addr: Some(gateway_ip().into()),
                                port: local_port,
                            })
                            .is_ok()
                        {
                            let handle = self.sockets.add(sock);
                            self.udp_forwards.push(UdpForward {
                                rule,
                                host,
                                handle,
                                last_peer: None,
                            });
                        } else {
                            errs.push(format!("udp port {}: smoltcp bind failed", rule.host_port));
                        }
                    }
                    Err(e) => errs.push(format!("udp port {}: {e}", rule.host_port)),
                },
            }
        }
        errs
    }

    pub fn poll(&mut self) {
        let now = self.now();
        self.iface.poll(now, &mut self.dev, &mut self.sockets);
        self.serve_dhcp();
        self.sniff_new_flows();
        self.accept_port_forwards();
        self.bridge_sessions();
        self.bridge_forward_sessions();
        self.bridge_udp_forwards();
        let now = self.now();
        self.iface.poll(now, &mut self.dev, &mut self.sockets);
    }

    fn bridge_udp_forwards(&mut self) {
        let mut buf = [0u8; 2048];
        for uf in &mut self.udp_forwards {
            let sock = self.sockets.get_mut::<udp::Socket>(uf.handle);
            // Host -> guest
            while let Ok((n, peer)) = uf.host.recv_from(&mut buf) {
                uf.last_peer = Some(peer);
                let _ = sock.send_slice(
                    &buf[..n],
                    IpEndpoint {
                        addr: guest_ip().into(),
                        port: uf.rule.guest_port,
                    },
                );
            }
            // Guest -> host
            while let Ok((n, _src)) = sock.recv_slice(&mut buf) {
                if let Some(peer) = uf.last_peer {
                    let _ = uf.host.send_to(&buf[..n], peer);
                }
            }
        }
    }

    fn accept_port_forwards(&mut self) {
        let mut accepted = Vec::new();
        for fl in &self.forward_listeners {
            while self.forward_sessions.len() + accepted.len() < MAX_FORWARD_SESSIONS {
                match fl.listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(true);
                        accepted.push((fl.rule.guest_port, stream));
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        for (guest_port, stream) in accepted {
            let local_port = self.next_ephemeral_port;
            self.next_ephemeral_port = if self.next_ephemeral_port >= 65000 {
                49152
            } else {
                self.next_ephemeral_port + 1
            };
            let mut sock = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 8192]),
                tcp::SocketBuffer::new(vec![0; 8192]),
            );
            let dst = IpEndpoint::new(guest_ip().into(), guest_port);
            if sock.connect(self.iface.context(), dst, local_port).is_ok() {
                let handle = self.sockets.add(sock);
                self.forward_sessions.push(ForwardSession {
                    handle,
                    stream,
                    pending_to_guest: Vec::new(),
                });
            }
        }
    }

    fn bridge_forward_sessions(&mut self) {
        let mut i = 0;
        while i < self.forward_sessions.len() {
            let mut dead = false;
            {
                let sess = &mut self.forward_sessions[i];
                let sock = self.sockets.get_mut::<tcp::Socket>(sess.handle);
                // Host -> guest
                if sess.pending_to_guest.len() < MAX_PENDING_TO_GUEST {
                    let mut buf = [0u8; 4096];
                    match sess.stream.read(&mut buf) {
                        Ok(0) => sock.close(),
                        Ok(n) => sess.pending_to_guest.extend_from_slice(&buf[..n]),
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(_) => dead = true,
                    }
                }
                if !sess.pending_to_guest.is_empty() && sock.can_send() {
                    if let Ok(sent) = sock.send_slice(&sess.pending_to_guest) {
                        sess.pending_to_guest.drain(..sent);
                    }
                }
                // Guest -> host
                if sock.can_recv() {
                    let mut buf = [0u8; 4096];
                    if let Ok(n) = sock.recv_slice(&mut buf) {
                        if n > 0 && sess.stream.write_all(&buf[..n]).is_err() {
                            dead = true;
                        }
                    }
                }
                if !sock.is_open()
                    || (matches!(sock.state(), tcp::State::Closed)
                        && sess.pending_to_guest.is_empty())
                {
                    dead = true;
                }
            }
            if dead {
                let sess = self.forward_sessions.swap_remove(i);
                self.sockets.remove(sess.handle);
            } else {
                i += 1;
            }
        }
    }

    fn ensure_secondary_ip(&mut self, ip: Ipv4Address) {
        if ip == gateway_ip() || ip == dns_ip() || self.secondary_ips.contains(&ip) {
            return;
        }
        if self.secondary_ips.len() >= 64 {
            return; // documented v0.1 cap
        }
        self.iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(IpCidr::new(ip.into(), 32));
        });
        // No explicit route needed: the secondary /32 is a local address,
        // and replies to the guest are on-link (10.0.2.0/24).
        self.secondary_ips.push(ip);
    }

    fn refeed(&self, ip_packet: &[u8]) {
        // Wrap the sniffed IP packet back into an Ethernet frame so the
        // freshly created socket sees the original SYN/first datagram.
        let mut frame = Vec::with_capacity(14 + ip_packet.len());
        frame.extend_from_slice(&GATEWAY_MAC);
        frame.extend_from_slice(self.guest_mac.as_bytes());
        frame.extend_from_slice(&[0x08, 0x00]);
        frame.extend_from_slice(ip_packet);
        self.handle.to_stack.lock().unwrap().push_back(frame);
    }

    fn sniff_new_flows(&mut self) {
        // --- TCP SYN sniff ---
        loop {
            let mut buf = vec![0u8; 2048];
            let res = self
                .sockets
                .get_mut::<raw::Socket>(self.raw_tcp_handle)
                .recv_slice(&mut buf);
            let Ok(len) = res else { break };
            let packet = buf[..len].to_vec();
            let Some((src_ip, src_port, dst_ip, dst_port, syn)) = parse_tcp(&packet) else {
                continue;
            };
            if !syn || dst_ip == gateway_ip() || dst_ip == dns_ip() {
                continue;
            }
            if self.tcp_session_exists(src_ip, src_port, dst_ip, dst_port) {
                continue;
            }
            self.ensure_secondary_ip(dst_ip);
            let mut sock = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0; 8192]),
                tcp::SocketBuffer::new(vec![0; 8192]),
            );
            let _ = sock.listen(IpListenEndpoint {
                addr: Some(dst_ip.into()),
                port: dst_port,
            });
            let handle = self.sockets.add(sock);
            self.tcp_sessions.push(TcpSession {
                handle,
                peer_ip: src_ip,
                peer_port: src_port,
                remote_ip: dst_ip,
                remote_port: dst_port,
                stream_slot: Arc::new(Mutex::new(None)),
                connect_failed: Arc::new(AtomicBool::new(false)),
                pending_to_guest: Vec::new(),
            });
            self.start_connect(dst_ip, dst_port, self.tcp_sessions.len() - 1);
            self.refeed(&packet);
        }
        // --- UDP first-packet sniff ---
        loop {
            let mut buf = vec![0u8; 2048];
            let res = self
                .sockets
                .get_mut::<raw::Socket>(self.raw_udp_handle)
                .recv_slice(&mut buf);
            let Ok(len) = res else { break };
            let packet = buf[..len].to_vec();
            let Some((src_ip, src_port, dst_ip, dst_port)) = parse_udp(&packet) else {
                continue;
            };
            if dst_ip == gateway_ip() {
                continue; // DHCP handled by the dedicated socket
            }
            if self.udp_session_exists(src_ip, src_port, dst_ip, dst_port) {
                continue;
            }
            self.ensure_secondary_ip(dst_ip);
            let mut sock = udp::Socket::new(
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 16], vec![0; 2048]),
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 16], vec![0; 2048]),
            );
            let _ = sock.bind(IpListenEndpoint {
                addr: Some(dst_ip.into()),
                port: dst_port,
            });
            let handle = self.sockets.add(sock);
            let remote_addr: SocketAddr = if dst_ip == dns_ip() {
                SocketAddr::from(([8, 8, 8, 8], 53))
            } else {
                (to_std_ipv4(dst_ip), dst_port).into()
            };
            let host = match UdpSocket::bind("0.0.0.0:0") {
                Ok(s) => {
                    let _ = s.connect(remote_addr);
                    let _ = s.set_nonblocking(true);
                    s
                }
                Err(_) => continue,
            };
            self.udp_sessions.push(UdpSession {
                handle,
                peer_ip: src_ip,
                peer_port: src_port,
                remote_ip: dst_ip,
                remote_port: dst_port,
                host,
            });
            self.refeed(&packet);
        }
    }

    fn start_connect(&self, ip: Ipv4Address, port: u16, idx: usize) {
        let slot = Arc::clone(&self.tcp_sessions[idx].stream_slot);
        let failed = Arc::clone(&self.tcp_sessions[idx].connect_failed);
        std::thread::spawn(move || {
            let addr = SocketAddr::from((to_std_ipv4(ip), port));
            match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                Ok(stream) => {
                    let _ = stream.set_nonblocking(true);
                    let _ = stream.set_nodelay(true);
                    *slot.lock().unwrap() = Some(Arc::new(Mutex::new(stream)));
                }
                Err(_) => {
                    failed.store(true, Ordering::Relaxed);
                }
            }
        });
    }

    fn tcp_session_exists(
        &self,
        a_ip: Ipv4Address,
        a_port: u16,
        b_ip: Ipv4Address,
        b_port: u16,
    ) -> bool {
        self.tcp_sessions.iter().any(|s| {
            (s.peer_ip == a_ip
                && s.peer_port == a_port
                && s.remote_ip == b_ip
                && s.remote_port == b_port)
                || (s.peer_ip == b_ip
                    && s.peer_port == b_port
                    && s.remote_ip == a_ip
                    && s.remote_port == a_port)
        })
    }

    fn udp_session_exists(
        &self,
        a_ip: Ipv4Address,
        a_port: u16,
        b_ip: Ipv4Address,
        b_port: u16,
    ) -> bool {
        self.udp_sessions.iter().any(|s| {
            (s.peer_ip == a_ip
                && s.peer_port == a_port
                && s.remote_ip == b_ip
                && s.remote_port == b_port)
                || (s.peer_ip == b_ip
                    && s.peer_port == b_port
                    && s.remote_ip == a_ip
                    && s.remote_port == a_port)
        })
    }

    fn bridge_sessions(&mut self) {
        // TCP bridges.
        let mut dead_tcp = Vec::new();
        for i in 0..self.tcp_sessions.len() {
            if self.tcp_sessions[i].connect_failed.load(Ordering::Relaxed) {
                let sock = self
                    .sockets
                    .get_mut::<tcp::Socket>(self.tcp_sessions[i].handle);
                sock.abort();
                dead_tcp.push(i);
                continue;
            }
            // Pick up finished connect.
            let stream_opt = self.tcp_sessions[i].stream_slot.lock().unwrap().clone();
            if stream_opt.is_none() {
                continue;
            }
            let stream = stream_opt.unwrap();
            // guest -> host
            {
                let sock = self
                    .sockets
                    .get_mut::<tcp::Socket>(self.tcp_sessions[i].handle);
                let mut buf = [0u8; 8192];
                loop {
                    match sock.recv_slice(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut g = stream.lock().unwrap();
                            if g.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            // host -> guest (buffered for partial sends, bounded)
            let mut host_eof = false;
            if self.tcp_sessions[i].pending_to_guest.len() < MAX_PENDING_TO_GUEST {
                let mut g = stream.lock().unwrap();
                let mut buf = [0u8; 8192];
                loop {
                    if self.tcp_sessions[i].pending_to_guest.len() >= MAX_PENDING_TO_GUEST {
                        break;
                    }
                    match g.read(&mut buf) {
                        Ok(0) => {
                            host_eof = true;
                            break;
                        }
                        Ok(n) => self.tcp_sessions[i]
                            .pending_to_guest
                            .extend_from_slice(&buf[..n]),
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            host_eof = true;
                            break;
                        }
                    }
                }
            }
            let sock = self
                .sockets
                .get_mut::<tcp::Socket>(self.tcp_sessions[i].handle);
            if !self.tcp_sessions[i].pending_to_guest.is_empty() {
                if let Ok(n) = sock.send_slice(&self.tcp_sessions[i].pending_to_guest) {
                    self.tcp_sessions[i].pending_to_guest.drain(..n);
                }
            }
            if host_eof && self.tcp_sessions[i].pending_to_guest.is_empty() {
                sock.close();
            }
            if sock.state() == tcp::State::Closed {
                dead_tcp.push(i);
            }
        }
        for i in dead_tcp.into_iter().rev() {
            let s = self.tcp_sessions.swap_remove(i);
            self.sockets.remove(s.handle);
        }
        // UDP bridges.
        for i in 0..self.udp_sessions.len() {
            let (peer_ip, peer_port, _rip, _rport) = {
                let s = &self.udp_sessions[i];
                (s.peer_ip, s.peer_port, s.remote_ip, s.remote_port)
            };
            // guest -> host
            {
                let sock = self
                    .sockets
                    .get_mut::<udp::Socket>(self.udp_sessions[i].handle);
                let mut buf = [0u8; 2048];
                while let Ok((n, _endpoint)) = sock.recv_slice(&mut buf) {
                    let _ = self.udp_sessions[i].host.send(&buf[..n]);
                }
            }
            // host -> guest
            {
                let mut buf = [0u8; 2048];
                while let Ok(n) = self.udp_sessions[i].host.recv(&mut buf) {
                    let sock = self
                        .sockets
                        .get_mut::<udp::Socket>(self.udp_sessions[i].handle);
                    let _ = sock.send_slice(
                        &buf[..n],
                        IpEndpoint {
                            addr: peer_ip.into(),
                            port: peer_port,
                        },
                    );
                }
            }
        }
        self.reap_unused_secondary_ips();
    }

    fn reap_unused_secondary_ips(&mut self) {
        if self.secondary_ips.is_empty() {
            return;
        }
        let mut stale = Vec::new();
        self.secondary_ips.retain(|&ip| {
            let in_use = self.tcp_sessions.iter().any(|s| s.remote_ip == ip)
                || self.udp_sessions.iter().any(|s| s.remote_ip == ip);
            if !in_use {
                stale.push(ip);
            }
            in_use
        });
        if !stale.is_empty() {
            self.iface.update_ip_addrs(|addrs| {
                addrs.retain(|cidr| {
                    let addr = cidr.address();
                    !stale.iter().any(|s| addr == (*s).into())
                });
            });
        }
    }

    fn serve_dhcp(&mut self) {
        loop {
            let mut buf = vec![0u8; 2048];
            let sock = self.sockets.get_mut::<udp::Socket>(self.dhcp_handle);
            let Ok((n, _endpoint)) = sock.recv_slice(&mut buf) else {
                break;
            };
            let Some(reply) = build_dhcp_reply(&buf[..n]) else {
                continue;
            };
            let sock = self.sockets.get_mut::<udp::Socket>(self.dhcp_handle);
            let _ = sock.send_slice(
                &reply,
                IpEndpoint {
                    addr: Ipv4Address::BROADCAST.into(),
                    port: 68,
                },
            );
        }
    }
}

fn to_std_ipv4(ip: Ipv4Address) -> Ipv4Addr {
    let b = ip.as_bytes();
    Ipv4Addr::new(b[0], b[1], b[2], b[3])
}

// --- packet parsing helpers (manual, smoltcp-version independent) ----------

fn ip_payload(packet: &[u8]) -> Option<(&[u8], Ipv4Address, Ipv4Address)> {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return None;
    }
    let ihl = ((packet[0] & 0x0F) as usize) * 4;
    if packet.len() < ihl {
        return None;
    }
    let src = Ipv4Address::new(packet[12], packet[13], packet[14], packet[15]);
    let dst = Ipv4Address::new(packet[16], packet[17], packet[18], packet[19]);
    Some((&packet[ihl..], src, dst))
}

fn parse_tcp(packet: &[u8]) -> Option<(Ipv4Address, u16, Ipv4Address, u16, bool)> {
    let (seg, src, dst) = ip_payload(packet)?;
    if seg.len() < 20 {
        return None;
    }
    let sport = u16::from_be_bytes([seg[0], seg[1]]);
    let dport = u16::from_be_bytes([seg[2], seg[3]]);
    let flags = seg[13];
    let syn = flags & 0x02 != 0 && flags & 0x10 == 0;
    Some((src, sport, dst, dport, syn))
}

fn parse_udp(packet: &[u8]) -> Option<(Ipv4Address, u16, Ipv4Address, u16)> {
    let (seg, src, dst) = ip_payload(packet)?;
    if seg.len() < 8 {
        return None;
    }
    let sport = u16::from_be_bytes([seg[0], seg[1]]);
    let dport = u16::from_be_bytes([seg[2], seg[3]]);
    Some((src, sport, dst, dport))
}

// --- DHCP server (manual, on top of a smoltcp UDP socket bound to :67) -----

fn build_dhcp_reply(req: &[u8]) -> Option<Vec<u8>> {
    if req.len() < 240 || req[0] != 1 {
        return None;
    }
    let xid = &req[4..8];
    let chaddr = &req[28..44];
    // Find message type (option 53); default to DISCOVER handling.
    let mut msg_type = 1u8;
    let mut i = 236usize;
    while i < req.len() {
        match req[i] {
            255 => break,
            0 => i += 1,
            _ => {
                if i + 1 >= req.len() {
                    break;
                }
                let olen = req[i + 1] as usize;
                if req[i] == 53 && olen >= 1 && i + 2 < req.len() {
                    msg_type = req[i + 2];
                }
                i += 2 + olen;
            }
        }
    }
    let resp_type = if msg_type == 3 { 5 } else { 2 }; // REQUEST->ACK else OFFER
    let mut out = vec![0u8; 300];
    out[0] = 2; // BOOTREPLY
    out[1] = 1; // htype Ethernet
    out[2] = 6; // hlen
    out[4..8].copy_from_slice(xid);
    out[10..12].copy_from_slice(&[0x80, 0x00]); // flags: broadcast reply
    out[16..20].copy_from_slice(guest_ip().as_bytes()); // yiaddr
    out[20..24].copy_from_slice(gateway_ip().as_bytes()); // siaddr
    out[28..44].copy_from_slice(chaddr);
    out[236..240].copy_from_slice(&[99, 130, 83, 99]);
    let mut opts: Vec<u8> = Vec::new();
    let mut opt = |code: u8, data: &[u8]| {
        opts.push(code);
        opts.push(data.len() as u8);
        opts.extend_from_slice(data);
    };
    opt(53, &[resp_type]);
    opt(54, gateway_ip().as_bytes());
    opt(51, &86400u32.to_be_bytes());
    opt(1, &[255, 255, 255, 0]);
    opt(3, gateway_ip().as_bytes());
    opt(6, dns_ip().as_bytes());
    opt(28, &[10, 0, 2, 255]);
    opts.push(255);
    out[240..240 + opts.len()].copy_from_slice(&opts);
    Some(out)
}

fn icmpv6_checksum(src: &[u8; 16], dst: &[u8; 16], icmp: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in src.as_chunks::<2>().0 {
        sum += u16::from_be_bytes(*chunk) as u32;
    }
    for chunk in dst.as_chunks::<2>().0 {
        sum += u16::from_be_bytes(*chunk) as u32;
    }
    sum += icmp.len() as u32;
    sum += 58u32;
    for chunk in icmp.chunks(2) {
        let w = if chunk.len() == 2 {
            u16::from_be_bytes([chunk[0], chunk[1]])
        } else {
            u16::from_be_bytes([chunk[0], 0])
        };
        sum += w as u32;
    }
    while (sum >> 16) != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Respond to ICMPv6 Router Solicitation (133) and Neighbor Solicitation (135)
/// for RQEM's virtual IPv6 gateway (`fe80::5054:ff:fe12:3402` / `fd00:10:0:2::/64`)
/// so Linux guests do not stall on IPv6 DAD/SLAAC timeouts.
fn try_handle_icmpv6(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.len() < 14 + 40 + 8 {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != 0x86DD {
        return None;
    }
    let ip6 = &frame[14..];
    if (ip6[0] >> 4) != 6 || ip6[6] != 58 {
        return None;
    }
    let icmp = &ip6[40..];
    let icmp_type = icmp[0];
    let guest_mac: [u8; 6] = frame[6..12].try_into().ok()?;
    let guest_ip: [u8; 16] = ip6[8..24].try_into().ok()?;
    let gw_ll: [u8; 16] = [
        0xFE, 0x80, 0, 0, 0, 0, 0, 0, 0x50, 0x54, 0x00, 0xFF, 0xFE, 0x12, 0x34, 0x02,
    ];

    let mut icmp_pkt: Vec<u8> = match icmp_type {
        133 => {
            let mut ra = vec![0u8; 48];
            ra[0] = 134;
            ra[4] = 64;
            ra[6..8].copy_from_slice(&1800u16.to_be_bytes());
            ra[16] = 3;
            ra[17] = 4;
            ra[18] = 64;
            ra[19] = 0xC0;
            ra[20..24].copy_from_slice(&86400u32.to_be_bytes());
            ra[24..28].copy_from_slice(&14400u32.to_be_bytes());
            ra[32..40].copy_from_slice(&[0xFD, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x02]);
            ra
        }
        135 if icmp.len() >= 24 => {
            let target: [u8; 16] = icmp[8..24].try_into().ok()?;
            if target != gw_ll
                && target != [0xFD, 0x00, 0, 0x10, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 2]
            {
                return None;
            }
            let mut na = vec![0u8; 32];
            na[0] = 136;
            na[4] = 0xE0;
            na[8..24].copy_from_slice(&target);
            na[24] = 2;
            na[25] = 1;
            na[26..32].copy_from_slice(&GATEWAY_MAC);
            na
        }
        _ => return None,
    };

    let csum = icmpv6_checksum(&gw_ll, &guest_ip, &icmp_pkt);
    icmp_pkt[2..4].copy_from_slice(&csum.to_be_bytes());

    let mut out = Vec::with_capacity(14 + 40 + icmp_pkt.len());
    out.extend_from_slice(&guest_mac);
    out.extend_from_slice(&GATEWAY_MAC);
    out.extend_from_slice(&0x86DDu16.to_be_bytes());
    out.push(0x60);
    out.extend_from_slice(&[0, 0, 0]);
    out.extend_from_slice(&(icmp_pkt.len() as u16).to_be_bytes());
    out.push(58);
    out.push(255);
    out.extend_from_slice(&gw_ll);
    out.extend_from_slice(&guest_ip);
    out.extend_from_slice(&icmp_pkt);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checksum(data: &[u8]) -> u16 {
        let mut sum: u32 = 0;
        let (chunks, rem) = data.as_chunks::<2>();
        for c in chunks {
            sum += u16::from_be_bytes(*c) as u32;
        }
        if let Some(&b) = rem.first() {
            sum += (b as u32) << 8;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xFFFF) + (sum >> 16);
        }
        !(sum as u16)
    }

    fn eth_ip_udp_frame(
        src_mac: [u8; 6],
        ethertype: u16,
        dst_mac: [u8; 6],
        ip_packet: &[u8],
    ) -> Vec<u8> {
        let mut f = Vec::new();
        f.extend_from_slice(&dst_mac);
        f.extend_from_slice(&src_mac);
        f.extend_from_slice(&ethertype.to_be_bytes());
        f.extend_from_slice(ip_packet);
        f
    }

    fn ipv4_packet(proto: u8, src: [u8; 4], dst: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 20];
        p[0] = 0x45;
        p[2..4].copy_from_slice(&((20 + payload.len()) as u16).to_be_bytes());
        p[8] = 64;
        p[9] = proto;
        p[12..16].copy_from_slice(&src);
        p[16..20].copy_from_slice(&dst);
        let c = checksum(&p.clone());
        p[10..12].copy_from_slice(&c.to_be_bytes());
        p.extend_from_slice(payload);
        p
    }

    fn dhcp_discover(xid: u32, mac: [u8; 6]) -> Vec<u8> {
        let mut d = vec![0u8; 300];
        d[0] = 1;
        d[1] = 1;
        d[2] = 6;
        d[4..8].copy_from_slice(&xid.to_be_bytes());
        d[28..34].copy_from_slice(&mac);
        d[236..240].copy_from_slice(&[99, 130, 83, 99]);
        d.extend_from_slice(&[53, 1, 1, 255]);
        let mut udp = vec![0u8; 8];
        udp[0..2].copy_from_slice(&68u16.to_be_bytes());
        udp[2..4].copy_from_slice(&67u16.to_be_bytes());
        udp[4..6].copy_from_slice(&((8 + d.len()) as u16).to_be_bytes());
        udp.extend_from_slice(&d);
        let ip = ipv4_packet(17, [0, 0, 0, 0], [255, 255, 255, 255], &udp);
        eth_ip_udp_frame(mac, 0x0800, [0xFF; 6], &ip)
    }

    fn poll_n(slirp: &mut Slirp, n: usize) {
        for _ in 0..n {
            slirp.poll();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn dhcp_discover_gets_offer_for_guest_ip() {
        let (mut slirp, handle) = Slirp::new(DEFAULT_GUEST_MAC);
        handle.guest_transmit(dhcp_discover(0x1234_5678, DEFAULT_GUEST_MAC));
        poll_n(&mut slirp, 30);
        let reply = handle.guest_receive().expect("DHCP reply frame queued");
        // Ethernet/IP/UDP headers then DHCP.
        assert!(
            reply[0..6] == DEFAULT_GUEST_MAC[..] || reply[0..6] == [0xFF; 6][..],
            "dst = guest MAC or broadcast (DHCP broadcast reply)"
        );
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), 0x0800);
        let ihl = ((reply[14] & 0x0F) as usize) * 4;
        let udp_off = 14 + ihl;
        assert_eq!(
            u16::from_be_bytes([reply[udp_off], reply[udp_off + 1]]),
            67,
            "sport 67"
        );
        let dhcp = &reply[udp_off + 8..];
        assert_eq!(dhcp[0], 2, "BOOTREPLY");
        assert_eq!(
            dhcp[4..8],
            [0x12, 0x34, 0x56, 0x78],
            "xid echo got {:02x?}",
            &dhcp[4..8]
        );
        assert_eq!(&dhcp[16..20], &[10, 0, 2, 15], "yiaddr 10.0.2.15");
        // Option 53 = OFFER(2) present.
        assert!(
            dhcp.windows(3).any(|w| w == [53, 1, 2]),
            "OFFER option present"
        );
    }

    #[test]
    fn port_forward_rule_parse_and_format() {
        let r = PortForwardRule::parse("2222:22").unwrap();
        assert_eq!(r.proto, ForwardProto::Tcp);
        assert_eq!(r.host_port, 2222);
        assert_eq!(r.guest_port, 22);
        assert_eq!(r.format_pair(), "2222:22");
        let u = PortForwardRule::parse("udp:5353:53").unwrap();
        assert_eq!(u.proto, ForwardProto::Udp);
        assert_eq!(u.format_pair(), "udp:5353:53");
        assert!(PortForwardRule::parse("0:22").is_none());
        assert!(PortForwardRule::parse("bad").is_none());
    }

    #[test]
    fn udp_port_forward_binds_cleanly() {
        let (mut slirp, _handle) = Slirp::new(DEFAULT_GUEST_MAC);
        let rule = PortForwardRule::parse("udp:49876:53").unwrap();
        let errs = slirp.set_port_forwards(&[rule]);
        assert!(errs.is_empty(), "unexpected bind errors: {errs:?}");
        assert_eq!(slirp.udp_forwards.len(), 1);
        slirp.set_port_forwards(&[]);
        assert!(slirp.udp_forwards.is_empty());
    }

    #[test]
    fn secondary_ips_are_reaped_when_unused() {
        let (mut slirp, _handle) = Slirp::new(DEFAULT_GUEST_MAC);
        let remote = Ipv4Address::new(93, 184, 216, 34);
        slirp.ensure_secondary_ip(remote);
        assert_eq!(slirp.secondary_ips.len(), 1);
        slirp.reap_unused_secondary_ips();
        assert!(slirp.secondary_ips.is_empty());
    }

    #[test]
    fn slirp_handle_tracks_tx_rx_bytes() {
        let (_slirp, handle) = Slirp::new(DEFAULT_GUEST_MAC);
        assert_eq!(handle.stats(), (0, 0));
        handle.guest_transmit(vec![1, 2, 3, 4]);
        assert_eq!(handle.stats(), (4, 0));
        handle.from_stack.lock().unwrap().push_back(vec![5, 6, 7]);
        assert_eq!(handle.guest_receive().unwrap().len(), 3);
        assert_eq!(handle.stats(), (4, 3));
    }

    #[test]
    fn arp_who_has_gateway_gets_reply() {
        let (mut slirp, handle) = Slirp::new(DEFAULT_GUEST_MAC);
        // ARP request: who-has 10.0.2.2 tell 10.0.2.15
        let mut arp = vec![0u8; 28];
        arp[0..2].copy_from_slice(&1u16.to_be_bytes());
        arp[2..4].copy_from_slice(&0x0800u16.to_be_bytes());
        arp[4] = 6;
        arp[5] = 4;
        arp[6..8].copy_from_slice(&1u16.to_be_bytes());
        arp[8..14].copy_from_slice(&DEFAULT_GUEST_MAC);
        arp[14..18].copy_from_slice(&[10, 0, 2, 15]);
        arp[24..28].copy_from_slice(&[10, 0, 2, 2]);
        let mut frame = Vec::new();
        frame.extend_from_slice(&[0xFF; 6]);
        frame.extend_from_slice(&DEFAULT_GUEST_MAC);
        frame.extend_from_slice(&0x0806u16.to_be_bytes());
        frame.extend_from_slice(&arp);
        handle.guest_transmit(frame);
        poll_n(&mut slirp, 30);
        let reply = handle.guest_receive().expect("ARP reply queued");
        assert_eq!(&reply[0..6], &DEFAULT_GUEST_MAC[..]);
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), 0x0806);
        let a = &reply[14..];
        assert_eq!(u16::from_be_bytes([a[6], a[7]]), 2, "ARP reply opcode");
        assert_eq!(&a[8..14], &GATEWAY_MAC[..], "sender = gateway MAC");
        assert_eq!(&a[14..18], &[10, 0, 2, 2], "sender IP gateway");
        assert_eq!(&a[24..28], &[10, 0, 2, 15], "target IP guest");
    }

    #[test]
    fn icmpv6_router_solicitation_gets_ra_reply() {
        let handle = SlirpHandle {
            to_stack: Default::default(),
            from_stack: Default::default(),
            tx_bytes: Default::default(),
            rx_bytes: Default::default(),
        };
        let guest_mac = [0x52, 0x54, 0x00, 0xAA, 0xBB, 0xCC];
        let mut frame = vec![0u8; 14 + 40 + 8];
        frame[0..6].copy_from_slice(&[0x33, 0x33, 0x00, 0x00, 0x00, 0x02]);
        frame[6..12].copy_from_slice(&guest_mac);
        frame[12..14].copy_from_slice(&0x86DDu16.to_be_bytes());
        frame[14] = 0x60; // IPv6
        frame[18..20].copy_from_slice(&8u16.to_be_bytes());
        frame[20] = 58; // ICMPv6
        frame[21] = 255;
        frame[22..24].copy_from_slice(&[0xFE, 0x80]);
        frame[37] = 1;
        frame[38..40].copy_from_slice(&[0xFF, 0x02]);
        frame[53] = 2;
        frame[54] = 133; // Router Solicitation

        handle.guest_transmit(frame);
        let reply = handle.guest_receive().expect("expected ICMPv6 RA reply");
        assert_eq!(u16::from_be_bytes([reply[12], reply[13]]), 0x86DD);
        assert_eq!(reply[20], 58);
        assert_eq!(reply[54], 134); // Router Advertisement
    }
}
