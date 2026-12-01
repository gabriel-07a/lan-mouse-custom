//! Local network discovery.
//!
//! Three questions, three mechanisms:
//!
//! 1. *Which addresses are alive on my LAN?* — a UDP probe per host. A host
//!    without a listener answers with ICMP port-unreachable, which surfaces as
//!    `ECONNREFUSED`/`WSAECONNRESET` on the connected socket, so even a plain
//!    office printer shows up.
//! 2. *Which of them run this fork?* — the same probe carries a [`MAGIC`]
//!    datagram; a Lan Mouse instance answers with a [`BeaconReply`]. Peers on
//!    an upstream release simply stay silent and are listed as plain hosts.
//! 3. *Wired or wireless?* — resolved from the local interface that routes to
//!    the address. A peer that speaks the beacon reports its own link type,
//!    which then wins over our guess.

use std::{
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket},
    time::{Duration, Instant},
};

use lan_mouse_ipc::{DiscoveredDevice, LinkKind};
use tokio::{net::UdpSocket, time::timeout};
use tokio_util::sync::CancellationToken;

/// Datagram prefix of the discovery protocol. Keep it short and unlikely to
/// collide with anything else on the port.
pub const MAGIC: &[u8; 8] = b"LMDISC01";

/// UDP port used for discovery. The DTLS listener port must stay untouched:
/// probing it would make every peer show an authorization dialog.
pub const DEFAULT_DISCOVERY_PORT: u16 = 4245;

const PROBE_TIMEOUT: Duration = Duration::from_millis(400);
const MAX_HOSTS_PER_SUBNET: usize = 254;
const CONCURRENCY: usize = 64;

/// Datagram prefix of the unsolicited announcement a peer broadcasts when it
/// starts (and every few seconds while it runs).
pub const ANNOUNCE_MAGIC: &[u8; 8] = b"LMANNC01";

/// How often a running instance announces itself.
const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(10);

/// Minimum time between two beacon replies to the same source address.
///
/// The beacon is unauthenticated and answers an 8-byte probe with a
/// ~200-byte payload, so without a limit it is a UDP reflector. Replies are
/// also needed for discovery bursts (unicast sweep followed by a broadcast
/// probe), which are seconds apart, so 100 ms is not a functional limit.
const BEACON_REPLY_INTERVAL: Duration = Duration::from_millis(100);

/// Minimum time between two unsolicited announcements accepted from one
/// source address.
const ANNOUNCE_PER_SOURCE_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum number of announcements forwarded to the service per second.
///
/// Bounds the work and memory a spoofed-announcement flood can cause in the
/// service (every forwarded announcement triggers a device-table rebuild).
const ANNOUNCE_BUDGET_PER_SECOND: u32 = 20;

/// Maximum number of source addresses tracked by a [`SourceRateLimiter`].
const RATE_LIMIT_ENTRIES: usize = 256;

/// Per-source rate limiter with a bounded map.
///
/// Used to keep the unauthenticated discovery port from being turned into a
/// reflector/amplifier or a way to flood the service with fake devices.
#[derive(Debug)]
struct SourceRateLimiter<K = Ipv4Addr> {
    interval: Duration,
    seen: HashMap<K, Instant>,
}

impl<K: std::hash::Hash + Eq + Copy> SourceRateLimiter<K> {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            seen: HashMap::new(),
        }
    }

    fn allow(&mut self, source: K) -> bool {
        self.allow_at(source, Instant::now())
    }

    fn allow_at(&mut self, source: K, now: Instant) -> bool {
        if let Some(previous) = self.seen.get(&source) {
            if now.duration_since(*previous) < self.interval {
                return false;
            }
        } else if self.seen.len() >= RATE_LIMIT_ENTRIES {
            // Bounded memory: forget expired entries, and if the map is still
            // full fail closed instead of growing without bound.
            let cutoff = now.checked_sub(self.interval).unwrap_or(now);
            self.seen.retain(|_, previous| *previous > cutoff);
            if self.seen.len() >= RATE_LIMIT_ENTRIES {
                return false;
            }
        }
        self.seen.insert(source, now);
        true
    }
}

/// Simple per-second packet budget.
#[derive(Debug)]
struct PerSecondBudget {
    window_start: Instant,
    remaining: u32,
    per_second: u32,
}

impl PerSecondBudget {
    fn new(per_second: u32) -> Self {
        Self {
            window_start: Instant::now(),
            remaining: per_second,
            per_second,
        }
    }

    fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.remaining = self.per_second;
        }
        if self.remaining == 0 {
            false
        } else {
            self.remaining -= 1;
            true
        }
    }
}

/// Payload a discovering fork sends back.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BeaconReply {
    port: u16,
    link: LinkKind,
    hostname: String,
    version: String,
    /// certificate fingerprint, so the peer can be authorized in advance
    #[serde(default)]
    fingerprint: Option<String>,
    /// Cable announcements only: `Some(false)` while the sender's cable
    /// address may still change (see [`crate::wired::is_settled`]). The
    /// receiver then takes it as "a peer is on this cable", never as an
    /// address to dial. Absent (older builds, IPv4) means settled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cable_settled: Option<bool>,
}

/// A device that announced itself without being asked.
#[derive(Debug, Clone)]
pub struct Announced {
    pub ip: IpAddr,
    pub device: DiscoveredDevice,
}

/// A local IPv4 interface and the network it covers.
#[derive(Debug, Clone)]
pub struct LocalInterface {
    pub name: String,
    pub addr: Ipv4Addr,
    pub prefix: u8,
    pub link: LinkKind,
}

impl LocalInterface {
    /// Every usable host address of the interface, skipping the network and
    /// broadcast addresses and this machine itself.
    fn host_range(&self) -> Vec<Ipv4Addr> {
        let prefix = self.prefix.min(32);
        // Scanning a /16 would take minutes and mostly hit nothing; cap the
        // sweep at the /24 that contains this interface.
        let prefix = prefix.max(24);
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        let local = u32::from(self.addr);
        let network = local & mask;
        let broadcast = network | !mask;
        // Sweep the whole (at most /24) subnet, not just a window around the
        // local address: the old formula started at `local - 127`, which hid
        // every host below that on a /24 when the interface address' last
        // octet was >= 128.
        let start = network.saturating_add(1);
        let end = broadcast.saturating_sub(1);
        (start..=end)
            .filter(|ip| *ip != local)
            .map(Ipv4Addr::from)
            .take(MAX_HOSTS_PER_SUBNET)
            .collect()
    }
}

