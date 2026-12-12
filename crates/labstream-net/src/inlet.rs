//! The inlet: a resolver and a TCP feed client.

use crate::clock::{ClockState, LiveSource};
use crate::config;
use crate::health::{Gap, GapKind, GapTracker, InletHealth, LatencyProbe, MAX_GAPS};
use crate::info::StreamInfo;
use crate::queue::SampleQueue;
use labstream_proto::discovery;
use labstream_proto::features;
use labstream_proto::feed::{FeedClient, FeedParams, State, TestPatternError};
use labstream_time::{flags, PostProcessor};
use labstream_wire::{PackedSample, Sample};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Send a discovery query and collect the answers. SPEC.md 2.
///
/// The query identifier is an opaque token. This function builds one, sends
/// it, and drops any answer that carries a different value. It never derives
/// the value of another implementation. SPEC.md 2.3.
pub fn resolve(query: &str, minimum: usize, timeout: Duration) -> std::io::Result<Vec<StreamInfo>> {
    let cfg = config::get();
    let mut wave = QueryWave::open()?;
    let end = Instant::now() + timeout;
    let mut found: Vec<StreamInfo> = Vec::new();
    let mut round: u32 = 0;

    while Instant::now() < end {
        wave.send(query);
        let run_fallback = match cfg.fallback_discovery {
            config::FallbackDiscovery::Off => false,
            config::FallbackDiscovery::Subnet => true,
            config::FallbackDiscovery::Auto => round > 0 && (minimum == 0 || found.len() < minimum),
        };
        if !run_fallback {
            let left = end.saturating_duration_since(Instant::now());
            let window = left.min(Duration::from_millis(300));
            collect_into(&mut wave, window, &mut found);
            if minimum > 0 && found.len() >= minimum {
                return Ok(found);
            }
        } else {
            // Phase A: directed subnet broadcast and ARP neighbors (zero cold ARP misses).
            wave.send_fallback_fast(query);
            let left = end.saturating_duration_since(Instant::now());
            let fast_window = left.min(Duration::from_millis(150));
            collect_into(&mut wave, fast_window, &mut found);
            if minimum > 0 && found.len() >= minimum {
                return Ok(found);
            }

            // Phase B: local /24 (or smaller) unicast probe on port 16571 first,
            // then base_port range if still unanswered.
            if Instant::now() < end {
                wave.send_fallback_subnet_mcast_port(query);
                let left = end.saturating_duration_since(Instant::now());
                let sub_window = left.min(Duration::from_millis(150));
                collect_into(&mut wave, sub_window, &mut found);
                if minimum > 0 && found.len() >= minimum {
                    return Ok(found);
                }
            }
            if Instant::now() < end {
                wave.send_fallback_subnet_data_ports(query, round.saturating_sub(1));
                let left = end.saturating_duration_since(Instant::now());
                let sub_window = left.min(Duration::from_millis(150));
                collect_into(&mut wave, sub_window, &mut found);
                if minimum > 0 && found.len() >= minimum {
                    return Ok(found);
                }
            }

            // Phase C: when UDP to KnownPeers finds nothing, try TCP LSL:shortinfo
            // so a network that drops all UDP still discovers known peers.
            if !cfg.known_peers.is_empty() && Instant::now() < end {
                let tcp_budget = end
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(400));
                for info in probe_peers_tcp(&cfg.known_peers, query, tcp_budget) {
                    if !found.iter().any(|f| f.uid == info.uid) {
                        found.push(info);
                    }
                }
                if minimum > 0 && found.len() >= minimum {
                    return Ok(found);
                }
            }
        }
        round = round.saturating_add(1);
    }
    Ok(found)
}

fn collect_into(wave: &mut QueryWave, window: Duration, found: &mut Vec<StreamInfo>) {
    if window.is_zero() {
        return;
    }
    let seen: Vec<String> = found.iter().map(|f| f.uid.clone()).collect();
    for info in wave.collect(window, |uid| seen.iter().any(|u| u == uid)) {
        if !found.iter().any(|f| f.uid == info.uid) {
            found.push(info);
        }
    }
}

/// One set of sockets that sends a query and reads the answers.
///
/// A one-shot resolve and a background resolver send the same wave, so the
/// sockets live here and both callers borrow them.
///
/// # One leg for each protocol
///
/// liblsl runs a separate attempt per protocol. Its receiving socket has one
/// protocol, and it sends only to the groups of that protocol
/// (`src/resolve_attempt_udp.cpp:174`). The same shape is used here, because
/// the query carries the port that the answer must return to, and that port
/// belongs to one socket.
pub(crate) struct QueryWave {
    legs: Vec<Leg>,
    /// The token that this wave carries. An answer with a different token
    /// belongs to another resolver. SPEC.md 2.3.
    query_id: String,
    buf: Vec<u8>,
}

struct Leg {
    /// True when this leg speaks IPv6.
    v6: bool,
    /// The socket that answers arrive on. Unicast queries leave from this
    /// socket too, so the reply returns on the same 5-tuple and passes
    /// stateful firewalls such as Windows Defender Firewall.
    rx: UdpSocket,
    /// One socket for each local address, plus one bound to any address.
    senders: Vec<UdpSocket>,
    return_port: u16,
    targets: Vec<String>,
}

impl QueryWave {
    pub(crate) fn open() -> std::io::Result<QueryWave> {
        let cfg = config::get();
        let mut legs = Vec::new();
        if cfg.allow_ipv4 {
            if let Ok(leg) = Leg::open(false) {
                legs.push(leg);
            }
        }
        if cfg.allow_ipv6 {
            if let Ok(leg) = Leg::open(true) {
                legs.push(leg);
            }
        }
        if legs.is_empty() {
            return Err(std::io::Error::other(
                "no socket could be opened for a query",
            ));
        }
        Ok(QueryWave {
            legs,
            query_id: crate::make_query_id(),
            buf: vec![0u8; 65536],
        })
    }

    /// Send one wave of queries, on every protocol.
    pub(crate) fn send(&self, query: &str) {
        let cfg = config::get();
        self.send_multicast_only(query);
        if !cfg.known_peers.is_empty() {
            self.send_peers_only(query, &cfg.known_peers);
        }
    }

    /// Send only to configured multicast and broadcast targets, with no
    /// `KnownPeers` and no fallback paths.
    pub(crate) fn send_multicast_only(&self, query: &str) {
        let cfg = config::get();
        for leg in &self.legs {
            let msg = discovery::build_query(query, leg.return_port, &self.query_id);
            for s in std::iter::once(&leg.rx).chain(leg.senders.iter()) {
                // A multicast or broadcast query goes to the multicast port.
                // SPEC.md 1.1.
                for addr in &leg.targets {
                    let _ = s.send_to(&msg, (addr.as_str(), cfg.multicast_port));
                }
                for p in config::port_range_iter(cfg.base_port, cfg.port_range) {
                    for addr in &leg.targets {
                        let _ = s.send_to(&msg, (addr.as_str(), p));
                    }
                }
            }
        }
    }

    /// Send unicast queries to `peers` directly from `leg.rx` so the reply
    /// returns on the same port and passes stateful firewalls.
    pub(crate) fn send_peers_only(&self, query: &str, peers: &[String]) {
        let cfg = config::get();
        for leg in &self.legs {
            let msg = discovery::build_query(query, leg.return_port, &self.query_id);
            for addr in peers {
                let _ = leg.rx.send_to(&msg, (addr.as_str(), cfg.multicast_port));
                for p in config::port_range_iter(cfg.base_port, cfg.port_range) {
                    let _ = leg.rx.send_to(&msg, (addr.as_str(), p));
                }
            }
        }
    }

    /// Send all UDP fallback discovery paths (directed broadcast, ARP
    /// neighbors, and local `/24` unicast probes). `docs/discovery.md`.
    pub(crate) fn send_fallback(&self, query: &str, round: u32) {
        self.send_fallback_fast(query);
        self.send_fallback_subnet_mcast_port(query);
        self.send_fallback_subnet_data_ports(query, round);
    }

    /// Send directed subnet broadcasts and ARP neighbor unicast queries.
    pub(crate) fn send_fallback_fast(&self, query: &str) {
        let cfg = config::get();
        let ifaces = crate::netif::local_ipv4_interfaces();
        let neighbors = crate::netif::local_ipv4_neighbors();
        for leg in &self.legs {
            if leg.v6 {
                continue;
            }
            let msg = discovery::build_query(query, leg.return_port, &self.query_id);
            // 1. Directed subnet broadcast on each active non-loopback IPv4 interface.
            for iface in &ifaces {
                if let Some(bcast) = iface.broadcast {
                    let _ = leg.rx.send_to(&msg, (bcast, cfg.multicast_port));
                    for s in &leg.senders {
                        let _ = s.send_to(&msg, (bcast, cfg.multicast_port));
                    }
                    for p in config::port_range_iter(cfg.base_port, cfg.port_range) {
                        let _ = leg.rx.send_to(&msg, (bcast, p));
                    }
                }
            }
            // 2. Unicast to known ARP/neighbor cache peers across the full port range.
            for ip in &neighbors {
                let _ = leg.rx.send_to(&msg, (*ip, cfg.multicast_port));
                for p in config::port_range_iter(cfg.base_port, cfg.port_range) {
                    let _ = leg.rx.send_to(&msg, (*ip, p));
                }
            }
        }
    }

    /// Probe local `/24` (or smaller) hosts on `multicast_port` (`16571`).
    ///
    /// Both liblsl and labstream outlets answer unicast on port 16571, so one
    /// packet per host stays well inside the kernel send buffer even on a cold
    /// ARP table.
    pub(crate) fn send_fallback_subnet_mcast_port(&self, query: &str) {
        let cfg = config::get();
        let ifaces = crate::netif::local_ipv4_interfaces();
        let neighbors = crate::netif::local_ipv4_neighbors();
        for leg in &self.legs {
            if leg.v6 {
                continue;
            }
            let msg = discovery::build_query(query, leg.return_port, &self.query_id);
            for iface in &ifaces {
                for peer in iface.subnet_peers() {
                    if neighbors.contains(&peer) {
                        continue;
                    }
                    let _ = leg.rx.send_to(&msg, (peer, cfg.multicast_port));
                }
            }
        }
    }

    /// Probe local `/24` (or smaller) hosts on `base_port` and subsequent ports.
    pub(crate) fn send_fallback_subnet_data_ports(&self, query: &str, round: u32) {
        let cfg = config::get();
        let ifaces = crate::netif::local_ipv4_interfaces();
        let neighbors = crate::netif::local_ipv4_neighbors();
        let extra_ports = if round == 0 {
            1u16
        } else {
            8u16.min(cfg.port_range)
        };
        for leg in &self.legs {
            if leg.v6 {
                continue;
            }
            let msg = discovery::build_query(query, leg.return_port, &self.query_id);
            for iface in &ifaces {
                for peer in iface.subnet_peers() {
                    if neighbors.contains(&peer) {
                        continue;
                    }
                    for p in config::port_range_iter(cfg.base_port, extra_ports) {
                        let _ = leg.rx.send_to(&msg, (peer, p));
                    }
                }
            }
        }
    }

    /// Read answers until the time runs out.
    ///
    /// `skip` drops an answer whose identifier the caller already holds.
    pub(crate) fn collect(
        &mut self,
        window: Duration,
        skip: impl Fn(&str) -> bool,
    ) -> Vec<StreamInfo> {
        let never = AtomicBool::new(false);
        self.collect_until(window, skip, &never)
    }