/// Link types of the local interfaces, plus the addresses that recently talked
/// to this machine.
pub fn local_interfaces() -> Vec<LocalInterface> {
    let mut interfaces = Vec::new();
    let Ok(addrs) = if_addrs::get_if_addrs() else {
        return interfaces;
    };
    for iface in addrs {
        let if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        if v4.ip.is_loopback() || is_virtual_interface(&iface.name) {
            continue;
        }
        let prefix = netmask_prefix(v4.netmask);
        interfaces.push(LocalInterface {
            name: iface.name.clone(),
            addr: v4.ip,
            prefix,
            link: link_kind_of(&iface.name),
        });
    }
    interfaces
}

/// Where the packet to `ip` would leave this machine.
pub fn link_kind_for_ip(ip: IpAddr) -> LinkKind {
    let IpAddr::V4(ip) = ip else {
        return LinkKind::Unknown;
    };
    for iface in local_interfaces() {
        if iface.prefix == 0 {
            continue;
        }
        let mask = u32::MAX << (32 - iface.prefix.min(32));
        if (u32::from(ip) & mask) == (u32::from(iface.addr) & mask) {
            return iface.link;
        }
    }
    LinkKind::Unknown
}

/// Bridges, tunnels and container networks are not "the local network": every
/// container answers the liveness probe, which would bury the real devices.
pub(crate) fn is_virtual_interface(name: &str) -> bool {
    const VIRTUAL_PREFIXES: &[&str] = &[
        "docker",
        "br-",
        "veth",
        "virbr",
        "vmnet",
        "lxc",
        "podman",
        "cni",
        "flannel",
        "kube",
        "tun",
        "tap",
        "wg",
        "tailscale",
        "zt",
        "ztun",
        "ppp",
        "ip6tnl",
        "sit",
        "dummy",
    ];
    let lower = name.to_lowercase();
    VIRTUAL_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

pub(crate) fn link_kind_of(name: &str) -> LinkKind {
    let lower = name.to_lowercase();
    if lower.starts_with("wl")
        || lower.contains("wi-fi")
        || lower.contains("wifi")
        || lower.contains("wireless")
        || lower.contains("wlan")
    {
        return LinkKind::Wireless;
    }
    #[cfg(target_os = "linux")]
    {
        // The kernel exposes a `wireless` directory for every wireless device.
        if std::path::Path::new(&format!("/sys/class/net/{name}/wireless")).exists() {
            return LinkKind::Wireless;
        }
    }
    if lower.starts_with("en")
        || lower.starts_with("eth")
        || lower.contains("ethernet")
        || lower.starts_with("em")
    {
        return LinkKind::Wired;
    }
    LinkKind::Unknown
}

fn netmask_prefix(netmask: Ipv4Addr) -> u8 {
    u32::from(netmask).count_ones() as u8
}

/// IPv4 addresses with a resolved entry in a `/proc/net/arp` table.
///
/// The subnet sweep itself makes the kernel create an *incomplete* entry
/// (flags `0x0`, MAC `00:00:00:00:00:00`) for every address it probes. Those
/// are questions nobody answered, not hosts: listing them showed every
/// address of the subnet as a device. Only entries with the `ATF_COM` flag
/// (`0x2`, address resolved) count.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn resolved_arp_hosts(table: &str) -> HashSet<Ipv4Addr> {
    const ATF_COM: u32 = 0x2;
    let mut hosts = HashSet::new();
    for line in table.lines().skip(1) {
        let mut fields = line.split_whitespace();
        let (Some(ip), _hw_type, Some(flags)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Ok(ip) = ip.parse::<Ipv4Addr>() else {
            continue;
        };
        let resolved = u32::from_str_radix(flags.trim_start_matches("0x"), 16)
            .is_ok_and(|flags| flags & ATF_COM != 0);
        if resolved && !ip.is_loopback() {
            hosts.insert(ip);
        }
    }
    hosts
}

/// IPv4 addresses this machine recently exchanged packets with.
#[cfg(target_os = "linux")]
fn arp_hosts() -> HashSet<Ipv4Addr> {
    std::fs::read_to_string("/proc/net/arp")
        .map(|table| resolved_arp_hosts(&table))
        .unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn arp_hosts() -> HashSet<Ipv4Addr> {
    HashSet::new()
}

/// What a single probe learned.
enum HostProbe {
    /// The host answered the beacon: it runs this fork.
    LanMouse(BeaconReply),
    /// The host exists but nothing answers on the discovery port.
    HostOnly,
}

/// Scan every local subnet for hosts and for Lan Mouse instances.
pub async fn scan(discovery_port: u16) -> Vec<DiscoveredDevice> {
    let interfaces = local_interfaces();
    // The broadcast probe is answered by this machine as well; never list
    // ourselves as a remote device.
    let own_addresses: HashSet<Ipv4Addr> = interfaces.iter().map(|i| i.addr).collect();
    let mut results: Vec<DiscoveredDevice> = Vec::new();
    let mut seen: HashSet<Ipv4Addr> = HashSet::new();

    for iface in &interfaces {
        log::debug!(
            "scanning {} ({}/{}) over {}",
            iface.name,
            iface.addr,
            iface.prefix,
            iface.link
        );
        let hosts = iface.host_range();
        for chunk in hosts.chunks(CONCURRENCY) {
            let probes = chunk
                .iter()
                .map(|ip| probe_host(*ip, discovery_port))
                .collect::<Vec<_>>();
            for (ip, outcome) in chunk.iter().zip(futures::future::join_all(probes).await) {
                if own_addresses.contains(ip) {
                    continue;
                }
                let Some(outcome) = outcome else { continue };
                seen.insert(*ip);
                results.push(device_from_probe(*ip, outcome));
            }
        }
    }

    // Test/advanced hook: allow probing explicitly listed hosts (e.g. a
    // loopback alias in CI where the normal subnet sweep cannot reach the
    // second instance). No effect unless the variable is set.
    if let Ok(extra) = std::env::var("LAN_MOUSE_DISCOVERY_EXTRA_HOSTS") {
        for raw in extra.split(',') {
            let Ok(ip) = raw.trim().parse::<Ipv4Addr>() else {
                continue;
            };
            if own_addresses.contains(&ip) || !seen.insert(ip) {
                continue;
            }
            let Some(outcome) = probe_host(ip, discovery_port).await else {
                continue;
            };
            results.push(device_from_probe(ip, outcome));
        }
    }

    // Broadcast catches hosts whose firewall drops the ICMP error we rely on.
    broadcast_probe(discovery_port, &mut results, &mut seen, &own_addresses).await;

    // Hosts we already exchanged traffic with are worth listing even if the
    // sweep missed them (sleeping laptop, firewall).
    for ip in arp_hosts() {
        if own_addresses.contains(&ip) {
            continue;
        }
        if seen.insert(ip) {
            results.push(DiscoveredDevice {
                ip: IpAddr::V4(ip),
                hostname: None,
                port: None,
                version: None,
                link: link_kind_for_ip(IpAddr::V4(ip)),
                lan_mouse: false,
                configured: false,
                fingerprint: None,
                fingerprint_verified: false,
                last_seen: None,
            });
        }
    }

    results.sort_by_key(|device| match device.ip {
        IpAddr::V4(ip) => u32::from(ip),
        IpAddr::V6(ip) => ip.segments().iter().map(|s| *s as u32).sum(),
    });
    results
}

fn device_from_probe(ip: Ipv4Addr, outcome: HostProbe) -> DiscoveredDevice {
    match outcome {
        HostProbe::LanMouse(reply) => DiscoveredDevice {
            ip: IpAddr::V4(ip),
            hostname: Some(reply.hostname),
            port: Some(reply.port),
            version: Some(reply.version),
            // The peer knows its own medium; trust it over our guess.
            link: reply.link,
            lan_mouse: true,
            configured: false,
            fingerprint: reply.fingerprint,
            fingerprint_verified: false,
            last_seen: None,
        },
        HostProbe::HostOnly => DiscoveredDevice {
            ip: IpAddr::V4(ip),
            hostname: None,
            port: None,
            version: None,
            link: link_kind_for_ip(IpAddr::V4(ip)),
            lan_mouse: false,
            configured: false,
            fingerprint: None,
            fingerprint_verified: false,
            last_seen: None,
        },
    }
}

/// Probe one host the way the network scan does and describe it as the
/// Network page lists it (`None` when nothing answered).
// only the (Unix-only) desk simulator calls it outside `scan`
#[cfg_attr(not(all(test, unix)), allow(dead_code))]
pub(crate) async fn probe(ip: Ipv4Addr, discovery_port: u16) -> Option<DiscoveredDevice> {
    probe_host(ip, discovery_port)
        .await
        .map(|outcome| device_from_probe(ip, outcome))
}

async fn probe_host(ip: Ipv4Addr, discovery_port: u16) -> Option<HostProbe> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    sock.connect((ip, discovery_port)).await.ok()?;
    match sock.send(MAGIC).await {
        Ok(_) => {}
        // Windows surfaces an ICMP port-unreachable as an error on the send
        // itself; a refused port still proves that the host is up.
        Err(e) if is_unreachable(&e) => return Some(HostProbe::HostOnly),
        Err(_) => return None,
    }

    let mut buf = [0u8; 1024];
    match timeout(PROBE_TIMEOUT, sock.recv(&mut buf)).await {
        Ok(Ok(n)) => parse_reply(&buf[..n]),
        // ICMP port unreachable: the host is up, no Lan Mouse there.
        Ok(Err(e)) if is_unreachable(&e) => Some(HostProbe::HostOnly),
        _ => None,
    }
}

async fn broadcast_probe(
    discovery_port: u16,
    results: &mut Vec<DiscoveredDevice>,
    seen: &mut HashSet<Ipv4Addr>,
    own_addresses: &HashSet<Ipv4Addr>,
) {
    let Ok(sock) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
        return;
    };
    if sock.set_broadcast(true).is_err() {
        return;
    }
    for target in broadcast_targets() {
        if sock.send_to(MAGIC, (target, discovery_port)).await.is_err() {
            continue;
        }
    }

    let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
    let mut buf = [0u8; 1024];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match timeout(remaining, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) => {
                let SocketAddr::V4(from) = from else { continue };
                let ip = *from.ip();
                if own_addresses.contains(&ip) {
                    continue;
                }
                seen.insert(ip);
                if let Some(device) = parse_reply(&buf[..n]).map(|o| device_from_probe(ip, o)) {
                    results.retain(|existing| existing.ip != IpAddr::V4(ip));
                    results.push(device);
                }
            }
            _ => break,
        }
    }
}