    /// Collect answers for up to `window`, stopping early when `stop` is set.
    pub(crate) fn collect_until(
        &mut self,
        window: Duration,
        skip: impl Fn(&str) -> bool,
        stop: &AtomicBool,
    ) -> Vec<StreamInfo> {
        let mut out: Vec<StreamInfo> = Vec::new();
        let end = Instant::now() + window;
        // Each socket is read in turn, with a short wait, so one quiet
        // protocol does not hold up the other.
        while Instant::now() < end && !stop.load(Ordering::Relaxed) {
            let mut got_any = false;
            for leg in &self.legs {
                loop {
                    match leg.rx.recv_from(&mut self.buf) {
                        Ok((n, from)) => {
                            got_any = true;
                            let answer = match discovery::parse_answer(&self.buf[..n]) {
                                Some(a) => a,
                                None => continue,
                            };
                            // An answer to another query is dropped.
                            if answer.query_id != self.query_id {
                                continue;
                            }
                            if let Some(mut info) = StreamInfo::from_shortinfo_xml(&answer.xml) {
                                stamp_address(&mut info, from);
                                if !skip(&info.uid) && !out.iter().any(|f| f.uid == info.uid) {
                                    out.push(info);
                                }
                            }
                        }
                        // Windows Winsock queues WSAECONNRESET (10054) on a UDP
                        // socket when a prior send hits a closed port. Drain it
                        // immediately so replies behind it are read without delay.
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                        Err(_) => break,
                    }
                }
            }
            if !got_any {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        out
    }
}

/// Write the address that an answer came from into the description.
///
/// An outlet leaves the field empty, and the resolver of the peer fills it in
/// (`src/resolve_attempt_udp.cpp:135-140`). Without this an inlet has no
/// address to connect to.
fn stamp_address(info: &mut StreamInfo, from: SocketAddr) {
    match from {
        SocketAddr::V4(a) => {
            if info.v4address.is_empty() {
                info.v4address = a.ip().to_string();
            }
        }
        SocketAddr::V6(a) => {
            if info.v6address.is_empty() {
                // A link-local address only names a machine together with the
                // interface it arrived on. Without that number a connection
                // fails with an invalid argument. asio writes the same form,
                // and liblsl stores it as it stands
                // (`src/resolve_attempt_udp.cpp:140`).
                info.v6address = if a.scope_id() != 0 {
                    format!("{}%{}", a.ip(), a.scope_id())
                } else {
                    a.ip().to_string()
                };
            }
        }
    }
}

impl Leg {
    fn open(v6: bool) -> std::io::Result<Leg> {
        let cfg = config::get();
        let any: std::net::IpAddr = if v6 {
            std::net::Ipv6Addr::UNSPECIFIED.into()
        } else {
            std::net::Ipv4Addr::UNSPECIFIED.into()
        };
        let rx = UdpSocket::bind((any, 0))?;
        if v6 {
            let _ = rx.set_multicast_loop_v6(true);
            let _ = socket2::SockRef::from(&rx).set_multicast_hops_v6(cfg.multicast_ttl);
        } else {
            rx.set_broadcast(true)?;
            let _ = rx.set_multicast_ttl_v4(cfg.multicast_ttl);
            let _ = rx.set_multicast_loop_v4(true);
        }
        // Keep `rx` non-blocking so neither `collect` nor a cold-ARP `/24`
        // fallback sweep ever stalls on a blocking send or receive timeout.
        rx.set_nonblocking(true)?;
        let _ = socket2::SockRef::from(&rx).set_send_buffer_size(1024 * 1024);
        let return_port = rx.local_addr()?.port();

        // A query must leave by every interface that carries multicast,
        // because a peer joins the group on one of them. liblsl walks the same
        // list (`src/resolve_attempt_udp.cpp`, send_next_query).
        //
        // The standard library has no call that selects the outgoing interface
        // for a multicast send. Binding a socket to a local address does the
        // same thing, so this opens one socket for each address.
        let mut senders: Vec<UdpSocket> = Vec::new();
        if !v6 {
            for a in crate::local_ipv4_addresses() {
                if let Ok(s) = UdpSocket::bind((a, 0)) {
                    let _ = s.set_broadcast(true);
                    let _ = s.set_multicast_ttl_v4(cfg.multicast_ttl);
                    let _ = s.set_multicast_loop_v4(true);
                    senders.push(s);
                }
            }
        }
        // The query reaches as far as the scope of the configuration. liblsl
        // sets the same value (`src/resolve_attempt_udp.cpp:45`).
        let one = UdpSocket::bind((any, 0))?;
        if v6 {
            let _ = one.set_multicast_loop_v6(true);
            let _ = socket2::SockRef::from(&one).set_multicast_hops_v6(cfg.multicast_ttl);
        } else {
            one.set_broadcast(true)?;
            let _ = one.set_multicast_ttl_v4(cfg.multicast_ttl);
            let _ = one.set_multicast_loop_v4(true);
        }
        senders.push(one);

        // Only the groups of this protocol.
        let mut targets: Vec<String> = cfg
            .multicast_addresses
            .iter()
            .filter(|a| match a.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V6(_)) => v6,
                Ok(std::net::IpAddr::V4(_)) => !v6,
                Err(_) => false,
            })
            .cloned()
            .collect();
        if v6 && !targets.iter().any(|t| t == "::1") {
            // The loopback carries no group, so a stream on this machine needs
            // its address named directly.
            targets.push("::1".to_string());
        }

        Ok(Leg {
            v6,
            rx,
            senders,
            return_port,
            targets,
        })
    }
}