fn parse_reply(buf: &[u8]) -> Option<HostProbe> {
    let payload = buf.strip_prefix(MAGIC.as_slice())?;
    let reply: BeaconReply = serde_json::from_slice(payload).ok()?;
    Some(HostProbe::LanMouse(reply))
}

/// Parse an unsolicited announcement.
fn parse_announce(buf: &[u8]) -> Option<BeaconReply> {
    let payload = buf.strip_prefix(ANNOUNCE_MAGIC.as_slice())?;
    serde_json::from_slice(payload).ok()
}

fn is_unreachable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

/// Answer discovery probes so other machines can find this one.
///
/// Runs for the whole lifetime of the service. A bind failure (another
/// instance, a sandbox) is not fatal: the machine is simply not discoverable.
///
/// `announce_on_network = false` only answers probes and never broadcasts on the network
/// (an isolated test service must not announce itself on the real LAN).
pub async fn beacon_task(
    port: u16,
    discovery_port: u16,
    cancel: CancellationToken,
    fingerprint: String,
    announce_tx: local_channel::mpsc::Sender<Announced>,
    announce_on_network: bool,
) {
    let sock = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, discovery_port)).await {
        Ok(sock) => sock,
        Err(e) => {
            log::warn!("network discovery disabled (bind {discovery_port}/udp failed: {e})");
            return;
        }
    };
    let _ = sock.set_broadcast(true);
    log::info!("network discovery listening on udp/{discovery_port}");

    let reply = BeaconReply {
        port,
        link: primary_link_kind(),
        hostname: hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".to_string()),
        version: env!("CARGO_PKG_VERSION").to_string(),
        fingerprint: Some(fingerprint),
        cable_settled: None,
    };
    let payload = match encode(MAGIC, &reply) {
        Ok(payload) => payload,
        Err(e) => {
            log::warn!("could not encode the discovery reply: {e}");
            return;
        }
    };
    let announce = match encode(ANNOUNCE_MAGIC, &reply) {
        Ok(payload) => payload,
        Err(e) => {
            log::warn!("could not encode the discovery announcement: {e}");
            return;
        }
    };

    let mut own_addresses: HashSet<Ipv4Addr> =
        local_interfaces().into_iter().map(|i| i.addr).collect();
    let mut announce_interval = tokio::time::interval(ANNOUNCE_INTERVAL);
    // Announce immediately: a peer that is already running should learn about
    // this machine without waiting for the next scan.
    announce_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // The discovery port is unauthenticated: bound how often one source can
    // make us answer (reflection) and how many announcements reach the
    // service (fake-device flood), see docs/qa/protocol.md DISC-02.
    let mut reply_limiter = SourceRateLimiter::new(BEACON_REPLY_INTERVAL);
    let mut announce_limiter = SourceRateLimiter::new(ANNOUNCE_PER_SOURCE_INTERVAL);
    let mut announce_budget = PerSecondBudget::new(ANNOUNCE_BUDGET_PER_SECOND);

    let mut buf = [0u8; 1024];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = announce_interval.tick(), if announce_on_network => {
                // DHCP/roaming can change our addresses at runtime; refresh
                // the self-detection set so our own announcements are never
                // listed as a remote device.
                own_addresses = local_interfaces().into_iter().map(|i| i.addr).collect();
                for target in broadcast_targets() {
                    if let Err(e) = sock.send_to(&announce, (target, discovery_port)).await {
                        log::debug!("could not announce to {target}: {e}");
                    }
                }
            }
            received = sock.recv_from(&mut buf) => {
                let (n, from) = match received {
                    Ok(pair) => pair,
                    Err(e) => {
                        // A persistent socket error (on Windows an ICMP
                        // port-unreachable surfaces as WSAECONNRESET) must not
                        // turn this loop into a busy spin.
                        log::debug!("discovery receive error: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let packet = &buf[..n];
                if packet.starts_with(MAGIC.as_slice()) {
                    let IpAddr::V4(source) = from.ip() else { continue };
                    if !reply_limiter.allow(source) {
                        log::trace!("rate limiting discovery reply to {source}");
                        continue;
                    }
                    let reply = with_link_for(&payload, from.ip());
                    if let Err(e) = sock.send_to(&reply, from).await {
                        log::debug!("could not answer discovery probe from {from}: {e}");
                    }
                } else if let Some(reply) = parse_announce(packet) {
                    let IpAddr::V4(ip) = from.ip() else { continue };
                    if own_addresses.contains(&ip) {
                        continue;
                    }
                    if !announce_limiter.allow(ip) || !announce_budget.allow() {
                        log::trace!("rate limiting announcement from {ip}");
                        continue;
                    }
                    let device = device_from_probe(ip, HostProbe::LanMouse(reply));
                    let _ = announce_tx.send(Announced {
                        ip: IpAddr::V4(ip),
                        device,
                    });
                }
            }
        }
    }
}

/// A Lan Mouse peer heard on a cable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WiredSeen {
    /// certificate fingerprint the peer announced (verified on the handshake)
    pub fingerprint: String,
    /// the peer's dialable cable address: link-local, scoped, DTLS port
    pub addr: SocketAddr,
    /// local interface the announcement arrived on
    pub interface: String,
    /// whether that interface's addresses are final; an unsettled cable is
    /// only a hint for the network manager, never a transport path
    pub settled: bool,
}

/// What the cable discovery task reports to the service.
#[derive(Debug, Clone)]
pub enum WiredEvent {
    /// A peer announced itself on a cable.
    Seen(WiredSeen),
    /// The set of wired links changed (cable plugged/unplugged, address
    /// added/removed). Carries the current links.
    Links(Vec<crate::wired::WiredLink>),
}

/// How often the wired links are re-read. A plugged cable is noticed (and
/// announced on) within this time.
const WIRED_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// Bind the IPv6-only discovery socket used on cables.
///
/// IPv6-only, so it shares the discovery port with the IPv4 beacon socket on
/// Linux too (where a dual-stack `[::]` bind would collide with `0.0.0.0`).
fn bind_wired_socket(discovery_port: u16) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(true)?;
    // Our own announcements must not come back as a "peer".
    socket.set_multicast_loop_v6(false)?;
    socket.set_nonblocking(true)?;
    let bind = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, discovery_port));
    socket.bind(&bind.into())?;
    UdpSocket::from_std(socket.into())
}