/// Probe `peers` over TCP using `LSL:shortinfo` on `base_port..base_port + port_range`.
///
/// Both liblsl (`src/tcp_server.cpp:502-555`) and labstream answer
/// `LSL:shortinfo` on TCP, so this finds streams on `KnownPeers` even when a
/// firewall drops all UDP packets.
pub(crate) fn probe_peers_tcp(peers: &[String], query: &str, budget: Duration) -> Vec<StreamInfo> {
    use std::net::ToSocketAddrs;
    let cfg = config::get();
    let mut targets: Vec<SocketAddr> = Vec::new();
    for peer in peers {
        let mut addrs: Vec<std::net::IpAddr> = Vec::new();
        if let Ok(ip) = peer.parse::<std::net::IpAddr>() {
            addrs.push(ip);
        } else if let Ok(iter) = (peer.as_str(), cfg.base_port).to_socket_addrs() {
            for sa in iter {
                if !addrs.contains(&sa.ip()) {
                    addrs.push(sa.ip());
                }
            }
        }
        for ip in addrs {
            for p in config::port_range_iter(cfg.base_port, cfg.port_range) {
                targets.push(SocketAddr::new(ip, p));
            }
        }
    }
    if targets.is_empty() {
        return Vec::new();
    }
    let connect_timeout = budget.min(Duration::from_millis(200));
    let req = format!("LSL:shortinfo\r\n{query}\r\n");
    let found: Arc<Mutex<Vec<StreamInfo>>> = Arc::new(Mutex::new(Vec::new()));
    // Probe in small concurrent batches so closed/filtered ports do not serialize.
    let mut handles = Vec::new();
    let chunk_size = (targets.len() / 8).max(1);
    for chunk in targets.chunks(chunk_size) {
        let chunk = chunk.to_vec();
        let req = req.clone();
        let found = Arc::clone(&found);
        let deadline = Instant::now() + budget;
        handles.push(std::thread::spawn(move || {
            for addr in chunk {
                if Instant::now() >= deadline {
                    break;
                }
                let left = deadline.saturating_duration_since(Instant::now());
                let Ok(mut stream) = TcpStream::connect_timeout(&addr, connect_timeout.min(left))
                else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
                    continue;
                }
                let mut xml = String::new();
                let _ = stream.read_to_string(&mut xml);
                if let Some(mut info) = StreamInfo::from_shortinfo_xml(&xml) {
                    stamp_address(&mut info, addr);
                    let mut list = found.lock().unwrap();
                    if !list.iter().any(|s| s.uid == info.uid) {
                        list.push(info);
                    }
                }
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
    match Arc::try_unwrap(found) {
        Ok(m) => m.into_inner().unwrap(),
        Err(a) => a.lock().unwrap().clone(),
    }
}

/// Where the data of a stream lives.
///
/// A description that discovery returned carries the address that the answer
/// came from. A description that a program built by hand carries none, and the
/// stream can then only be on this machine.
///
/// liblsl takes the IPv4 endpoint when the description holds one, and the IPv6
/// endpoint otherwise (`src/inlet_connection.cpp:115-125`).
pub(crate) fn data_endpoint(info: &StreamInfo) -> std::io::Result<SocketAddr> {
    endpoint(
        &info.v4address,
        info.v4data_port,
        &info.v6address,
        info.v6data_port,
    )
}

/// The host and port that answer a time probe.
pub(crate) fn service_endpoint(info: &StreamInfo) -> Option<SocketAddr> {
    if !info.v4address.is_empty() && info.v4service_port != 0 {
        return format!("{}:{}", info.v4address, info.v4service_port)
            .parse()
            .ok();
    }
    if !info.v6address.is_empty() && info.v6service_port != 0 {
        return v6_endpoint(&info.v6address, info.v6service_port).ok();
    }
    format!("127.0.0.1:{}", info.v4service_port).parse().ok()
}

fn endpoint(v4: &str, v4port: u16, v6: &str, v6port: u16) -> std::io::Result<SocketAddr> {
    if !v4.is_empty() && v4port != 0 {
        return format!("{v4}:{v4port}")
            .parse()
            .map_err(|_| std::io::Error::other(format!("cannot read the address {v4}")));
    }
    if !v6.is_empty() && v6port != 0 {
        return v6_endpoint(v6, v6port);
    }
    // No address arrived, so the stream can only be on this machine.
    format!("127.0.0.1:{v4port}")
        .parse()
        .map_err(|_| std::io::Error::other("cannot read the loopback address"))
}

/// Build an IPv6 endpoint, with the interface number when the text carries one.
///
/// A link-local address names a machine only together with the interface that
/// reaches it. The text holds that number after a `%`, and the standard
/// library reads neither the `%` nor the number, so both parts are taken
/// apart here.
pub(crate) fn v6_endpoint(text: &str, port: u16) -> std::io::Result<SocketAddr> {
    let (host, scope) = match text.split_once('%') {
        Some((h, s)) => (h, s.parse::<u32>().unwrap_or(0)),
        None => (text, 0),
    };
    let addr: std::net::Ipv6Addr = host
        .parse()
        .map_err(|_| std::io::Error::other(format!("cannot read the address {text}")))?;
    Ok(SocketAddr::V6(std::net::SocketAddrV6::new(
        addr, port, 0, scope,
    )))
}

/// Build the query that liblsl builds for a property.
///
/// `src/resolver_impl.cpp:66-73`.
pub fn build_property_query(session_id: &str, prop: &str, value: &str) -> String {
    format!("session_id='{session_id}' and {prop}='{value}'")
}

/// A connected inlet.
///
/// A background thread reads the socket and decodes samples into a bounded
/// queue. The application pulls from that queue.
///
/// The split matters. A reader that decoded inside `pull` would leave the
/// socket unread while the application worked, so a loss would land in the
/// outlet's queue instead of this one. liblsl runs the same background thread
/// (`src/data_receiver.h`).
pub struct Inlet {
    queue: Arc<SampleQueue>,
    info: StreamInfo,
    clock: Arc<ClockState>,
    source: LiveSource,
    post: PostProcessor,
    /// Active post-processing flags so gap timestamps match `CLOCKSYNC`.
    post_options: u32,
    /// True once the caller explicitly set a device delay override.
    device_delay_explicit: bool,
    /// Reusable scratch buffer for sparse skip offsets during `pull_chunk`.
    skip_scratch: Vec<(usize, u64)>,
    /// Reusable scratch buffer for packed samples during typed chunk pulls.
    packed_scratch: Vec<PackedSample>,
    /// Reusable scratch buffer for SHM metadata during chunk pulls.
    shm_meta_scratch: Vec<crate::shm::ShmSampleMeta>,
    /// Fast-path handle to the active `shm/1` ring (no mutex on `pull`).
    shm: Option<Arc<crate::shm::ShmReader>>,
    /// Matches `conn.shm_gen`; refreshed only across a recovery transition.
    shm_gen: u64,
    /// Next expected `seq/1` sample number on the current SHM segment.
    shm_expected_seq: Option<u64>,
    /// Timestamp of the last sample pulled from the current SHM segment.
    shm_last_ts: Option<f64>,
    /// Counter used to sample latency probe once per 32 SHM samples.
    shm_latency_ticks: u64,
    /// Set once the reader thread stops.
    reader_done: Arc<AtomicBool>,
    conn: Arc<ConnState>,
}

/// What the reader thread and the application share about the connection.
/// Maximum number of unread live metadata updates kept in the inlet inbox.
const MAX_META_INBOX: usize = 4096;

#[derive(Debug, Default)]
struct MetadataInbox {
    pending: VecDeque<labstream_proto::meta::MetadataUpdate>,
    latest: std::collections::BTreeMap<String, labstream_proto::meta::MetadataUpdate>,
}

impl MetadataInbox {
    fn push(&mut self, upd: labstream_proto::meta::MetadataUpdate) {
        if self.pending.len() >= MAX_META_INBOX {
            self.pending.pop_front();
        }
        self.latest.insert(upd.key.clone(), upd.clone());
        self.pending.push_back(upd);
    }
}

struct ConnState {
    /// True when the inlet finds the stream again after its source restarts.
    recover: bool,
    /// How many times the connection has been rebuilt.
    recoveries: AtomicU64,
    /// False while the reader is between connections.
    connected: AtomicBool,
    /// The description of the stream that the reader is attached to. A
    /// recovery replaces it, and the instance identifier changes.
    info: Mutex<StreamInfo>,
    /// Active `select/1` parameters agreed with the outlet, if any.
    selection: Mutex<Option<features::SelectParam>>,
    /// Active `shm/1` shared-memory ring, if negotiated.
    shm: Mutex<Option<Arc<crate::shm::ShmReader>>>,
    /// Bumped whenever `shm` is replaced or cleared on recovery.
    shm_gen: AtomicU64,
    /// True while samples arrive through shared memory (`shm/1`).
    on_shm: AtomicBool,
    /// True while wire compression (`comp/1`) is active on this connection.
    compressed: AtomicBool,
    /// True while negotiated transport encryption (`enc/1`) is active.
    encrypted: AtomicBool,
    /// True when the current connection negotiated `meta/1` live metadata.
    meta_enabled: AtomicBool,
    /// Live metadata updates received over `meta/1`.
    metadata: Mutex<MetadataInbox>,
    /// Compressed (or fallback) wire payload bytes received on this connection.
    wire_bytes: Arc<AtomicU64>,
    /// Equivalent uncompressed wire payload bytes received on this connection.
    raw_bytes: Arc<AtomicU64>,
    /// Next expected `seq/1` number observed on SHM (`u64::MAX` = none yet).
    shm_next_expected: AtomicU64,
    /// Cumulative SHM drops from earlier recovered SHM segments.
    shm_dropped_prev: AtomicU64,
    /// Finalized `GapKind::Dropped` intervals observed on SHM.
    shm_drop_gaps: Mutex<VecDeque<Gap>>,
    /// Timestamp bits of the last pulled SHM sample (for pending drop gaps).
    shm_last_ts_bits: AtomicU64,
    /// Cloned TCP handle so `Inlet::drop` wakes the SHM watcher immediately.
    tcp_shutdown: Mutex<Option<TcpStream>>,
    /// True when the current connection uses `seq/1`. `docs/extensions.md`.
    numbered: AtomicBool,
    /// The samples that never arrived, from the `seq/1` numbers. The thread
    /// of `dgram/1` also writes it.
    lost: Arc<AtomicU64>,
    /// True while the samples of the connection arrive on UDP.
    on_udp: AtomicBool,
    /// True when the current connection uses `resume/1`. `docs/extensions.md`,
    /// section `resume`.
    resumed: AtomicBool,
    /// The samples that came from the history of an outlet.
    resent: AtomicU64,
    /// Recorded `GapKind::Lost` intervals from `seq/1`, `dgram/1`, and `shm/1`.
    gaps: Arc<Mutex<GapTracker>>,
    /// Unshifted finalized gaps stashed when `take_gaps_up_to` returns a subset.
    pending_gaps: Mutex<VecDeque<Gap>>,
    /// Lock-free latency probe updated once per delivered batch.
    latency: Arc<LatencyProbe>,
}

/// How long without data before the reader treats the source as gone.
///
/// liblsl checks on the same period and uses the same threshold
/// (`src/api_config.cpp:302-303`).
fn watchdog_threshold() -> Duration {
    Duration::from_secs_f64(config::get().watchdog_time_threshold)
}

fn lost_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::ConnectionReset, "stream lost")
}

impl Inlet {
    /// Open a feed to a resolved stream. SPEC.md 4 and 6.
    ///
    /// The call runs the whole handshake, including the two test pattern
    /// samples that open every feed.
    pub fn open(info: &StreamInfo, timeout: Duration) -> std::io::Result<Self> {
        Inlet::open_with_buffer(info, timeout, 3600)
    }

    /// Open a feed and choose the size of the queue, in samples.
    ///
    /// The value also goes out in `Max-Buffer-Length`, which carries a count of
    /// samples. A caller that thinks in seconds converts first. SPEC.md 8.6.
    pub fn open_with_buffer(
        info: &StreamInfo,
        timeout: Duration,
        buffer_samples: i32,
    ) -> std::io::Result<Self> {
        Inlet::open_full(info, timeout, buffer_samples, false, None)
    }

    /// Open a feed and choose whether the inlet finds the stream again after a
    /// restart of its source. SPEC.md 10.1.
    ///
    /// liblsl enables recovery by default (`include/lsl_cpp.h:915`).
    pub fn open_recovering(
        info: &StreamInfo,
        timeout: Duration,
        buffer_samples: i32,
    ) -> std::io::Result<Self> {
        Inlet::open_full(info, timeout, buffer_samples, true, None)
    }

    /// Open a feed requesting channel and/or rate selection (`select/1`,
    /// `docs/roadmap.md`, step 6).
    ///
    /// If the outlet supports `select/1`, the returned inlet delivers only the
    /// selected channels at the selected rate, and [`Inlet::info`] and
    /// [`Inlet::fullinfo`] reflect the narrowed stream. If the outlet does not
    /// support `select/1` (for example a `liblsl` outlet), the inlet falls back
    /// cleanly to the full stream and [`Inlet::selection`] returns `None`.
    pub fn open_selected(
        info: &StreamInfo,
        timeout: Duration,
        buffer_samples: i32,
        recover: bool,
        selection: features::SelectParam,
    ) -> std::io::Result<Self> {
        let sel = selection.is_active().then_some(selection);
        Inlet::open_full(info, timeout, buffer_samples, recover, sel)
    }

    fn open_full(
        info: &StreamInfo,
        timeout: Duration,
        buffer_samples: i32,
        recover: bool,
        requested_selection: Option<features::SelectParam>,
    ) -> std::io::Result<Self> {
        let hs = handshake(
            info,
            timeout,
            buffer_samples,
            None,
            requested_selection.as_ref(),
        )?;
        let (stream, client, data_codec, active_selection, shm, enc_reader, buf) = (
            hs.stream,
            hs.client,
            hs.codec,
            hs.selection,
            hs.shm,
            hs.enc_reader,
            hs.carry,
        );
        debug_assert_eq!(client.state(), State::Streaming);
        let numbered = uses_seq(&client);
        let meta_enabled = features::has(client.features(), features::META, 1);
        let resume = features::resume_answer(client.features());
        let encrypted_init = enc_reader.is_some();
        let compressed = shm.is_none() && features::comp_answer(client.features());
        let dgram = if shm.is_some() {
            None
        } else {
            features::dgram_answer(client.features())
        };

        let effective_info = match &active_selection {
            Some(sel) => info.apply_selection(sel),
            None => info.clone(),
        };

        // The queue holds what the application has not pulled yet. Its size is
        // the value that went out in `Max-Buffer-Length`, which is a count of
        // samples. SPEC.md 8.6.
        let queue = Arc::new(SampleQueue::new(buffer_samples.max(1) as usize));
        let reader_done = Arc::new(AtomicBool::new(false));

        // The offset thread runs for the life of the inlet. It answers on the
        // service port, which is separate from the data port. SPEC.md 3.
        let clock = Arc::new(ClockState::default());
        let seed = Arc::new(Mutex::new(
            std::process::id() as u64 ^ 0x9E37_79B9_7F4A_7C15,
        ));
        if let Some(target) = service_endpoint(info) {
            crate::clock::start(target, Arc::clone(&clock), seed);
        }

        let tcp_shutdown = stream.try_clone().ok();
        let on_shm_init = shm.is_some();
        // In liblsl, `src/inlet_connection.cpp:38-44` disables recovery when
        // the stream has no source identifier.
        let recover = recover && info.is_recoverable();
        let conn = Arc::new(ConnState {
            recover,
            recoveries: AtomicU64::new(0),
            connected: AtomicBool::new(true),
            info: Mutex::new(info.clone()),
            selection: Mutex::new(active_selection),
            shm: Mutex::new(shm.clone()),
            shm_gen: AtomicU64::new(0),
            on_shm: AtomicBool::new(on_shm_init),
            compressed: AtomicBool::new(compressed),
            encrypted: AtomicBool::new(encrypted_init),
            meta_enabled: AtomicBool::new(meta_enabled),
            metadata: Mutex::new(MetadataInbox::default()),
            wire_bytes: Arc::new(AtomicU64::new(0)),
            raw_bytes: Arc::new(AtomicU64::new(0)),
            shm_next_expected: AtomicU64::new(u64::MAX),
            shm_dropped_prev: AtomicU64::new(0),
            shm_drop_gaps: Mutex::new(VecDeque::new()),
            shm_last_ts_bits: AtomicU64::new(f64::NAN.to_bits()),
            tcp_shutdown: Mutex::new(tcp_shutdown),
            numbered: AtomicBool::new(numbered),
            lost: Arc::new(AtomicU64::new(0)),
            on_udp: AtomicBool::new(false),
            resumed: AtomicBool::new(resume.is_some()),
            resent: AtomicU64::new(0),
            gaps: Arc::new(Mutex::new(GapTracker::new())),
            pending_gaps: Mutex::new(VecDeque::new()),
            latency: Arc::new(LatencyProbe::default()),
        });

        // One thread owns the connection for its whole life: it reads, and when
        // the source goes away it finds the stream again and starts over.
        {
            let q = Arc::clone(&queue);
            let done = Arc::clone(&reader_done);
            let clk = Arc::clone(&clock);
            let state = Arc::clone(&conn);
            let shm_bg = shm.clone();
            std::thread::spawn(move || {
                read_and_recover(
                    stream,
                    buf,
                    data_codec,
                    q,
                    done,
                    clk,
                    state,
                    buffer_samples,
                    resume,
                    dgram,
                    shm_bg,
                    enc_reader,
                    compressed,
                    requested_selection,
                );
            });
        }

        let mut post = PostProcessor::new();
        post.set_halftime(config::get().smoothing_halftime as f64);
        clock.set_srate(effective_info.nominal_srate);

        Ok(Inlet {
            queue,
            reader_done,
            conn,
            source: LiveSource::new(Arc::clone(&clock), effective_info.nominal_srate),
            info: effective_info,
            clock,
            // No stage runs until a caller asks for one. liblsl uses the same
            // default (`include/lsl/common.h:103`).
            post,
            post_options: 0,
            device_delay_explicit: false,
            skip_scratch: Vec::new(),
            packed_scratch: Vec::new(),
            shm_meta_scratch: Vec::new(),
            shm,
            shm_gen: 0,
            shm_expected_seq: None,
            shm_last_ts: None,
            shm_latency_ticks: 0,
        })
    }

    /// Choose the post-processing stages. SPEC.md 8.5.
    ///
    /// The default applies none, so a timestamp arrives as the sender wrote it.
    /// When `flags::DEVICE_DELAY` is enabled and no explicit delay was set via
    /// [`Inlet::set_device_delay`], the inlet reads
    /// `<desc><synchronization><offset_mean>` from the stream description.
    pub fn set_postprocessing(&mut self, options: u32) {
        if (options & flags::DEVICE_DELAY) != 0 && !self.device_delay_explicit {
            let delay = self.info.device_delay().or_else(|| {
                self.fullinfo(Duration::from_secs(2))
                    .ok()
                    .and_then(|f| f.device_delay())
            });
            if let Some(d) = delay {
                self.post.set_device_delay(d);
            }
        }
        self.post_options = options;
        self.post.set_options(options);
    }

    /// Set an explicit calibrated device delay (in seconds) subtracted when
    /// `flags::DEVICE_DELAY` is enabled (`docs/roadmap.md`, step 15).
    pub fn set_device_delay(&mut self, delay_s: f64) {
        self.device_delay_explicit = true;
        self.post.set_device_delay(delay_s);
    }

    /// The device delay (in seconds) currently configured on the post-processor.
    pub fn device_delay(&self) -> f64 {
        self.post.device_delay()
    }

    /// Override the half-time (in seconds) of the dejitter smoothing filter
    /// (`src/time_postprocessor.h:63`).
    pub fn set_smoothing_halftime(&mut self, halftime: f32) {
        self.post.set_halftime(halftime as f64);
    }

    /// Return the configured smoothing half-time in seconds.
    pub fn smoothing_halftime(&self) -> f32 {
        self.post.halftime() as f32
    }

    /// True when the clock offset reset since the last call, clearing the flag
    /// (`src/time_receiver.cpp:79-84`).
    pub fn was_clock_reset(&self) -> bool {
        self.clock.take_user_reset()
    }

    /// Apply every stage: clock sync, then jitter removal, then the clamp.
    pub fn set_postprocessing_all(&mut self) {
        let all = flags::CLOCKSYNC | flags::DEJITTER | flags::MONOTONIZE;
        self.post_options = all;
        self.post.set_options(all);
    }

    /// The measured offset between the two clocks, or `None` before the first
    /// burst finishes.
    ///
    /// Add this value to a timestamp to move it onto the local clock. The
    /// `CLOCKSYNC` stage does that on its own.
    pub fn time_correction(&self) -> Option<f64> {
        self.clock.offset()
    }

    /// Wait for a first offset measurement.
    pub fn wait_for_time_correction(&self, timeout: Duration) -> Option<f64> {
        self.clock.wait(timeout)
    }

    /// Wait for a first offset measurement and return `(offset, remote_time, uncertainty)`.
    pub fn wait_for_time_correction_ex(&self, timeout: Duration) -> Option<(f64, f64, f64)> {
        self.clock.wait(timeout)?;
        self.clock.measurement()
    }

    /// The round-trip time of the estimate that the offset came from.
    pub fn time_uncertainty(&self) -> Option<f64> {
        self.clock.uncertainty()
    }

    /// Estimated relative clock drift (`d(offset)/d(t_local)` in s/s) from the
    /// opt-in drift clock (`docs/roadmap.md`, step 17), or `None` before the
    /// first burst completes.
    pub fn clock_drift(&self) -> Option<f64> {
        self.clock.drift()
    }

    /// Smooth offset `local - remote` evaluated for `remote_ts` using the
    /// opt-in drift clock (`docs/roadmap.md`, step 17).
    pub fn smooth_time_correction(&self, remote_ts: f64) -> Option<f64> {
        self.clock.smooth_offset_at(remote_ts)
    }

    /// The description of the connected stream.
    ///
    /// This is the short description that discovery returned. It carries an
    /// empty description tree. Call [`Inlet::fullinfo`] for the tree.
    pub fn info(&self) -> &StreamInfo {
        &self.info
    }

    /// Read the whole description, with the description tree.
    ///
    /// The short description that a discovery answer carries has no tree
    /// (`src/stream_info_impl.cpp:160`). The tree travels on the data port.
    /// This opens its own connection, the way `info_receiver` does
    /// (`src/info_receiver.cpp:60`), and leaves the feed connection alone.
    ///
    /// When `select/1` is active on this connection, the returned description
    /// carries the selected channel count, selected rate, and selected channel
    /// metadata under `<desc><channels>`.
    pub fn fullinfo(&self, timeout: Duration) -> std::io::Result<StreamInfo> {
        let known = self.conn.info.lock().unwrap().clone();
        let full = read_fullinfo(&known, timeout)?;
        Ok(match self.conn.selection.lock().unwrap().as_ref() {
            Some(sel) => full.apply_selection(sel),
            None => full,
        })
    }

    /// The active `select/1` selection negotiated with the outlet, or `None`
    /// when the full stream is delivered.
    pub fn selection(&self) -> Option<features::SelectParam> {
        self.conn.selection.lock().unwrap().clone()
    }

    /// Read one sample.
    ///
    /// Returns `Ok(None)` when the timeout passes with no whole sample.
    ///
    /// The timestamp passes through the post-processing stages that
    /// [`Inlet::set_postprocessing`] selected. With none selected the value is
    /// the one that the sender wrote.
    ///
    /// With `CLOCKSYNC` selected, the first call waits for the first offset
    /// measurement, for up to 5 s. The timeout of the call does not limit that
    /// wait. liblsl waits the same time (`src/stream_inlet_impl.h:44`).
    pub fn pull(&mut self, timeout: Duration) -> std::io::Result<Option<Sample>> {
        Ok(self.pull_packed(timeout)?.map(|s| s.to_sample()))
    }

    /// Refresh the local SHM handle if a recovery replaced or cleared it.
    #[inline]
    fn sync_shm(&mut self) {
        let gen = self.conn.shm_gen.load(Ordering::Acquire);
        if gen == self.shm_gen {
            return;
        }
        if let Some(old) = self.shm.take() {
            self.conn
                .shm_dropped_prev
                .fetch_add(old.total_dropped(), Ordering::Release);
        }
        self.shm = self.conn.shm.lock().unwrap().clone();
        self.shm_gen = gen;
        let next = self.conn.shm_next_expected.load(Ordering::Acquire);
        if next == u64::MAX {
            self.shm_expected_seq = None;
            self.shm_last_ts = None;
        } else {
            self.shm_expected_seq = Some(next);
        }
    }

    /// Update sequence loss, drop gaps, dejitter skips, latency probe, and
    /// post-processing for one sample popped from SHM.
    #[inline]
    fn apply_shm_meta(&mut self, meta: crate::shm::ShmSampleMeta) -> f64 {
        if meta.lapped_drops > 0 {
            let start = self.shm_last_ts.unwrap_or(meta.timestamp);
            if start.is_finite() && meta.timestamp.is_finite() {
                let mut q = self.conn.shm_drop_gaps.lock().unwrap();
                if q.len() >= MAX_GAPS {
                    q.pop_front();
                }
                q.push_back(Gap {
                    start,
                    end: meta.timestamp,
                    count: meta.lapped_drops,
                    kind: GapKind::Dropped,
                });
            }
        }
        let mut lost_delta = 0u64;
        if let Some(exp) = self.shm_expected_seq {
            let total_gap = meta.sample_seq.saturating_sub(exp);
            lost_delta = total_gap.saturating_sub(meta.lapped_drops);
            if lost_delta > 0 {
                self.conn.lost.fetch_add(lost_delta, Ordering::Relaxed);
                let mut g = self.conn.gaps.lock().unwrap();
                if let Some(prev) = self.shm_last_ts {
                    g.on_sample(prev);
                }
                g.record_lost(lost_delta);
                g.on_sample(meta.timestamp);
            }
        }
        let total_skip = lost_delta.saturating_add(meta.lapped_drops);
        if total_skip > 0 && self.conn.numbered.load(Ordering::Relaxed) {
            self.post
                .skip_samples(u32::try_from(total_skip).unwrap_or(u32::MAX));
        }
        let next_exp = meta.sample_seq.wrapping_add(1);
        self.shm_expected_seq = Some(next_exp);
        self.conn
            .shm_next_expected
            .store(next_exp, Ordering::Relaxed);
        self.shm_last_ts = Some(meta.timestamp);
        self.conn
            .shm_last_ts_bits
            .store(meta.timestamp.to_bits(), Ordering::Relaxed);
        if self.shm_latency_ticks & 31 == 0 {
            self.conn.latency.record(meta.timestamp);
        }
        self.shm_latency_ticks = self.shm_latency_ticks.wrapping_add(1);
        self.post.process(meta.timestamp, &mut self.source)
    }

    /// Read one numeric sample directly into `dst` (native-endian bytes),
    /// returning its timestamp.
    ///
    /// On a `shm/1` connection, copies directly from shared memory into `dst`
    /// with zero heap allocation and zero mutex locks.
    pub fn pull_numeric_into(
        &mut self,
        format: labstream_wire::Format,
        dst: &mut [u8],
        timeout: Duration,
    ) -> std::io::Result<Option<f64>> {
        if self.info.format != format {
            return match self.pull_packed(timeout)? {
                Some(s) => {
                    s.write_numeric_bytes(format, dst);
                    Ok(Some(s.timestamp))
                }
                None => Ok(None),
            };
        }
        // Ultra-fast path: already-ready sample in SHM avoids `Instant::now()`
        // and `Arc::clone()` completely.
        self.sync_shm();
        if let Some(ref reader) = self.shm {
            if reader.format() == format {
                if let Some(meta) = reader.try_pop_into(dst) {
                    let ts = self.apply_shm_meta(meta);
                    return Ok(Some(ts));
                }
            }
        }
        let deadline = if timeout.is_zero() {
            None
        } else {
            Some(Instant::now() + timeout)
        };
        loop {
            self.sync_shm();
            if let Some(reader) = self.shm.as_ref().cloned() {
                if reader.format() == format {
                    let wait = match deadline {
                        Some(d) => d.saturating_duration_since(Instant::now()),
                        None => Duration::ZERO,
                    };
                    if let Some(meta) = reader.pop_into(dst, wait) {
                        let ts = self.apply_shm_meta(meta);
                        return Ok(Some(ts));
                    }
                    if reader.is_closed() {
                        if self.conn.recover
                            && !self.reader_done.load(Ordering::Acquire)
                            && deadline.is_some_and(|d| Instant::now() < d)
                        {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        if !self.conn.recover || self.reader_done.load(Ordering::Acquire) {
                            return Err(lost_error());
                        }
                    }
                    if self.reader_done.load(Ordering::Acquire) {
                        return Err(lost_error());
                    }
                    return Ok(None);
                }
            }
            let wait = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => Duration::ZERO,
            };
            return match self.pull_packed_queue(wait)? {
                Some(s) => {
                    s.write_numeric_bytes(format, dst);
                    Ok(Some(s.timestamp))
                }
                None => Ok(None),
            };
        }
    }

    /// Read one [`PackedSample`] without allocating a `Vec<Value>`.
    pub fn pull_packed(&mut self, timeout: Duration) -> std::io::Result<Option<PackedSample>> {
        let deadline = if timeout.is_zero() {
            None
        } else {
            Some(Instant::now() + timeout)
        };
        loop {
            self.sync_shm();
            if let Some(reader) = self.shm.as_ref().cloned() {
                let wait = match deadline {
                    Some(d) => d.saturating_duration_since(Instant::now()),
                    None => Duration::ZERO,
                };
                if let Some((mut sample, meta)) = reader.pop_packed(wait) {
                    sample.timestamp = self.apply_shm_meta(meta);
                    return Ok(Some(sample));
                }
                if reader.is_closed() {
                    if self.conn.recover
                        && !self.reader_done.load(Ordering::Acquire)
                        && deadline.is_some_and(|d| Instant::now() < d)
                    {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    if !self.conn.recover || self.reader_done.load(Ordering::Acquire) {
                        return Err(lost_error());
                    }
                }
                if self.reader_done.load(Ordering::Acquire) {
                    return Err(lost_error());
                }
                return Ok(None);
            }
            let wait = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => Duration::ZERO,
            };
            return self.pull_packed_queue(wait);
        }
    }

    fn pull_packed_queue(&mut self, timeout: Duration) -> std::io::Result<Option<PackedSample>> {
        match self.queue.pop_packed_with_skip(timeout) {
            Some((mut s, skipped)) => {
                // Step 2: advance the dejitterer across lost/dropped samples
                // only when `seq/1` is active on this connection.
                if skipped > 0 && self.conn.numbered.load(Ordering::Relaxed) {
                    self.post
                        .skip_samples(u32::try_from(skipped).unwrap_or(u32::MAX));
                }
                // Every stage runs here, in the fixed order. SPEC.md 8.5.
                s.timestamp = self.post.process(s.timestamp, &mut self.source);
                Ok(Some(s))
            }
            None => {
                if self.reader_done.load(Ordering::Acquire) {
                    Err(lost_error())
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Read every sample that waits, up to `max`, with one lock.
    ///
    /// The samples go to the end of `out`. The call gives how many it added.
    /// Every timestamp passes through the stages that
    /// [`Inlet::set_postprocessing`] selected, in the order of one
    /// [`Inlet::pull`] for each sample.
    ///
    /// The timeout applies to the first sample only. The call never waits for
    /// `max` samples, because a program that shows live signals must show what
    /// arrived.
    ///
    /// With `CLOCKSYNC` selected, the first call can wait up to 5 s for the
    /// first offset measurement, as [`Inlet::pull`] does.
    ///
    /// This is the call for a fast stream. [`Inlet::pull`] takes the queue lock
    /// and reads the clock for each sample. A stream of 8 channels at 1000 Hz
    /// therefore costs 1000 locks each second with `pull`, and one lock for each
    /// block here.
    pub fn pull_chunk(
        &mut self,
        out: &mut Vec<Sample>,
        max: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        let mut scratch = std::mem::take(&mut self.packed_scratch);
        scratch.clear();
        let got = self.pull_chunk_packed(&mut scratch, max, timeout)?;
        out.extend(scratch.iter().map(PackedSample::to_sample));
        self.packed_scratch = scratch;
        Ok(got)
    }

    /// Read every waiting [`PackedSample`], up to `max`, with one lock and
    /// without allocating a `Vec<Value>`.
    pub fn pull_chunk_packed(
        &mut self,
        out: &mut Vec<PackedSample>,
        max: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        if max == 0 {
            return Ok(0);
        }
        let deadline = if timeout.is_zero() {
            None
        } else {
            Some(Instant::now() + timeout)
        };
        loop {
            self.sync_shm();
            if let Some(reader) = self.shm.as_ref().cloned() {
                let first = out.len();
                let mut metas = std::mem::take(&mut self.shm_meta_scratch);
                metas.clear();
                let wait = match deadline {
                    Some(d) => d.saturating_duration_since(Instant::now()),
                    None => Duration::ZERO,
                };
                let got = reader.pop_many_packed(out, &mut metas, max, wait);
                if got > 0 {
                    for (s, meta) in out[first..].iter_mut().zip(metas.iter().copied()) {
                        s.timestamp = self.apply_shm_meta(meta);
                    }
                    self.shm_meta_scratch = metas;
                    return Ok(got);
                }
                self.shm_meta_scratch = metas;
                if reader.is_closed() {
                    if self.conn.recover
                        && !self.reader_done.load(Ordering::Acquire)
                        && deadline.is_some_and(|d| Instant::now() < d)
                    {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    if !self.conn.recover || self.reader_done.load(Ordering::Acquire) {
                        return Err(lost_error());
                    }
                }
                if self.reader_done.load(Ordering::Acquire) {
                    return Err(lost_error());
                }
                return Ok(0);
            }
            let first = out.len();
            self.skip_scratch.clear();
            let numbered = self.conn.numbered.load(Ordering::Relaxed);
            let wait = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => Duration::ZERO,
            };
            let got = self.queue.pop_many_packed_with_skips(
                out,
                numbered.then_some(&mut self.skip_scratch),
                max,
                wait,
            );
            // Every stage runs here, in the fixed order, one sample after another.
            // SPEC.md 8.5. The state of the filter carries across the block, so a
            // block gives the timestamps that the same samples get one at a time.
            if self.skip_scratch.is_empty() {
                for s in &mut out[first..] {
                    s.timestamp = self.post.process(s.timestamp, &mut self.source);
                }
            } else {
                let mut next_skip = 0usize;
                for (idx, s) in out[first..].iter_mut().enumerate() {
                    while next_skip < self.skip_scratch.len()
                        && self.skip_scratch[next_skip].0 == idx
                    {
                        let n = self.skip_scratch[next_skip].1;
                        self.post.skip_samples(u32::try_from(n).unwrap_or(u32::MAX));
                        next_skip += 1;
                    }
                    s.timestamp = self.post.process(s.timestamp, &mut self.source);
                }
            }
            if got == 0 && self.reader_done.load(Ordering::Acquire) {
                return Err(lost_error());
            }
            return Ok(got);
        }
    }

    /// Read up to `max_samples` into flat `f32` and timestamp buffers with one lock.
    pub fn pull_chunk_f32(
        &mut self,
        data: &mut Vec<f32>,
        timestamps: &mut Vec<f64>,
        max_samples: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        self.pull_chunk_flat(
            data,
            timestamps,
            max_samples,
            timeout,
            PackedSample::push_into_f32,
        )
    }

    /// Read up to `max_samples` into flat `f64` and timestamp buffers with one lock.
    pub fn pull_chunk_f64(
        &mut self,
        data: &mut Vec<f64>,
        timestamps: &mut Vec<f64>,
        max_samples: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        self.pull_chunk_flat(
            data,
            timestamps,
            max_samples,
            timeout,
            PackedSample::push_into_f64,
        )
    }

    /// Read up to `max_samples` into flat `i32` and timestamp buffers with one lock.
    pub fn pull_chunk_i32(
        &mut self,
        data: &mut Vec<i32>,
        timestamps: &mut Vec<f64>,
        max_samples: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        self.pull_chunk_flat(
            data,
            timestamps,
            max_samples,
            timeout,
            PackedSample::push_into_i32,
        )
    }

    /// Read up to `max_samples` into flat `i16` and timestamp buffers with one lock.
    pub fn pull_chunk_i16(
        &mut self,
        data: &mut Vec<i16>,
        timestamps: &mut Vec<f64>,
        max_samples: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        self.pull_chunk_flat(
            data,
            timestamps,
            max_samples,
            timeout,
            PackedSample::push_into_i16,
        )
    }

    /// Read up to `max_samples` into flat `i8` and timestamp buffers with one lock.
    pub fn pull_chunk_i8(
        &mut self,
        data: &mut Vec<i8>,
        timestamps: &mut Vec<f64>,
        max_samples: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        self.pull_chunk_flat(
            data,
            timestamps,
            max_samples,
            timeout,
            PackedSample::push_into_i8,
        )
    }

    /// Read up to `max_samples` into flat `i64` and timestamp buffers with one lock.
    pub fn pull_chunk_i64(
        &mut self,
        data: &mut Vec<i64>,
        timestamps: &mut Vec<f64>,
        max_samples: usize,
        timeout: Duration,
    ) -> std::io::Result<usize> {
        self.pull_chunk_flat(
            data,
            timestamps,
            max_samples,
            timeout,
            PackedSample::push_into_i64,
        )
    }

    fn pull_chunk_flat<T>(
        &mut self,
        data: &mut Vec<T>,
        timestamps: &mut Vec<f64>,
        max_samples: usize,
        timeout: Duration,
        unpack: fn(&PackedSample, &mut Vec<T>),
    ) -> std::io::Result<usize> {
        let mut scratch = std::mem::take(&mut self.packed_scratch);
        scratch.clear();
        let got = self.pull_chunk_packed(&mut scratch, max_samples, timeout)?;
        let chans = self.info.channel_count as usize;
        data.reserve(got * chans);
        timestamps.reserve(got);
        for s in &scratch {
            unpack(s, data);
            timestamps.push(s.timestamp);
        }
        self.packed_scratch = scratch;
        Ok(got)
    }

    /// How many samples wait for the application.
    pub fn samples_available(&self) -> usize {
        let shm_len = self
            .conn
            .shm
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |r| r.len());
        self.queue.len() + shm_len
    }

    /// How many samples the queue has dropped.
    ///
    /// Nothing on the wire carries this number, so a peer cannot learn it.
    /// SPEC.md 8.7. This exists for a local report only.
    pub fn samples_dropped(&self) -> u64 {
        let shm_cur = self
            .conn
            .shm
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |r| r.total_dropped());
        self.queue.dropped() + self.conn.shm_dropped_prev.load(Ordering::Acquire) + shm_cur
    }

    /// How many samples never reached this inlet, since it opened.
    ///
    /// The count comes from the `seq/1` numbers (`docs/extensions.md`). It
    /// shows a sample that the outlet dropped from a full queue, and the
    /// samples between a lost connection and the next one. The value is
    /// `None` when the current connection does not use `seq/1`, for example
    /// with a liblsl outlet. `None` means unknown, not zero.
    ///
    /// The inlet queue drops after this count, so a full total adds
    /// [`Inlet::samples_dropped`].
    pub fn samples_lost(&self) -> Option<u64> {
        if self.conn.numbered.load(Ordering::SeqCst) {
            Some(self.conn.lost.load(Ordering::SeqCst))
        } else {
            None
        }
    }

    /// How many samples came from the history of the outlet, since the
    /// inlet opened.
    ///
    /// After a lost connection, an outlet with the `resume/1` feature sends
    /// the samples of the dropout again (`docs/extensions.md`, section
    /// `resume`). These samples arrive late, with their original
    /// timestamps. [`Inlet::samples_lost`] does not count them.
    ///
    /// The value is `None` when the current connection does not use
    /// `resume/1`. `None` means unknown, not zero.
    pub fn samples_resent(&self) -> Option<u64> {
        if self.conn.resumed.load(Ordering::SeqCst) {
            Some(self.conn.resent.load(Ordering::SeqCst))
        } else {
            None
        }
    }

    /// True while the samples of the connection arrive on UDP, with the
    /// `dgram/1` feature. `docs/extensions.md`, section `dgram`.
    pub fn on_udp(&self) -> bool {
        self.conn.on_udp.load(Ordering::SeqCst)
    }

    /// True while the samples of the connection arrive through shared memory,
    /// with the `shm/1` feature (`docs/extensions.md`, section `shm`).
    pub fn on_shm(&self) -> bool {
        self.conn.on_shm.load(Ordering::SeqCst)
    }

    /// True while wire compression (`comp/1`) is active on this connection.
    pub fn is_compressed(&self) -> bool {
        self.conn.compressed.load(Ordering::SeqCst)
    }

    /// True while negotiated transport encryption (`enc/1`) is active on this
    /// connection (`docs/roadmap.md`, step 14).
    pub fn is_encrypted(&self) -> bool {
        self.conn.encrypted.load(Ordering::SeqCst)
    }

    /// True when the current connection negotiated `meta/1` live metadata
    /// (`docs/roadmap.md`, step 16).
    pub fn has_live_metadata(&self) -> bool {
        self.conn.meta_enabled.load(Ordering::SeqCst)
    }

    /// Number of unread live metadata updates currently queued on this inlet.
    pub fn pending_metadata_count(&self) -> usize {
        self.conn.metadata.lock().unwrap().pending.len()
    }

    /// Adjust a raw outlet timestamp with the inlet's active clock
    /// synchronization, drift, and device-delay settings so metadata and gap
    /// timestamps match pulled sample timestamps.
    fn adjust_raw_timestamp(&self, raw: f64) -> f64 {
        let mut ts = raw;
        let flags = self.post.options();
        if flags & labstream_time::flags::DRIFT != 0 {
            if let Some(off) = self.clock.smooth_offset_at(ts) {
                ts += off;
            } else if let Some(off) = self.clock.offset() {
                ts += off;
            }
        } else if flags & labstream_time::flags::CLOCKSYNC != 0 {
            if let Some(off) = self.clock.offset() {
                ts += off;
            }
        }
        if flags & labstream_time::flags::DEVICE_DELAY != 0 {
            let d = self.post.device_delay();
            if d.is_finite() {
                ts -= d;
            }
        }
        ts
    }

    /// Drain all pending live metadata updates in order.
    pub fn pull_metadata(&self) -> Vec<labstream_proto::meta::MetadataUpdate> {
        let mut drained: Vec<labstream_proto::meta::MetadataUpdate> = {
            let mut inbox = self.conn.metadata.lock().unwrap();
            inbox.pending.drain(..).collect()
        };
        for u in &mut drained {
            u.timestamp = self.adjust_raw_timestamp(u.timestamp);
        }
        drained
    }

    /// Pop the oldest pending live metadata update, if any.
    pub fn pull_metadata_one(&self) -> Option<labstream_proto::meta::MetadataUpdate> {
        let mut u = self.conn.metadata.lock().unwrap().pending.pop_front()?;
        u.timestamp = self.adjust_raw_timestamp(u.timestamp);
        Some(u)
    }

    /// Snapshot the latest live metadata value received for each key.
    pub fn metadata(
        &self,
    ) -> std::collections::BTreeMap<String, labstream_proto::meta::MetadataUpdate> {
        let mut map = self.conn.metadata.lock().unwrap().latest.clone();
        for u in map.values_mut() {
            u.timestamp = self.adjust_raw_timestamp(u.timestamp);
        }
        map
    }

    /// Ratio `wire_bytes / raw_bytes` observed on this connection when
    /// `comp/1` is active, or `None` when uncompressed or before data arrives.
    pub fn compression_ratio(&self) -> Option<f64> {
        if !self.is_compressed() {
            return None;
        }
        let raw = self.conn.raw_bytes.load(Ordering::Relaxed);
        if raw == 0 {
            return None;
        }
        let wire = self.conn.wire_bytes.load(Ordering::Relaxed);
        Some(wire as f64 / raw as f64)
    }

    /// The size of the queue, in samples.
    pub fn buffer_capacity(&self) -> usize {
        self.queue.capacity()
    }

    /// True once the connection ended and every sample has been pulled.
    pub fn is_finished(&self) -> bool {
        self.reader_done.load(Ordering::SeqCst) && self.samples_available() == 0
    }

    /// True once the connection ends permanently.
    pub fn is_lost(&self) -> bool {
        if self.reader_done.load(Ordering::Acquire) {
            return true;
        }
        if !self.conn.recover {
            if let Some(r) = self.conn.shm.lock().unwrap().as_ref() {
                if r.is_closed() {
                    return true;
                }
            }
        }
        false
    }

    /// Snapshot the health of this inlet in one call. `docs/health.md`.
    pub fn health(&self) -> InletHealth {
        let pending_shm_drop = {
            let guard = self.conn.shm.lock().unwrap();
            if let Some(r) = guard.as_ref() {
                if self.conn.latency.measure(self.clock.offset()).is_none() {
                    if let Some(ts) = r.peek_latest_timestamp() {
                        self.conn.latency.record(ts);
                    }
                }
                usize::from(r.pending_drops() > 0)
            } else {
                0
            }
        };
        let gap_count = self.conn.gaps.lock().unwrap().len()
            + self.conn.pending_gaps.lock().unwrap().len()
            + self.queue.drop_gap_count()
            + self.conn.shm_drop_gaps.lock().unwrap().len()
            + pending_shm_drop;
        InletHealth {
            latency: self.conn.latency.measure(self.clock.offset()),
            lost: self.samples_lost(),
            dropped: self.samples_dropped(),
            resent: self.samples_resent(),
            clock_uncertainty: self.time_uncertainty(),
            clock_drift: self.clock_drift(),
            recoveries: self.recoveries(),
            connected: self.is_connected(),
            on_udp: self.on_udp(),
            on_shm: self.on_shm(),
            compressed: self.is_compressed(),
            encrypted: self.is_encrypted(),
            compression_ratio: self.compression_ratio(),
            buffered: self.samples_available(),
            buffer_capacity: self.buffer_capacity(),
            gap_count,
        }
    }

    /// Snapshot every gap recorded on this inlet, sorted by start timestamp.
    ///
    /// Includes both network/outlet losses (`GapKind::Lost`) and local buffer
    /// overflows (`GapKind::Dropped`).
    pub fn gaps(&self) -> Vec<Gap> {
        let mut out: Vec<Gap> = self
            .conn
            .pending_gaps
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        out.extend(self.conn.gaps.lock().unwrap().snapshot(0.0));
        out.extend(self.queue.drop_gaps(0.0));
        out.extend(self.conn.shm_drop_gaps.lock().unwrap().iter().copied());
        if let Some(r) = self.conn.shm.lock().unwrap().as_ref() {
            let pending = r.pending_drops();
            if pending > 0 {
                if let Some(end_ts) = r.peek_latest_timestamp() {
                    let last = f64::from_bits(self.conn.shm_last_ts_bits.load(Ordering::Relaxed));
                    let start = if last.is_finite() { last } else { end_ts };
                    out.push(Gap {
                        start,
                        end: end_ts,
                        count: pending,
                        kind: GapKind::Dropped,
                    });
                }
            }
        }
        for g in &mut out {
            g.start = self.adjust_raw_timestamp(g.start);
            g.end = self.adjust_raw_timestamp(g.end);
        }
        out.sort_by(|a, b| a.start.total_cmp(&b.start));
        out
    }

    /// Drain and return up to `max` finalized gaps recorded since the last
    /// call, sorted by start timestamp. Excess gaps remain queued for the next
    /// call.
    pub fn take_gaps_up_to(&self, max: usize) -> Vec<Gap> {
        if max == 0 {
            return Vec::new();
        }
        let mut raw: Vec<Gap> = self.conn.pending_gaps.lock().unwrap().drain(..).collect();
        raw.extend(self.conn.gaps.lock().unwrap().take(0.0));
        raw.extend(self.queue.take_drop_gaps(0.0));
        raw.extend(self.conn.shm_drop_gaps.lock().unwrap().drain(..));
        raw.sort_by(|a, b| a.start.total_cmp(&b.start));
        if raw.len() > max {
            let mut stashed = self.conn.pending_gaps.lock().unwrap();
            for g in raw.drain(max..) {
                if stashed.len() >= MAX_GAPS {
                    stashed.pop_front();
                }
                stashed.push_back(g);
            }
        }
        for g in &mut raw {
            g.start = self.adjust_raw_timestamp(g.start);
            g.end = self.adjust_raw_timestamp(g.end);
        }
        raw
    }

    /// Drain and return every finalized gap recorded since the last call,
    /// sorted by start timestamp.
    pub fn take_gaps(&self) -> Vec<Gap> {
        self.take_gaps_up_to(usize::MAX)
    }
}

impl Drop for Inlet {
    fn drop(&mut self) {
        self.clock.stop();
        self.queue.close();
        if let Some(r) = self.conn.shm.lock().unwrap().as_ref() {
            r.close_local();
        }
        if let Some(s) = self.conn.tcp_shutdown.lock().unwrap().take() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

/// Read samples, and rebuild the connection when the source goes away.
///
/// SPEC.md 10.1 records what liblsl does: the inlet finds the stream again by
/// name, type, source identifier, channel count, and channel format. The
/// instance identifier changes across a restart, and the clock state clears
/// because the old fit describes a process that no longer exists.
#[allow(clippy::too_many_arguments)]
fn read_and_recover(
    mut sock: TcpStream,
    mut carry: Vec<u8>,
    mut codec: labstream_wire::Codec,
    queue: Arc<SampleQueue>,
    done: Arc<AtomicBool>,
    clock: Arc<ClockState>,
    conn: Arc<ConnState>,
    buffer_samples: i32,
    resume: Option<features::ResumeParam>,
    dgram: Option<features::DgramParam>,
    mut shm: Option<Arc<crate::shm::ShmReader>>,
    mut enc_reader: Option<crate::enc::EncReader>,
    initial_compressed: bool,
    requested_selection: Option<features::SelectParam>,
) {
    let mut tmp = vec![0u8; 65536];
    let mut batch: Vec<PackedSample> = Vec::new();
    let mut batch_skips: Vec<(usize, u64)> = Vec::new();
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut last_data = Instant::now();
    let mut tcp_comp = initial_compressed
        .then(|| labstream_proto::comp::CompState::new(codec.format, codec.channels));

    // Most samples of a chunk carry no timestamp. The reader rebuilds each one
    // from the position in the stream, and the accumulator runs for the life of
    // the connection. SPEC.md 8.1.
    let srate = {
        let base = conn.info.lock().unwrap().nominal_srate;
        match conn.selection.lock().unwrap().as_ref() {
            Some(sel) => sel.output_srate(base),
            None => base,
        }
    };
    let mut deducer = labstream_wire::TimestampDeducer::new(srate);

    // The `seq/1` count. It lives as long as the inlet, so the first record
    // after a reconnect to the same outlet shows the gap.
    let mut counter = labstream_proto::seq::Counter::new();

    // The `resume/1` state. The epoch identifies the run of the outlet, and
    // `until` is the first live number of the current connection. A sample
    // below it came from the history. `docs/extensions.md`, section `resume`.
    let mut epoch = resume.map(|p| p.epoch);
    let mut until = resume.map(|p| p.number);
    let mut resent: u64 = 0;

    // The `dgram/1` part of the current connection, if it agreed to it.
    // `docs/extensions.md`, section `dgram`.
    let start_dgram = |param: Option<features::DgramParam>,
                       sock: &TcpStream,
                       codec: labstream_wire::Codec,
                       until: Option<u64>|
     -> Option<crate::dgram_in::DgramIn> {
        crate::dgram_in::DgramIn::start(
            param?,
            sock,
            codec,
            Arc::clone(&queue),
            Arc::clone(&conn.lost),
            Arc::clone(&conn.gaps),
            Arc::clone(&conn.latency),
            Arc::clone(&conn.wire_bytes),
            Arc::clone(&conn.raw_bytes),
            until,
        )
    };
    let mut dg = start_dgram(dgram, &sock, codec, until);

    'session: loop {
        if queue.is_closed() {
            break 'session;
        }

        // While `shm/1` is active, samples travel through shared memory and
        // the TCP socket carries end-of-stream, recovery triggers, and `meta/1`
        // live metadata records.
        let ended = if let Some(ref reader) = shm {
            match sock.read(&mut tmp) {
                Ok(0) => Some(Ending::Closed),
                Ok(n) => {
                    if conn.meta_enabled.load(Ordering::SeqCst) {
                        carry.extend_from_slice(&tmp[..n]);
                        let mut pos = 0usize;
                        loop {
                            match labstream_proto::meta::peek(&carry[pos..]) {
                                labstream_proto::meta::Next::Record(upd, used) => {
                                    conn.metadata.lock().unwrap().push(upd);
                                    pos += used;
                                }
                                labstream_proto::meta::Next::Incomplete => break,
                                labstream_proto::meta::Next::Other
                                | labstream_proto::meta::Next::Invalid => {
                                    pos = carry.len();
                                    break;
                                }
                            }
                        }
                        if pos > 0 {
                            carry.drain(..pos);
                        }
                    }
                    None
                }
                Err(ref e) if read_timed_out(e) => {
                    if reader.is_closed() {
                        Some(Ending::Closed)
                    } else {
                        None
                    }
                }
                Err(_) => Some(Ending::Closed),
            }
        } else {
            // Decode everything already buffered before reading more. The whole
            // read goes into the queue with one lock.
            let numbered = conn.numbered.load(Ordering::SeqCst);
            let meta_on = conn.meta_enabled.load(Ordering::SeqCst);
            batch_skips.clear();
            let decoded = decode_buffered(
                &codec,
                &mut carry,
                &mut deducer,
                numbered.then_some(&mut counter),
                until.map(|n| (n, &mut resent)),
                dg.as_ref(),
                Some(&conn.gaps),
                tcp_comp.as_mut(),
                Some((&conn.wire_bytes, &conn.raw_bytes)),
                meta_on.then_some(&conn.metadata),
                &mut batch_skips,
                &mut batch,
            );
            match dg.as_ref() {
                // The merged stream owns loss, gaps, and dejitter skips for a
                // `dgram` connection.
                Some(d) => {
                    d.deliver(&queue, &conn.lost);
                    conn.on_udp.store(d.on_udp(), Ordering::SeqCst);
                }
                None => conn.lost.store(counter.lost(), Ordering::SeqCst),
            }
            conn.resent.store(resent, Ordering::SeqCst);
            if !batch.is_empty() {
                last_data = Instant::now();
                if let Some(last) = batch.last() {
                    conn.latency.record(last.timestamp);
                }
                queue.push_owned_packed_with_skips(&mut batch, &batch_skips);
            } else if dg.is_none() && !batch_skips.is_empty() {
                for &(_, count) in &batch_skips {
                    queue.record_skipped(count);
                }
            }
            if let Err(ref e) = decoded {
                if std::env::var_os("LSL_TRACE_RECOVER").is_some()
                    || std::env::var_os("LSL_TRACE_DGRAM").is_some()
                {
                    eprintln!("TRACE decode error (closing inlet): {e:?}");
                }
                // A stream that cannot be decoded is not worth recovering.
                // The bytes are wrong, not missing.
                break 'session;
            }

            match sock.read(&mut tmp) {
                Ok(0) => Some(Ending::Closed),
                Ok(n) => {
                    if let Some(ref mut er) = enc_reader {
                        if er.decrypt_into(&tmp[..n], &mut carry).is_err() {
                            break 'session;
                        }
                    } else {
                        carry.extend_from_slice(&tmp[..n]);
                    }
                    last_data = Instant::now();
                    None
                }
                Err(ref e) if read_timed_out(e) => {
                    // Without recovery, a quiet stream must stay open until the
                    // socket closes. In liblsl, `src/inlet_connection.cpp:80`
                    // starts the watchdog thread only when `recovery_enabled_`
                    // is true.
                    if !conn.recover {
                        None
                    } else {
                        let threshold = watchdog_threshold();
                        let on_udp = dg.as_ref().is_some_and(|d| d.heard_within(threshold));
                        if on_udp {
                            last_data = Instant::now();
                        }
                        if last_data.elapsed() > threshold {
                            Some(Ending::Quiet)
                        } else {
                            None
                        }
                    }
                }
                Err(_) => Some(Ending::Closed),
            }
        };

        let ending = match ended {
            Some(e) => e,
            None => continue,
        };
        let trace = std::env::var_os("LSL_TRACE_RECOVER").is_some();
        if trace {
            eprintln!("TRACE recover: {ending:?}, recover={}", conn.recover);
        }
        if ending == Ending::Closed {
            if let Some(old_shm) = shm.take() {
                if conn.recover {
                    if let Some(exp) = old_shm.close_for_recovery() {
                        counter.resync(exp);
                        conn.shm_next_expected.store(exp, Ordering::Release);
                    }
                } else {
                    old_shm.close_local();
                }
            }
            conn.on_shm.store(false, Ordering::SeqCst);
        }
        if !conn.recover {
            break;
        }
        let known = conn.info.lock().unwrap().clone();
        if trace {
            eprintln!(
                "TRACE recover: query {:?} recoverable={}",
                known.recovery_query(),
                known.is_recoverable()
            );
        }
        if !known.is_recoverable() {
            // Without a source identifier the query can match another stream,
            // so liblsl refuses to recover. SPEC.md 10.1.
            break;
        }
        if ending == Ending::Closed {
            conn.connected.store(false, Ordering::SeqCst);
        }

        // With `dgram`, the merged stream knows the next number. The count
        // takes it, and the next connection asks from it. A quiet
        // connection can still continue, so its `dgram` part stays until a
        // new connection replaces the socket.
        if ending == Ending::Closed {
            if let Some(e) = dg.take().and_then(|d| d.close()) {
                counter.resync(e);
            }
            conn.on_udp.store(false, Ordering::SeqCst);
        }

        // Try until a connection exists again, or the inlet closes.
        loop {
            if queue.is_closed() {
                break 'session;
            }

            // A closed connection to an outlet that still runs is the usual
            // case after a network fault. The handshake sends the old
            // instance identifier, and the outlet answers with its own, so a
            // different outlet on the same port cannot attach. liblsl
            // connects again to the same endpoint after an error
            // (`src/data_receiver.cpp:331-345`).
            if ending == Ending::Closed {
                // With `resume/1`, the request asks for the samples from the
                // number that the count expects. `docs/extensions.md`,
                // negotiation rule 5.
                let from = epoch
                    .zip(counter.expected())
                    .map(|(epoch, number)| features::ResumeParam { epoch, number });
                if let Ok(hs) = handshake(
                    &known,
                    Duration::from_secs(1),
                    buffer_samples,
                    from,
                    requested_selection.as_ref(),
                ) {
                    let (s, c, new_codec, new_sel, new_shm, new_enc, rest) = (
                        hs.stream,
                        hs.client,
                        hs.codec,
                        hs.selection,
                        hs.shm,
                        hs.enc_reader,
                        hs.carry,
                    );
                    if trace {
                        eprintln!("TRACE recover: connected again to {}", known.uid);
                    }
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    *conn.tcp_shutdown.lock().unwrap() = s.try_clone().ok();
                    sock = s;
                    carry = rest;
                    codec = new_codec;
                    enc_reader = new_enc;
                    conn.encrypted.store(enc_reader.is_some(), Ordering::SeqCst);
                    let eff_srate = new_sel.as_ref().map_or(known.nominal_srate, |sel| {
                        sel.output_srate(known.nominal_srate)
                    });
                    clock.set_srate(eff_srate);
                    *conn.selection.lock().unwrap() = new_sel;
                    let answer = features::resume_answer(c.features());
                    // A new epoch is a new run of the outlet with the old
                    // instance identifier. Its counter, its timestamps, and
                    // its clock offset are new. `docs/extensions.md`,
                    // negotiation rule 8.
                    if let (Some(old), Some(a)) = (epoch, answer) {
                        if old != a.epoch {
                            if trace {
                                eprintln!("TRACE recover: a new run of the outlet");
                            }
                            counter.restart();
                            conn.shm_next_expected.store(u64::MAX, Ordering::Release);
                            deducer = labstream_wire::TimestampDeducer::new(eff_srate);
                            clock.reset_offset();
                            conn.gaps.lock().unwrap().reset_cursor();
                            queue.clear_skips();
                        }
                    }
                    if let Some(a) = answer {
                        epoch = Some(a.epoch);
                    }
                    if new_shm.is_some()
                        && conn.shm_next_expected.load(Ordering::Acquire) == u64::MAX
                    {
                        if let Some(exp) = counter.expected() {
                            conn.shm_next_expected.store(exp, Ordering::Release);
                        }
                    }
                    until = answer.map(|a| a.number);
                    *conn.shm.lock().unwrap() = new_shm.clone();
                    conn.on_shm.store(new_shm.is_some(), Ordering::SeqCst);
                    conn.shm_gen.fetch_add(1, Ordering::Release);
                    let new_comp = new_shm.is_none() && features::comp_answer(c.features());
                    conn.compressed.store(new_comp, Ordering::SeqCst);
                    tcp_comp = new_comp.then(|| {
                        labstream_proto::comp::CompState::new(codec.format, codec.channels)
                    });
                    shm = new_shm;
                    dg = if shm.is_some() {
                        None
                    } else {
                        start_dgram(features::dgram_answer(c.features()), &sock, codec, until)
                    };
                    conn.resumed.store(answer.is_some(), Ordering::SeqCst);
                    conn.numbered.store(uses_seq(&c), Ordering::SeqCst);
                    conn.meta_enabled.store(
                        features::has(c.features(), features::META, 1),
                        Ordering::SeqCst,
                    );
                    conn.recoveries.fetch_add(1, Ordering::SeqCst);
                    conn.connected.store(true, Ordering::SeqCst);
                    last_data = Instant::now();
                    break;
                }
            }

            let found = find_again(&known);
            if trace {
                eprintln!("TRACE recover: found {found:?}");
            }
            match found {
                Found::Moved(fresh) => {
                    match handshake(
                        &fresh,
                        Duration::from_secs(5),
                        buffer_samples,
                        None,
                        requested_selection.as_ref(),
                    ) {
                        Ok(hs) => {
                            let (s, c, new_codec, new_sel, new_shm, new_enc, rest) = (
                                hs.stream,
                                hs.client,
                                hs.codec,
                                hs.selection,
                                hs.shm,
                                hs.enc_reader,
                                hs.carry,
                            );
                            // The old connection ends here. No sample of it
                            // goes to the queue after this point.
                            if let Some(old) = dg.take() {
                                old.close();
                            }
                            conn.on_udp.store(false, Ordering::SeqCst);
                            let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                            *conn.tcp_shutdown.lock().unwrap() = s.try_clone().ok();
                            sock = s;
                            carry = rest;
                            codec = new_codec;
                            enc_reader = new_enc;
                            conn.encrypted.store(enc_reader.is_some(), Ordering::SeqCst);
                            let eff_srate = new_sel.as_ref().map_or(fresh.nominal_srate, |sel| {
                                sel.output_srate(fresh.nominal_srate)
                            });
                            clock.set_srate(eff_srate);
                            *conn.selection.lock().unwrap() = new_sel;
                            // The old offset, the old fit, and the timestamp
                            // accumulator all describe a process that has
                            // gone. The probes go to the new service port
                            // (`src/time_receiver.cpp:26-33`).
                            // The new target goes in first, so that a burst to
                            // the old target cannot publish after the reset.
                            if let Some(target) = service_endpoint(&fresh) {
                                clock.retarget(target);
                            }
                            clock.reset_offset();
                            deducer = labstream_wire::TimestampDeducer::new(eff_srate);
                            // A new outlet has a new counter and a new epoch.
                            counter.restart();
                            conn.shm_next_expected.store(u64::MAX, Ordering::Release);
                            conn.gaps.lock().unwrap().reset_cursor();
                            queue.clear_skips();
                            let answer = features::resume_answer(c.features());
                            epoch = answer.map(|a| a.epoch);
                            until = answer.map(|a| a.number);
                            *conn.shm.lock().unwrap() = new_shm.clone();
                            conn.on_shm.store(new_shm.is_some(), Ordering::SeqCst);
                            conn.shm_gen.fetch_add(1, Ordering::Release);
                            let new_comp = new_shm.is_none() && features::comp_answer(c.features());
                            conn.compressed.store(new_comp, Ordering::SeqCst);
                            conn.wire_bytes.store(0, Ordering::Relaxed);
                            conn.raw_bytes.store(0, Ordering::Relaxed);
                            tcp_comp = new_comp.then(|| {
                                labstream_proto::comp::CompState::new(codec.format, codec.channels)
                            });
                            shm = new_shm;
                            dg = if shm.is_some() {
                                None
                            } else {
                                start_dgram(
                                    features::dgram_answer(c.features()),
                                    &sock,
                                    codec,
                                    until,
                                )
                            };
                            conn.resumed.store(answer.is_some(), Ordering::SeqCst);
                            conn.numbered.store(uses_seq(&c), Ordering::SeqCst);
                            conn.meta_enabled.store(
                                features::has(c.features(), features::META, 1),
                                Ordering::SeqCst,
                            );
                            *conn.info.lock().unwrap() = *fresh;
                            conn.recoveries.fetch_add(1, Ordering::SeqCst);
                            conn.connected.store(true, Ordering::SeqCst);
                            last_data = Instant::now();
                            break;
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(500)),
                    }
                }
                Found::Same | Found::Nothing if ending == Ending::Quiet => {
                    // The socket is still open. liblsl does nothing in this
                    // case and continues to read (`src/inlet_connection.cpp:187-188`).
                    // The next check comes after one more watchdog period.
                    last_data = Instant::now();
                    break;
                }
                Found::Same | Found::Nothing => {
                    // Wait a little so that the outlet does not see a flood of
                    // connections. liblsl waits the same time
                    // (`src/data_receiver.cpp:345`).
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    }

    conn.connected.store(false, Ordering::SeqCst);
    conn.on_udp.store(false, Ordering::SeqCst);
    conn.on_shm.store(false, Ordering::SeqCst);
    if let Some(old_dg) = dg.take() {
        old_dg.close();
    }
    if let Some(old_shm) = shm.take() {
        old_shm.close_local();
    }
    done.store(true, Ordering::SeqCst);
    // No new offset can matter now. A stop also ends a wait for the first one.
    clock.stop();
    queue.close();
}

/// Decode every whole sample in `carry` and add it to `out`.
///
/// The bytes of the decoded samples leave `carry` with one move at the end.
/// A move after each sample costs time in proportion to the square of the
/// buffer size, and a burst of data fills the buffer.
///
/// The bytes of a sample that is not complete stay in `carry`.
///
/// `resent` holds `N`, the first live number of a `resume/1` connection, and
/// the count of samples below it. A numbered sample below `N` came from the
/// history of the outlet.
#[allow(clippy::too_many_arguments)]
fn decode_buffered(
    codec: &labstream_wire::Codec,
    carry: &mut Vec<u8>,
    deducer: &mut labstream_wire::TimestampDeducer,
    mut counter: Option<&mut labstream_proto::seq::Counter>,
    mut resent: Option<(u64, &mut u64)>,
    dg: Option<&crate::dgram_in::DgramIn>,
    tcp_gaps: Option<&Arc<Mutex<GapTracker>>>,
    mut comp: Option<&mut labstream_proto::comp::CompState>,
    byte_stats: Option<(&AtomicU64, &AtomicU64)>,
    meta_inbox: Option<&Mutex<MetadataInbox>>,
    batch_skips: &mut Vec<(usize, u64)>,
    out: &mut Vec<PackedSample>,
) -> Result<(), labstream_wire::Error> {
    use labstream_proto::dgram::{self, Record};
    use labstream_proto::seq::{peek, Next, RECORD_LEN};
    let mut pos = 0;
    let mut wire_acc = 0u64;
    let mut raw_acc = 0u64;
    let mut last_tcp_ts: Option<f64> = None;
    let mut first_tcp_ts: Option<f64> = None;
    let mut had_gap_event = false;
    let result = loop {
        // With `seq/1`, a numbering record can stand before a sample. A cut
        // record waits for more bytes, as a cut sample does.
        if let Some(c) = counter.as_deref_mut() {
            match peek(&carry[pos..]) {
                Next::Record(n) => {
                    let before = c.lost();
                    c.record(n);
                    let delta = c.lost().saturating_sub(before);
                    if let Some(d) = dg {
                        d.seq_record(n, c.lost(), delta);
                    } else if delta > 0 {
                        if let Some(g) = tcp_gaps {
                            let mut tracker = g.lock().unwrap();
                            if let (Some(first), Some(last)) =
                                (first_tcp_ts.take(), last_tcp_ts.take())
                            {
                                tracker.on_batch(first, last);
                            }
                            tracker.record_lost(delta);
                            had_gap_event = true;
                        }
                        batch_skips.push((out.len(), delta));
                    }
                    pos += RECORD_LEN;
                    continue;
                }
                Next::Incomplete => break Ok(()),
                Next::Sample => {}
            }
        }
        // With `dgram/1`, a path record can stand before a sample.
        if let Some(d) = dg {
            match dgram::peek(&carry[pos..]) {
                Record::Path { path, .. } => {
                    d.path(path);
                    pos += dgram::PATH_LEN;
                    continue;
                }
                Record::Incomplete => break Ok(()),
                _ => {}
            }
        }
        // With `meta/1`, a live metadata record can stand before a sample.
        if let Some(inbox) = meta_inbox {
            match labstream_proto::meta::peek(&carry[pos..]) {
                labstream_proto::meta::Next::Record(upd, used) => {
                    inbox.lock().unwrap().push(upd);
                    pos += used;
                    continue;
                }
                labstream_proto::meta::Next::Incomplete => break Ok(()),
                labstream_proto::meta::Next::Invalid => {
                    break Err(labstream_wire::Error::BadTag(labstream_proto::meta::TAG))
                }
                labstream_proto::meta::Next::Other => {}
            }
        }
        let step = match comp.as_deref_mut() {
            Some(c) => c.decode_tcp_sample(codec, &carry[pos..]),
            None => codec
                .decode_packed(&carry[pos..])
                .map(|(s, used)| (s, used, used)),
        };
        match step {
            Ok((mut sample, used, plain_wire)) => {
                pos += used;
                wire_acc += used as u64;
                raw_acc += plain_wire as u64;
                sample.timestamp = deducer.apply(sample.timestamp);
                let number = counter.as_deref().and_then(|c| c.expected());
                if let Some(c) = counter.as_deref_mut() {
                    if let (Some(number), Some((until, n))) = (c.expected(), resent.as_mut()) {
                        if number < *until {
                            **n += 1;
                        }
                    }
                    c.sample();
                }
                // A `dgram` connection merges its two paths by number.
                match (dg, number) {
                    (Some(d), Some(n)) => d.tcp_sample(n, sample),
                    _ => {
                        if first_tcp_ts.is_none() {
                            first_tcp_ts = Some(sample.timestamp);
                        }
                        last_tcp_ts = Some(sample.timestamp);
                        if had_gap_event {
                            if let Some(g) = tcp_gaps {
                                g.lock().unwrap().on_sample(sample.timestamp);
                            }
                            had_gap_event = false;
                            first_tcp_ts = None;
                        }
                        out.push(sample);
                    }
                }
            }
            Err(labstream_wire::Error::Truncated) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    if let (Some((wb, rb)), true) = (byte_stats, raw_acc > 0) {
        wb.fetch_add(wire_acc, Ordering::Relaxed);
        rb.fetch_add(raw_acc, Ordering::Relaxed);
    }
    if let (Some(g), Some(first), Some(last)) = (tcp_gaps, first_tcp_ts, last_tcp_ts) {
        g.lock().unwrap().on_batch(first, last);
    }
    carry.drain(..pos);
    result
}

/// Why the reader stopped reading the current connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The outlet closed the connection, or the socket reported an error.
    Closed,
    /// No data arrived for one watchdog period. The socket is still open.
    Quiet,
}

/// The result of a search for a lost stream.
#[derive(Debug)]
enum Found {
    /// The stream with the old instance identifier is still visible.
    Same,
    /// Exactly one stream matches, and it has a new instance identifier.
    Moved(Box<StreamInfo>),
    /// No stream matches, or more than one does.
    Nothing,
}

/// Find the stream again after its source restarted.
///
/// The query comes from [`StreamInfo::recovery_query`]. liblsl accepts the
/// result only when exactly one stream matches, because a source identifier
/// that is not unique would otherwise attach the inlet to the wrong stream
/// (`src/inlet_connection.cpp:188-192`).
fn find_again(known: &StreamInfo) -> Found {
    let found = match resolve(&known.recovery_query(), 1, Duration::from_secs(2)) {
        Ok(f) => f,
        Err(_) => return Found::Nothing,
    };
    // A result that still carries the old identifier means that the source
    // did not go away (`src/inlet_connection.cpp:186-188`).
    if found.iter().any(|f| f.uid == known.uid) {
        return Found::Same;
    }
    if found.len() != 1 {
        return Found::Nothing;
    }
    Found::Moved(Box::new(found.into_iter().next().unwrap()))
}

/// True when a read ended because its read timeout ran out.
///
/// On Unix, a read timeout gives `EAGAIN` (`WouldBlock`). `ETIMEDOUT`
/// (`TimedOut`) there means that the kernel ended the connection, for example
/// after keepalive probes got no answer. That is a lost connection, not a
/// quiet one. Windows gives `WSAETIMEDOUT` for a read timeout, so on Windows
/// both kinds mean a quiet connection.
fn read_timed_out(e: &std::io::Error) -> bool {
    match e.kind() {
        std::io::ErrorKind::WouldBlock => true,
        std::io::ErrorKind::TimedOut => cfg!(not(unix)),
        _ => false,
    }
}

/// Ask a data port for the whole description.
///
/// The exchange is one line out and a document back. The sender closes the
/// connection when the document is complete, so the reader reads to the end of
/// the stream (`src/info_receiver.cpp:60-67`).
///
/// A description that arrives with a created time of zero is not usable, and
/// liblsl retries. This returns an error instead, and the caller decides.
pub fn read_fullinfo(known: &StreamInfo, timeout: Duration) -> std::io::Result<StreamInfo> {
    let addr = data_endpoint(known)?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(b"LSL:fullinfo\r\n")?;
    stream.flush()?;

    let mut text = String::new();
    stream.read_to_string(&mut text)?;
    if text.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the outlet closed before sending fullinfo",
        ));
    }
    StreamInfo::from_fullinfo_xml(&text).map_err(std::io::Error::other)
}

/// Measure one standalone clock offset `(offset, remote_time, uncertainty)`
/// against the UDP service port of `info`.
///
/// In liblsl, `src/time_receiver.cpp:56-77` runs clock sync independently of
/// `open_stream()`.
pub fn measure_time_correction(info: &StreamInfo, timeout: Duration) -> Option<(f64, f64, f64)> {
    let target = service_endpoint(info)?;
    let clock = Arc::new(ClockState::default());
    let seed = Arc::new(Mutex::new(
        std::process::id() as u64 ^ 0x9E37_79B9_7F4A_7C15,
    ));
    crate::clock::start(target, Arc::clone(&clock), seed);
    let _ = clock.wait(timeout);
    let res = clock.measurement();
    clock.stop();
    res
}

/// True when the connection of this client uses `seq/1`.
fn uses_seq(client: &FeedClient) -> bool {
    features::has(client.features(), features::SEQ, 1)
}

/// Connect and run the whole handshake. SPEC.md 4 and 6.
///
/// The reader thread calls this again after a recovery, so it lives outside
/// [`Inlet`] and holds no state of its own.
///
/// `resume_from` is the epoch and the number for a `resume/1` request, or
/// `None` for a request with no parameter.
struct HandshakeResult {
    stream: TcpStream,
    client: FeedClient,
    codec: labstream_wire::Codec,
    selection: Option<features::SelectParam>,
    shm: Option<Arc<crate::shm::ShmReader>>,
    enc_reader: Option<crate::enc::EncReader>,
    carry: Vec<u8>,
}

fn handshake(
    info: &StreamInfo,
    timeout: Duration,
    buffer_samples: i32,
    resume_from: Option<features::ResumeParam>,
    selection: Option<&features::SelectParam>,
) -> std::io::Result<HandshakeResult> {
    let addr = data_endpoint(info)?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    crate::keepalive::enable(&stream);

    let mut params = FeedParams::new(&info.uid, info.format);
    params.hostname = crate::info::hostname();
    params.source_id = info.source_id.clone();
    params.session_id = info.session_id.clone();
    params.max_buffer_length = buffer_samples.max(1);

    // A labstream outlet answers the offer, and any other outlet ignores it.
    // `docs/extensions.md`.
    let allowed = &crate::config::get().features;
    let enc_policy = crate::enc::effective_policy();
    let enc_kp = if enc_policy.enabled {
        Some(crate::enc::EphemeralKey::generate()?)
    } else {
        None
    };
    let mut offer = features::offer(allowed);
    offer.extend(features::offer_resume(allowed, resume_from));
    offer.extend(features::offer_dgram(allowed));
    offer.extend(features::offer_select(allowed, selection));
    offer.extend(features::offer_comp(
        allowed,
        info.format == labstream_wire::Format::String,
    ));
    if let Some(ref kp) = enc_kp {
        offer.push(features::offer_enc(kp.public_bytes()));
    }
    if crate::shm::supported()
        && info.format != labstream_wire::Format::String
        && selection.map_or(true, |s| s.decimate <= 1)
    {
        offer.extend(features::offer_shm(allowed));
    }
    let (mut client, request) =
        FeedClient::start_with(params, info.format, info.channel_count as usize, offer);
    stream.write_all(&request)?;
    stream.flush()?;

    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];

    // Read the answer headers.
    loop {
        match client.on_headers(&buf) {
            Ok(used) => {
                buf.drain(..used);
                break;
            }
            Err(labstream_proto::header::Error::Incomplete) => {}
            Err(e @ labstream_proto::header::Error::UidMismatch { .. }) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    e.to_string(),
                ));
            }
            Err(ref e @ labstream_proto::header::Error::Status(ref s)) if s.code == 404 => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    e.to_string(),
                ));
            }
            Err(e) => return Err(std::io::Error::other(e.to_string())),
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the outlet closed during the handshake",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    // Fail immediately after reading headers if encryption is required and the
    // outlet did not negotiate `enc/1`, before waiting for any test pattern.
    if enc_policy.required && features::enc_answer(client.features()).is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "encryption is required (labstream.RequireEncryption = 1), but the outlet did not negotiate enc/1",
        ));
    }

    // Read the two test pattern samples and compare them.
    loop {
        match client.on_test_pattern(&buf) {
            Ok(used) => {
                buf.drain(..used);
                break;
            }
            Err(TestPatternError::Incomplete) => {}
            Err(e) => {
                return Err(std::io::Error::other(format!(
                    "the test pattern did not match: {e:?}"
                )))
            }
        }
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "the outlet closed before the test pattern",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    debug_assert_eq!(client.state(), State::Streaming);

    // Derive `enc/1` session key if both sides negotiated encryption, or fail
    // with a clear error when `labstream.RequireEncryption = 1`.
    let mut enc_reader = match (enc_kp, features::enc_answer(client.features())) {
        (Some(kp), Some(peer_enc)) => {
            let key = kp.derive_feed_key(peer_enc.pubkey, false, enc_policy.psk.as_deref())?;
            Some(crate::enc::EncReader::new(&key)?)
        }
        _ if enc_policy.required => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "encryption is required (labstream.RequireEncryption = 1), but the outlet did not negotiate enc/1",
            ));
        }
        _ => None,
    };

    // Decrypt any post-test-pattern bytes already buffered during the handshake,
    // and verify the outlet's initial key-confirmation frame so PSK mismatches
    // fail immediately during `open`.
    let carry = if let Some(ref mut er) = enc_reader {
        let mut plain = Vec::new();
        if !buf.is_empty() {
            er.decrypt_into(&buf, &mut plain)?;
            buf.clear();
        }
        if plain.is_empty() {
            // Read at least the outlet's initial authenticated frame (20 bytes).
            let mut got_confirm = false;
            while !got_confirm {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "outlet closed before encrypted key confirmation",
                    ));
                }
                let before = plain.len();
                er.decrypt_into(&tmp[..n], &mut plain)?;
                // `write_frame(&[])` produces 20 ciphertext bytes -> 0 plaintext
                // bytes, or combined with the initial `seq` record (>0 plaintext).
                // Once we have consumed at least 20 ciphertext bytes without
                // error, the first Poly1305 tag succeeded.
                if n >= 20 || plain.len() > before {
                    got_confirm = true;
                }
            }
        }
        plain
    } else {
        buf
    };

    let active_selection = features::select_answer(client.features());
    let out_channels = active_selection
        .as_ref()
        .map_or(info.channel_count as usize, |sel| {
            sel.output_channels(info.channel_count as usize)
        });
    let data_codec = match (&active_selection, client.agreement()) {
        (Some(_), Some(ag)) => labstream_wire::Codec::new(info.format, out_channels, ag.order)
            .with_suppress_subnormals(ag.suppress_subnormals),
        _ => *client.codec().expect("the handshake set the codec"),
    };

    // Steps 3-4 of `docs/extensions.md` (`shm`): open the segment, verify its
    // random token, and reply `shm-ok <token>` or `shm-no` on TCP.
    let shm = if enc_reader.is_none() {
        if let Some(sp) = features::shm_answer(client.features()) {
            match crate::shm::ShmReader::open(sp.id, info.format, out_channels) {
                Ok(reader) => {
                    crate::shm::write_shm_ok(&mut stream, reader.token())?;
                    Some(Arc::new(reader))
                }
                Err(_) => {
                    crate::shm::write_shm_no(&mut stream)?;
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok(HandshakeResult {
        stream,
        client,
        codec: data_codec,
        selection: active_selection,
        shm,
        enc_reader,
        carry,
    })
}

impl Inlet {
    /// True while the reader is attached to a source.
    ///
    /// A recovery sets this to false until the stream is found again.
    pub fn is_connected(&self) -> bool {
        self.conn.connected.load(Ordering::SeqCst)
    }

    /// How many times the connection has been rebuilt. SPEC.md 10.1.
    pub fn recoveries(&self) -> u64 {
        self.conn.recoveries.load(Ordering::SeqCst)
    }

    /// The stream that the reader is attached to now.
    ///
    /// A recovery replaces this, and the instance identifier changes while the
    /// name and the source identifier stay.
    pub fn current_info(&self) -> StreamInfo {
        let base = self.conn.info.lock().unwrap().clone();
        match self.conn.selection.lock().unwrap().as_ref() {
            Some(sel) => base.apply_selection(sel),
            None => base,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use labstream_wire::{ByteOrder, Codec, Format, TimestampDeducer, Value, DEDUCED_TIMESTAMP};

    fn stream(codec: &Codec, n: usize) -> (Vec<Sample>, Vec<u8>) {
        let mut bytes = Vec::new();
        let samples: Vec<Sample> = (0..n)
            .map(|k| Sample {
                timestamp: if k % 5 == 0 {
                    100.0 + k as f64
                } else {
                    DEDUCED_TIMESTAMP
                },
                values: vec![Value::F32(k as f32), Value::F32(-1.0), Value::F32(2.5)],
            })
            .collect();
        for s in &samples {
            codec.encode(s, &mut bytes).unwrap();
        }
        (samples, bytes)
    }

    /// Decode the bytes that arrive in reads of the given sizes.
    fn decode_in_reads(codec: &Codec, bytes: &[u8], cuts: &[usize]) -> Vec<Sample> {
        let mut carry = Vec::new();
        let mut deducer = TimestampDeducer::new(100.0);
        let mut out: Vec<PackedSample> = Vec::new();
        let mut from = 0;
        for &to in cuts.iter().chain(std::iter::once(&bytes.len())) {
            carry.extend_from_slice(&bytes[from..to]);
            decode_buffered(
                codec,
                &mut carry,
                &mut deducer,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                &mut Vec::new(),
                &mut out,
            )
            .unwrap();
            from = to;
        }
        assert!(carry.is_empty(), "no byte stays behind at the end");
        out.iter().map(PackedSample::to_sample).collect()
    }

    /// Decode in reads, with a `seq/1` counter. Give the samples and the
    /// counter at the end.
    fn decode_numbered(
        codec: &Codec,
        bytes: &[u8],
        cuts: &[usize],
    ) -> (Vec<Sample>, labstream_proto::seq::Counter) {
        let mut carry = Vec::new();
        let mut deducer = TimestampDeducer::new(100.0);
        let mut counter = labstream_proto::seq::Counter::new();
        let mut out: Vec<PackedSample> = Vec::new();
        let mut from = 0;
        for &to in cuts.iter().chain(std::iter::once(&bytes.len())) {
            carry.extend_from_slice(&bytes[from..to]);
            decode_buffered(
                codec,
                &mut carry,
                &mut deducer,
                Some(&mut counter),
                None,
                None,
                None,
                None,
                None,
                None,
                &mut Vec::new(),
                &mut out,
            )
            .unwrap();
            from = to;
        }
        assert!(carry.is_empty(), "no byte stays behind at the end");
        (out.iter().map(PackedSample::to_sample).collect(), counter)
    }

    #[test]
    fn a_sample_below_the_first_live_number_counts_as_resent() {
        use labstream_proto::seq::{write_record, Counter};
        let codec = Codec::new(Format::Float32, 3, ByteOrder::native());
        let (samples, _) = stream(&codec, 10);
        // The history gives 20..26, and the first live number is 27. A
        // record then shows a drop in the queue, from 27 to 29.
        let mut bytes = Vec::new();
        write_record(&mut bytes, 20);
        for s in &samples[..7] {
            codec.encode(s, &mut bytes).unwrap();
        }
        write_record(&mut bytes, 29);
        for s in &samples[7..] {
            codec.encode(s, &mut bytes).unwrap();
        }
        let mut carry = bytes;
        let mut deducer = TimestampDeducer::new(100.0);
        let mut counter = Counter::new();
        let mut resent = 0u64;
        let mut out = Vec::new();
        decode_buffered(
            &codec,
            &mut carry,
            &mut deducer,
            Some(&mut counter),
            Some((27, &mut resent)),
            None,
            None,
            None,
            None,
            None,
            &mut Vec::new(),
            &mut out,
        )
        .unwrap();
        assert_eq!(out.len(), 10);
        assert_eq!(resent, 7);
        assert_eq!(counter.lost(), 2);
    }

    #[test]
    fn a_numbered_stream_cut_at_any_byte_gives_the_same_samples_and_count() {
        use labstream_proto::seq::write_record;
        for order in [ByteOrder::Little, ByteOrder::Big] {
            let codec = Codec::new(Format::Float32, 3, order);
            let (samples, _) = stream(&codec, 12);
            // Numbers 40..45, then a gap of 3, then 48..54.
            let mut bytes = Vec::new();
            write_record(&mut bytes, 40);
            for s in &samples[..5] {
                codec.encode(s, &mut bytes).unwrap();
            }
            write_record(&mut bytes, 48);
            for s in &samples[5..] {
                codec.encode(s, &mut bytes).unwrap();
            }
            let (whole, c) = decode_numbered(&codec, &bytes, &[]);
            assert_eq!(whole.len(), 12);
            assert_eq!(c.lost(), 3);
            assert_eq!(c.expected(), Some(55));
            for cut in 1..bytes.len() {
                let (got, c) = decode_numbered(&codec, &bytes, &[cut]);
                assert_eq!(got, whole, "a cut at {cut}");
                assert_eq!(c.lost(), 3, "a cut at {cut}");
            }
        }
    }

    #[test]
    fn a_plain_stream_never_reads_a_record() {
        // Without `seq/1`, the byte 0xFE is not a record. Here it can only
        // stand inside a value, and the codec reads it as data.
        let codec = Codec::new(Format::Int8, 1, ByteOrder::native());
        let s = Sample {
            timestamp: 1.0,
            values: vec![Value::I8(-2)],
        };
        let mut bytes = Vec::new();
        codec.encode(&s, &mut bytes).unwrap();
        assert!(bytes.contains(&0xFE));
        assert_eq!(decode_in_reads(&codec, &bytes, &[]), vec![s]);
    }

    #[test]
    fn a_cut_at_any_byte_gives_the_same_samples() {
        let codec = Codec::new(Format::Float32, 3, ByteOrder::native());
        let (_, bytes) = stream(&codec, 40);
        let whole = decode_in_reads(&codec, &bytes, &[]);
        assert_eq!(whole.len(), 40);
        for cut in 1..bytes.len() {
            assert_eq!(
                decode_in_reads(&codec, &bytes, &[cut]),
                whole,
                "a cut at {cut}"
            );
        }
        // Many small reads, three bytes each.
        let cuts: Vec<usize> = (3..bytes.len()).step_by(3).collect();
        assert_eq!(decode_in_reads(&codec, &bytes, &cuts), whole);
    }

    #[test]
    fn the_deduced_timestamps_follow_the_rate() {
        let codec = Codec::new(Format::Float32, 3, ByteOrder::native());
        let (_, bytes) = stream(&codec, 6);
        let got = decode_in_reads(&codec, &bytes, &[]);
        assert_eq!(got[0].timestamp, 100.0);
        assert!((got[1].timestamp - 100.01).abs() < 1e-9);
        assert_eq!(got[5].timestamp, 105.0);
    }

    #[test]
    fn a_bad_tag_is_an_error_and_keeps_the_good_samples() {
        let codec = Codec::new(Format::Float32, 3, ByteOrder::native());
        let (_, mut bytes) = stream(&codec, 2);
        bytes.push(0xEE);
        let mut carry = bytes;
        let mut deducer = TimestampDeducer::new(100.0);
        let mut out = Vec::new();
        assert!(decode_buffered(
            &codec,
            &mut carry,
            &mut deducer,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            &mut Vec::new(),
            &mut out
        )
        .is_err());
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn decode_buffered_records_seq_gap_timestamps() {
        use crate::health::{GapKind, GapTracker};
        use labstream_proto::seq::{write_record, Counter};
        let codec = Codec::new(Format::Float32, 3, ByteOrder::native());
        let mut bytes = Vec::new();
        write_record(&mut bytes, 10);
        codec
            .encode(
                &Sample {
                    timestamp: 50.0,
                    values: vec![Value::F32(1.0), Value::F32(2.0), Value::F32(3.0)],
                },
                &mut bytes,
            )
            .unwrap();
        // Jump from 11 to 16 -> 5 lost samples.
        write_record(&mut bytes, 16);
        codec
            .encode(
                &Sample {
                    timestamp: 55.0,
                    values: vec![Value::F32(4.0), Value::F32(5.0), Value::F32(6.0)],
                },
                &mut bytes,
            )
            .unwrap();
        let mut carry = bytes;
        let mut deducer = TimestampDeducer::new(100.0);
        let mut counter = Counter::new();
        let gaps = Arc::new(Mutex::new(GapTracker::new()));
        let mut skips = Vec::new();
        let mut out = Vec::new();
        decode_buffered(
            &codec,
            &mut carry,
            &mut deducer,
            Some(&mut counter),
            None,
            None,
            Some(&gaps),
            None,
            None,
            None,
            &mut skips,
            &mut out,
        )
        .unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(counter.lost(), 5);
        assert_eq!(skips, vec![(1, 5)]);
        let recorded = gaps.lock().unwrap().snapshot(0.0);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].start, 50.0);
        assert_eq!(recorded[0].end, 55.0);
        assert_eq!(recorded[0].count, 5);
        assert_eq!(recorded[0].kind, GapKind::Lost);
    }

    #[test]
    fn a_kernel_timeout_is_a_lost_connection_on_unix() {
        use std::io::{Error, ErrorKind};
        assert!(read_timed_out(&Error::from(ErrorKind::WouldBlock)));
        assert_eq!(
            read_timed_out(&Error::from(ErrorKind::TimedOut)),
            cfg!(not(unix))
        );
        assert!(!read_timed_out(&Error::from(ErrorKind::ConnectionReset)));
    }

    #[test]
    fn a_query_socket_takes_the_multicast_ttl_of_the_configuration() {
        let leg = match Leg::open(false) {
            Ok(l) => l,
            Err(_) => {
                eprintln!("no local network; skipping");
                return;
            }
        };
        let want = config::get().multicast_ttl;
        for s in &leg.senders {
            assert_eq!(s.multicast_ttl_v4().unwrap(), want);
        }
    }

    #[test]
    fn gaps_apply_device_delay_and_clocksync_matching_samples() {
        let info = StreamInfo::new(
            "GapShiftTest",
            "EEG",
            1,
            labstream_wire::Format::Float32,
            100.0,
        );
        let outlet = crate::Outlet::new(info).expect("outlet");
        let mut inlet =
            Inlet::open_with_buffer(outlet.info(), Duration::from_secs(2), 2).expect("inlet");
        inlet.set_device_delay(0.050);
        inlet.set_postprocessing(flags::DEVICE_DELAY);
        assert!(outlet.wait_for_consumers(Duration::from_secs(2)));

        // Overflow a 2-sample inlet buffer to record a Dropped gap.
        for i in 0..8 {
            outlet.push(&Sample {
                timestamp: 100.0 + i as f64 * 0.01,
                values: vec![labstream_wire::Value::F32(i as f32)],
            });
        }
        std::thread::sleep(Duration::from_millis(60));
        let first = inlet
            .pull(Duration::from_secs(1))
            .expect("pull")
            .expect("sample");
        let gaps = inlet.take_gaps();
        assert!(!gaps.is_empty(), "expected drop gap");
        assert!(
            (gaps[0].end - first.timestamp).abs() < 1e-6,
            "gap end {} must match post-processed sample ts {}",
            gaps[0].end,
            first.timestamp
        );
    }
}