/// Announce this machine on every cable and report peers heard there.
///
/// Uses a link-local multicast group ([`crate::wired::WIRED_GROUP`]) joined
/// on each wired interface, so it works on a direct PC-to-PC cable where no
/// IPv4 address exists. Announcements carry the same payload as the IPv4
/// announcement; the fingerprint is only a hint, the DTLS handshake pins it.
///
/// Production only: it sends on the real network.
pub async fn wired_beacon_task(
    port: u16,
    discovery_port: u16,
    cancel: CancellationToken,
    fingerprint: String,
    tx: local_channel::mpsc::Sender<WiredEvent>,
) {
    let sock = match bind_wired_socket(discovery_port) {
        Ok(sock) => sock,
        Err(e) => {
            log::warn!("cable discovery disabled (bind [::]:{discovery_port}/udp failed: {e})");
            return;
        }
    };
    log::info!("cable discovery listening on [::]:{discovery_port}/udp");

    let reply = BeaconReply {
        port,
        link: LinkKind::Wired,
        hostname: hostname::get()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "unknown".to_string()),
        version: env!("CARGO_PKG_VERSION").to_string(),
        fingerprint: Some(fingerprint.clone()),
        cable_settled: None,
    };
    let unsettled_reply = BeaconReply {
        cable_settled: Some(false),
        ..reply.clone()
    };
    let (announce, announce_unsettled) = match (
        encode(ANNOUNCE_MAGIC, &reply),
        encode(ANNOUNCE_MAGIC, &unsettled_reply),
    ) {
        (Ok(settled), Ok(unsettled)) => (settled, unsettled),
        (Err(e), _) | (_, Err(e)) => {
            log::warn!("could not encode the cable announcement: {e}");
            return;
        }
    };
    // An unsettled cable is still announced, as a hint: two Linux machines
    // whose cables both wait for DHCP would otherwise never hear each other
    // and never take the cable over.
    let payload_for = |settled: bool| {
        if settled {
            announce.as_slice()
        } else {
            announce_unsettled.as_slice()
        }
    };

    let group = crate::wired::WIRED_GROUP;
    let mut links: Vec<crate::wired::WiredLink> = Vec::new();
    let mut joined: HashSet<u32> = HashSet::new();
    let mut last_announce: HashMap<u32, Instant> = HashMap::new();
    let mut limiter: SourceRateLimiter<IpAddr> =
        SourceRateLimiter::new(ANNOUNCE_PER_SOURCE_INTERVAL);
    let mut budget = PerSecondBudget::new(ANNOUNCE_BUDGET_PER_SECOND);
    let mut refresh = tokio::time::interval(WIRED_REFRESH_INTERVAL);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut buf = [0u8; 1024];

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = refresh.tick() => {
                let current = crate::wired::wired_links();
                if current != links {
                    log::info!(
                        "wired links: {}",
                        if current.is_empty() {
                            "none".to_string()
                        } else {
                            current
                                .iter()
                                .map(|l| {
                                    format!(
                                        "{} ({}%{}{})",
                                        l.name,
                                        l.addr,
                                        l.index,
                                        if l.settled { "" } else { ", waiting for the network manager" }
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        }
                    );
                    links = current;
                    let _ = tx.send(WiredEvent::Links(links.clone()));
                }
                let scopes = crate::wired::wired_scopes(&links);
                joined.retain(|index| {
                    if scopes.contains(index) {
                        return true;
                    }
                    let _ = sock.leave_multicast_v6(&group, *index);
                    false
                });
                last_announce.retain(|index, _| scopes.contains(index));
                for link in &links {
                    if !joined.contains(&link.index) {
                        match sock.join_multicast_v6(&group, link.index) {
                            Ok(()) => {
                                joined.insert(link.index);
                            }
                            Err(e) => {
                                log::debug!("cable discovery: join on {} failed: {e}", link.name);
                                continue;
                            }
                        }
                    }
                    let due = last_announce
                        .get(&link.index)
                        .is_none_or(|at| at.elapsed() >= crate::wired::WIRED_ANNOUNCE_INTERVAL);
                    if due {
                        let target = SocketAddr::V6(std::net::SocketAddrV6::new(
                            group,
                            discovery_port,
                            0,
                            link.index,
                        ));
                        if let Err(e) = sock.send_to(payload_for(link.settled), target).await {
                            log::debug!("could not announce on {}: {e}", link.name);
                        }
                        last_announce.insert(link.index, Instant::now());
                    }
                }
            }
            received = sock.recv_from(&mut buf) => {
                let (n, from) = match received {
                    Ok(pair) => pair,
                    Err(e) => {
                        log::debug!("cable discovery receive error: {e}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Some(seen) = wired_seen_from(&buf[..n], from, &links, &fingerprint) else {
                    continue;
                };
                if !limiter.allow(from.ip()) || !budget.allow() {
                    log::trace!("rate limiting cable announcement from {from}");
                    continue;
                }
                // Answer a peer we have not announced to recently right away,
                // so both sides learn the cable within one round trip instead
                // of waiting for the next interval.
                if let SocketAddr::V6(v6) = from {
                    let fresh = last_announce
                        .get(&v6.scope_id())
                        .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
                    if fresh {
                        let target = SocketAddr::V6(std::net::SocketAddrV6::new(
                            group,
                            discovery_port,
                            0,
                            v6.scope_id(),
                        ));
                        let local_settled = links
                            .iter()
                            .any(|link| link.index == v6.scope_id() && link.settled);
                        let _ = sock.send_to(payload_for(local_settled), target).await;
                        last_announce.insert(v6.scope_id(), Instant::now());
                    }
                }
                let _ = tx.send(WiredEvent::Seen(seen));
            }
        }
    }
}

/// Validate one datagram received on the cable socket.
///
/// Only announcements from a link-local address on one of our wired links,
/// not from this machine, carrying a fingerprint other than ours, count.
fn wired_seen_from(
    packet: &[u8],
    from: SocketAddr,
    links: &[crate::wired::WiredLink],
    own_fingerprint: &str,
) -> Option<WiredSeen> {
    let SocketAddr::V6(from) = from else {
        return None;
    };
    if !crate::wired::is_link_local_v6(from.ip()) {
        return None;
    }
    let link = links.iter().find(|link| link.index == from.scope_id())?;
    if crate::wired::is_own_wired_ip(links, IpAddr::V6(*from.ip())) {
        return None;
    }
    let reply = parse_announce(packet)?;
    let fingerprint = reply.fingerprint.filter(|f| !f.is_empty())?;
    if fingerprint == own_fingerprint || reply.port == 0 {
        return None;
    }
    Some(WiredSeen {
        fingerprint,
        addr: SocketAddr::V6(std::net::SocketAddrV6::new(
            *from.ip(),
            reply.port,
            0,
            from.scope_id(),
        )),
        interface: link.name.clone(),
        // Usable as a path only when neither side's address may change.
        settled: link.settled && reply.cable_settled != Some(false),
    })
}

fn encode(prefix: &[u8; 8], reply: &BeaconReply) -> Result<Vec<u8>, serde_json::Error> {
    let json = serde_json::to_vec(reply)?;
    let mut payload = prefix.to_vec();
    payload.extend_from_slice(&json);
    Ok(payload)
}

/// Broadcast addresses of the local subnets plus the limited broadcast.
fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut targets = vec![Ipv4Addr::BROADCAST];
    for iface in local_interfaces() {
        let prefix = iface.prefix.clamp(24, 32);
        let mask = u32::MAX << (32 - prefix);
        targets.push(Ipv4Addr::from((u32::from(iface.addr) & mask) | !mask));
    }
    targets.sort();
    targets.dedup();
    targets
}

/// Re-encode the reply with the link type of the interface that reaches the
/// prober, so the answer describes *their* path rather than our default route.
fn with_link_for(payload: &[u8], peer: IpAddr) -> Vec<u8> {
    let Some(json) = payload.strip_prefix(MAGIC.as_slice()) else {
        return payload.to_vec();
    };
    let Ok(mut reply) = serde_json::from_slice::<BeaconReply>(json) else {
        return payload.to_vec();
    };
    let link = link_kind_for_ip(peer);
    if link != LinkKind::Unknown {
        reply.link = link;
    }
    match serde_json::to_vec(&reply) {
        Ok(json) => {
            let mut out = MAGIC.to_vec();
            out.extend_from_slice(&json);
            out
        }
        Err(_) => payload.to_vec(),
    }
}

fn primary_link_kind() -> LinkKind {
    local_interfaces()
        .into_iter()
        .map(|iface| iface.link)
        .find(|link| *link != LinkKind::Unknown)
        .unwrap_or(LinkKind::Unknown)
}

/// Explicitly test whether a host speaks Lan Mouse.
///
/// This performs a real DTLS handshake, so a fork peer may show an
/// authorization dialog — it is only ever run on user request.
pub async fn probe_lan_mouse(
    addr: SocketAddr,
    cert: webrtc_dtls::crypto::Certificate,
    wait: Duration,
) -> bool {
    use webrtc_dtls::{
        config::{Config, ExtendedMasterSecretType},
        conn::DTLSConn,
    };

    let bind = if addr.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0))
    };
    let Ok(udp) = StdUdpSocket::bind(bind) else {
        return false;
    };
    let _ = udp.set_nonblocking(true);
    let Ok(udp_tokio) = UdpSocket::from_std(udp) else {
        return false;
    };
    if udp_tokio.connect(addr).await.is_err() {
        return false;
    }
    let config = Config {
        certificates: vec![cert],
        server_name: "ignored".to_owned(),
        insecure_skip_verify: true,
        extended_master_secret: ExtendedMasterSecretType::Require,
        ..Default::default()
    };
    // Any DTLS answer (including an authentication alert) proves that a
    // Lan Mouse listener owns the port; silence means nothing is there.
    match timeout(
        wait,
        DTLSConn::new(std::sync::Arc::new(udp_tokio), config, true, None),
    )
    .await
    {
        Ok(Ok(_)) => true,
        Ok(Err(_)) => true,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cable_link() -> crate::wired::WiredLink {
        crate::wired::WiredLink {
            name: "enp3s0".into(),
            index: 3,
            addr: "fe80::1".parse().expect("v6"),
            settled: true,
        }
    }

    fn cable_announce(fingerprint: Option<&str>, port: u16) -> Vec<u8> {
        encode(
            ANNOUNCE_MAGIC,
            &BeaconReply {
                port,
                link: LinkKind::Wired,
                hostname: "peer".into(),
                version: "0".into(),
                fingerprint: fingerprint.map(str::to_owned),
                cable_settled: None,
            },
        )
        .expect("encode")
    }

    fn from(ip: &str, scope: u32) -> SocketAddr {
        SocketAddr::V6(std::net::SocketAddrV6::new(
            ip.parse().expect("v6"),
            4245,
            0,
            scope,
        ))
    }

    #[test]
    fn a_cable_announcement_yields_the_dialable_scoped_address() {
        let seen = wired_seen_from(
            &cable_announce(Some("aa:bb"), 4242),
            from("fe80::2", 3),
            &[cable_link()],
            "own",
        )
        .expect("accepted");
        assert_eq!(seen.fingerprint, "aa:bb");
        assert_eq!(seen.interface, "enp3s0");
        assert!(seen.settled);
        // The DTLS port from the payload, not the discovery source port.
        assert_eq!(
            seen.addr,
            SocketAddr::V6(std::net::SocketAddrV6::new(
                "fe80::2".parse().unwrap(),
                4242,
                0,
                3
            ))
        );
    }

    #[test]
    fn a_peer_on_an_unsettled_cable_is_reported_as_unsettled() {
        let mut link = cable_link();
        link.settled = false;
        let seen = wired_seen_from(
            &cable_announce(Some("aa:bb"), 4242),
            from("fe80::2", 3),
            &[link],
            "own",
        )
        .expect("still reported, for the network manager");
        assert!(!seen.settled);
    }

    #[test]
    fn a_peer_whose_own_cable_is_unsettled_is_only_a_hint() {
        let mut reply: BeaconReply = serde_json::from_slice(
            cable_announce(Some("aa:bb"), 4242)
                .strip_prefix(ANNOUNCE_MAGIC.as_slice())
                .unwrap(),
        )
        .unwrap();
        reply.cable_settled = Some(false);
        let packet = encode(ANNOUNCE_MAGIC, &reply).unwrap();
        let seen = wired_seen_from(&packet, from("fe80::2", 3), &[cable_link()], "own")
            .expect("reported, so the network manager can take the cable over");
        assert!(!seen.settled, "its address may still change: never dial it");
    }

    #[test]
    fn the_cable_flag_is_optional_on_the_wire() {
        // Older builds and IPv4 announcements omit it: settled.
        let legacy =
            br#"{"port":4242,"link":"Wired","hostname":"h","version":"0","fingerprint":"aa"}"#;
        let reply: BeaconReply = serde_json::from_slice(legacy).unwrap();
        assert_eq!(reply.cable_settled, None);
        // A settled announcement does not carry the field at all.
        let json = serde_json::to_string(&beacon(Some("aa"))).unwrap();
        assert!(!json.contains("cable_settled"));
    }

    #[test]
    fn cable_announcements_off_the_cable_or_from_ourselves_are_ignored() {
        let links = [cable_link()];
        let packet = cable_announce(Some("aa:bb"), 4242);
        // another interface (e.g. Wi-Fi link-local)
        assert!(wired_seen_from(&packet, from("fe80::2", 9), &links, "own").is_none());
        // not link-local
        assert!(wired_seen_from(&packet, from("2001:db8::2", 3), &links, "own").is_none());
        // IPv4 source
        assert!(
            wired_seen_from(&packet, "10.0.0.2:4245".parse().unwrap(), &links, "own").is_none()
        );
        // our own address or our own fingerprint
        assert!(wired_seen_from(&packet, from("fe80::1", 3), &links, "own").is_none());
        assert!(wired_seen_from(&packet, from("fe80::2", 3), &links, "aa:bb").is_none());
    }

    #[test]
    fn cable_announcements_need_a_fingerprint_and_a_port() {
        let links = [cable_link()];
        let source = from("fe80::2", 3);
        assert!(wired_seen_from(&cable_announce(None, 4242), source, &links, "own").is_none());
        assert!(wired_seen_from(&cable_announce(Some(""), 4242), source, &links, "own").is_none());
        assert!(wired_seen_from(&cable_announce(Some("aa"), 0), source, &links, "own").is_none());
        assert!(wired_seen_from(b"LMDISC01{}", source, &links, "own").is_none());
    }

    /// "Test this host" on a machine where nothing listens must say no: the
    /// closed port answers with ICMP port-unreachable, which is not a DTLS
    /// listener.
    #[tokio::test(flavor = "current_thread")]
    async fn a_closed_port_is_not_reported_as_lan_mouse() {
        let closed = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind");
        let addr = closed.local_addr().expect("addr");
        drop(closed);
        let cert = webrtc_dtls::crypto::Certificate::generate_self_signed(vec!["test".to_owned()])
            .expect("cert");
        assert!(!probe_lan_mouse(addr, cert, Duration::from_secs(2)).await);
    }

    #[test]
    fn unanswered_arp_entries_are_not_hosts() {
        // Real shape of /proc/net/arp right after a subnet sweep.
        let table = "\
IP address       HW type     Flags       HW address            Mask     Device
192.168.166.1    0x1         0x2         64:d1:54:82:41:14     *        wlp128s20f3
192.168.166.88   0x1         0x0         00:00:00:00:00:00     *        wlp128s20f3
192.168.166.166  0x1         0x2         90:cc:df:42:34:f7     *        wlp128s20f3
192.168.166.204  0x1         0x0         00:00:00:00:00:00     *        wlp128s20f3
192.168.166.9    0x1         0x6         00:11:22:33:44:55     *        wlp128s20f3
garbage line
";
        let hosts = resolved_arp_hosts(table);
        let expected: HashSet<Ipv4Addr> = [
            Ipv4Addr::new(192, 168, 166, 1),
            Ipv4Addr::new(192, 168, 166, 166),
            // permanent entry (ATF_COM | ATF_PERM) is resolved too
            Ipv4Addr::new(192, 168, 166, 9),
        ]
        .into_iter()
        .collect();
        assert_eq!(hosts, expected);
    }

    #[test]
    fn netmask_prefix_is_counted() {
        assert_eq!(netmask_prefix(Ipv4Addr::new(255, 255, 255, 0)), 24);
        assert_eq!(netmask_prefix(Ipv4Addr::new(255, 255, 0, 0)), 16);
        assert_eq!(netmask_prefix(Ipv4Addr::new(255, 255, 255, 255)), 32);
    }

    #[test]
    fn host_range_skips_network_broadcast_and_self() {
        let iface = LocalInterface {
            name: "test0".into(),
            addr: Ipv4Addr::new(192, 168, 1, 10),
            prefix: 24,
            link: LinkKind::Wired,
        };
        let hosts = iface.host_range();
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 1)));
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 254)));
        assert!(!hosts.contains(&Ipv4Addr::new(192, 168, 1, 0)));
        assert!(!hosts.contains(&Ipv4Addr::new(192, 168, 1, 255)));
        assert!(!hosts.contains(&Ipv4Addr::new(192, 168, 1, 10)));
    }

    #[test]
    fn wide_subnets_are_capped_to_a_slash_24() {
        let iface = LocalInterface {
            name: "test0".into(),
            addr: Ipv4Addr::new(10, 1, 2, 3),
            prefix: 8,
            link: LinkKind::Wired,
        };
        let hosts = iface.host_range();
        assert!(hosts.len() <= MAX_HOSTS_PER_SUBNET);
        assert!(hosts.iter().all(|ip| ip.octets()[..3] == [10, 1, 2]));
    }

    #[test]
    fn container_and_tunnel_interfaces_are_skipped() {
        assert!(is_virtual_interface("docker0"));
        assert!(is_virtual_interface("br-01464aea7f67"));
        assert!(is_virtual_interface("veth3f2a"));
        assert!(is_virtual_interface("tailscale0"));
        assert!(!is_virtual_interface("wlp128s20f3"));
        assert!(!is_virtual_interface("enp130s0"));
    }

    #[test]
    fn link_kind_recognizes_common_names() {
        assert_eq!(link_kind_of("wlp2s0"), LinkKind::Wireless);
        assert_eq!(link_kind_of("Wi-Fi"), LinkKind::Wireless);
        assert_eq!(link_kind_of("enp3s0"), LinkKind::Wired);
        assert_eq!(link_kind_of("Ethernet"), LinkKind::Wired);
    }

    #[test]
    fn host_range_covers_the_whole_subnet_when_the_host_is_high_in_it() {
        // Regression: the sweep used to start at `local - 127`, so a host at
        // 192.168.1.200 never probed 192.168.1.1 ..= 192.168.1.72.
        let iface = LocalInterface {
            name: "test0".into(),
            addr: Ipv4Addr::new(192, 168, 1, 200),
            prefix: 24,
            link: LinkKind::Wired,
        };
        let hosts = iface.host_range();
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 1)));
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 72)));
        assert!(hosts.contains(&Ipv4Addr::new(192, 168, 1, 254)));
        assert_eq!(
            hosts.len(),
            253,
            "a /24 has 254 host addresses minus this machine"
        );
    }

    #[test]
    fn source_rate_limiter_allows_one_reply_per_interval() {
        let mut limiter = SourceRateLimiter::new(Duration::from_millis(100));
        let source = Ipv4Addr::new(192, 168, 1, 5);
        let now = Instant::now();
        assert!(limiter.allow_at(source, now));
        assert!(!limiter.allow_at(source, now + Duration::from_millis(50)));
        assert!(limiter.allow_at(source, now + Duration::from_millis(100)));
        // Other sources have their own budget.
        assert!(limiter.allow_at(
            Ipv4Addr::new(192, 168, 1, 6),
            now + Duration::from_millis(150)
        ));
    }

    #[test]
    fn source_rate_limiter_memory_is_bounded() {
        let mut limiter = SourceRateLimiter::new(Duration::from_millis(100));
        let now = Instant::now();
        for i in 0..(RATE_LIMIT_ENTRIES as u32 * 2) {
            let source = Ipv4Addr::from(i + 1);
            let _ = limiter.allow_at(source, now);
        }
        assert!(
            limiter.seen.len() <= RATE_LIMIT_ENTRIES,
            "the limiter map must stay bounded, got {}",
            limiter.seen.len()
        );
        // Fail closed while the map is full ...
        assert!(!limiter.allow_at(Ipv4Addr::new(255, 255, 255, 254), now));
        // ... but expired entries are pruned after the interval.
        let later = now + Duration::from_millis(101);
        assert!(limiter.allow_at(Ipv4Addr::new(255, 255, 255, 253), later));
        assert!(limiter.seen.len() <= RATE_LIMIT_ENTRIES);
    }

    #[test]
    fn per_second_budget_resets_each_second() {
        let mut budget = PerSecondBudget::new(2);
        let now = Instant::now();
        assert!(budget.allow_at(now));
        assert!(budget.allow_at(now));
        assert!(!budget.allow_at(now + Duration::from_millis(500)));
        assert!(budget.allow_at(now + Duration::from_secs(1)));
        assert!(budget.allow_at(now + Duration::from_secs(1)));
        assert!(!budget.allow_at(now + Duration::from_secs(1)));
    }

    #[test]
    fn replies_round_trip() {
        let reply = BeaconReply {
            port: 4242,
            link: LinkKind::Wireless,
            hostname: "predator".into(),
            version: "0.11.0".into(),
            fingerprint: Some("aa:bb".into()),
            cable_settled: None,
        };
        let mut payload = MAGIC.to_vec();
        payload.extend_from_slice(&serde_json::to_vec(&reply).unwrap());
        assert!(matches!(
            parse_reply(&payload),
            Some(HostProbe::LanMouse(BeaconReply { port: 4242, .. }))
        ));
        assert!(parse_reply(b"nope").is_none());
        assert!(parse_reply(MAGIC).is_none());
    }

    fn beacon(fingerprint: Option<&str>) -> BeaconReply {
        BeaconReply {
            port: 4243,
            link: LinkKind::Wired,
            hostname: "DESKTOP-GABRIEL".into(),
            version: "0.2.20".into(),
            fingerprint: fingerprint.map(str::to_string),
            cable_settled: None,
        }
    }

    /// A reply and an announcement carry the same JSON under different
    /// magics; each parser only accepts its own, so an announcement is never
    /// taken for the answer to our probe (or the other way round).
    #[test]
    fn replies_and_announcements_are_not_interchangeable() {
        let reply = encode(MAGIC, &beacon(Some("aa"))).unwrap();
        let announce = encode(ANNOUNCE_MAGIC, &beacon(Some("aa"))).unwrap();
        assert!(parse_reply(&reply).is_some());
        assert!(parse_announce(&announce).is_some());
        assert!(parse_reply(&announce).is_none());
        assert!(parse_announce(&reply).is_none());
    }

    /// Anything a host on the network sends to the discovery port: the
    /// parsers must answer None, never panic.
    #[test]
    fn garbage_on_the_discovery_port_is_ignored() {
        let mut huge = MAGIC.to_vec();
        huge.extend(std::iter::repeat_n(b'{', 64 * 1024));
        for payload in [
            b"".to_vec(),
            MAGIC[..4].to_vec(),
            [MAGIC.as_slice(), b"{\"port\":\"not a number\"}"].concat(),
            [MAGIC.as_slice(), b"null"].concat(),
            [MAGIC.as_slice(), &[0xff, 0xfe, 0x00]].concat(),
            huge,
        ] {
            assert!(parse_reply(&payload).is_none(), "{payload:?}");
            assert!(parse_announce(&payload).is_none());
        }
    }

    /// Builds before the fingerprint field still parse (Network page lists
    /// them, without the identity).
    #[test]
    fn a_reply_from_an_older_build_without_a_fingerprint_parses() {
        let json = br#"{"port":4242,"link":"Wireless","hostname":"old","version":"0.2.10"}"#;
        let payload = [MAGIC.as_slice(), json].concat();
        let Some(HostProbe::LanMouse(reply)) = parse_reply(&payload) else {
            panic!("an older reply must parse");
        };
        assert_eq!(reply.fingerprint, None);
        assert_eq!(reply.hostname, "old");
    }

    /// What the Network page shows for each kind of answer.
    #[test]
    fn a_probe_answer_becomes_the_listed_device() {
        let ip = Ipv4Addr::new(192, 168, 166, 166);
        let device = device_from_probe(ip, HostProbe::LanMouse(beacon(Some("aa:bb"))));
        assert!(device.lan_mouse);
        assert_eq!(
            device.port,
            Some(4243),
            "the beacon's port, not the default"
        );
        assert_eq!(device.hostname.as_deref(), Some("DESKTOP-GABRIEL"));
        assert_eq!(
            device.link,
            LinkKind::Wired,
            "the peer knows its own medium"
        );
        assert_eq!(device.fingerprint.as_deref(), Some("aa:bb"));
        assert!(
            !device.fingerprint_verified,
            "a beacon is not proof of identity"
        );
        assert!(!device.configured);

        let host = device_from_probe(ip, HostProbe::HostOnly);
        assert!(!host.lan_mouse);
        assert_eq!(
            (host.port, host.hostname, host.fingerprint),
            (None, None, None)
        );
    }

    /// The beacon rewrites only its own replies; anything else passes as is.
    #[test]
    fn only_beacon_replies_get_their_link_rewritten() {
        assert_eq!(
            with_link_for(b"other", IpAddr::from([127, 0, 0, 1])),
            b"other"
        );
        let broken = [MAGIC.as_slice(), b"{not json"].concat();
        assert_eq!(with_link_for(&broken, IpAddr::from([127, 0, 0, 1])), broken);
        let reply = encode(MAGIC, &beacon(None)).unwrap();
        let rewritten = with_link_for(&reply, IpAddr::from([127, 0, 0, 1]));
        assert!(matches!(
            parse_reply(&rewritten),
            Some(HostProbe::LanMouse(BeaconReply { port: 4243, .. }))
        ));
    }

    #[test]
    fn a_refused_probe_means_no_lan_mouse_there() {
        for kind in [
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
        ] {
            assert!(is_unreachable(&io::Error::from(kind)));
        }
        assert!(!is_unreachable(&io::Error::from(io::ErrorKind::TimedOut)));
    }
}

#[cfg(test)]
#[path = "net_tests/discovery_suite.rs"]
mod net_suite;
