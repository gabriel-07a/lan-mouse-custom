use std::{
    collections::{HashMap, HashSet},
    env::VarError,
    fmt::Display,
    io,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};
use thiserror::Error;

#[cfg(unix)]
use std::{
    env,
    path::{Path, PathBuf},
};

pub use lan_mouse_proto::AppVersion;
use serde::{Deserialize, Serialize};

mod connect;
mod connect_async;
mod listen;
pub mod service_files;

pub use connect::{
    FrontendEventReader, FrontendRequestWriter, connect, shutdown_service_and_wait, try_connect,
};
#[cfg(unix)]
pub use connect_async::connect_async_at;
pub use connect_async::{AsyncFrontendEventReader, AsyncFrontendRequestWriter, connect_async};
pub use listen::AsyncFrontendListener;

/// Exit code the GPUI frontend process uses when the user closed its window but
/// the service (and the LAN connection) must keep running.
///
/// The `lan-mouse` launcher starts the daemon as a child process and normally
/// stops it when the frontend exits. Closing the window is not an application
/// quit: the frontend exits with this code so the launcher leaves the daemon
/// alone, and launching Lan Mouse again reopens the window against the still
/// running service. An explicit quit uses [`FRONTEND_EXIT_QUIT`] and stops the
/// service (asked to shut down over IPC by the frontend, plus the launcher's
/// own child cleanup).
pub const FRONTEND_EXIT_KEEP_SERVICE: i32 = 3;

/// Exit code the GPUI frontend uses for an explicit "Quit Lan Mouse".
///
/// This is the only frontend exit that may stop the daemon. Any other exit
/// (window minimized/closed, GPU crash, killed process) must leave the service
/// and the LAN connection running; otherwise minimizing the window on Windows
/// severed the peer link because the launcher cleaned up its daemon child.
pub const FRONTEND_EXIT_QUIT: i32 = 4;

#[derive(Debug, Error)]
pub enum ConnectionError {
    #[error(transparent)]
    SocketPath(#[from] SocketPathError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("connection timed out")]
    Timeout,
}

#[derive(Debug, Error)]
pub enum IpcListenerCreationError {
    #[error("could not determine socket-path: `{0}`")]
    SocketPath(#[from] SocketPathError),
    #[error("service already running!")]
    AlreadyRunning,
    #[error("failed to bind lan-mouse socket: `{0}`")]
    Bind(io::Error),
    /// An existing socket path could not be probed for a live service (for
    /// example because of file-descriptor exhaustion), so it was left in place
    /// instead of being deleted and stolen from a possibly running service.
    #[error("failed to probe the existing lan-mouse socket: `{0}`")]
    Probe(io::Error),
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io error occured: `{0}`")]
    Io(#[from] io::Error),
    #[error("invalid json: `{0}`")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Listen(#[from] IpcListenerCreationError),
}

pub const DEFAULT_PORT: u16 = 4242;

/// Version of the local frontend IPC protocol.
///
/// The wire format is line-delimited JSON; adding enum variants is
/// forward-compatible because readers skip frames they cannot decode. The
/// handshake lets the service and the frontend advertise what they speak for
/// future feature gating.
pub const IPC_VERSION: u16 = 1;

#[derive(Debug, Default, Eq, Hash, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[default]
    Left,
    Right,
    Top,
    Bottom,
}

impl Position {
    pub fn opposite(&self) -> Self {
        match self {
            Position::Left => Position::Right,
            Position::Right => Position::Left,
            Position::Top => Position::Bottom,
            Position::Bottom => Position::Top,
        }
    }
}

#[derive(Debug, Error)]
#[error("not a valid position: {pos}")]
pub struct PositionParseError {
    pos: String,
}

impl FromStr for Position {
    type Err = PositionParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            _ => Err(PositionParseError { pos: s.into() }),
        }
    }
}

impl Display for Position {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Position::Left => "left",
                Position::Right => "right",
                Position::Top => "top",
                Position::Bottom => "bottom",
            }
        )
    }
}

impl TryFrom<&str> for Position {
    type Error = ();

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "left" => Ok(Position::Left),
            "right" => Ok(Position::Right),
            "top" => Ok(Position::Top),
            "bottom" => Ok(Position::Bottom),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub struct ClientConfig {
    /// hostname of this client
    pub hostname: Option<String>,
    /// fix ips, determined by the user
    pub fix_ips: Vec<IpAddr>,
    /// both active_addr and addrs can be None / empty so port needs to be stored seperately
    pub port: u16,
    /// position of a client on screen
    pub pos: Position,
    /// enter hook
    pub cmd: Option<String>,
    /// leave hook
    pub leave_cmd: Option<String>,
    /// motion scale in percent (100 = unchanged). Wayland captures raw
    /// deltas while Windows/macOS report accelerated ones, so the speed
    /// differs between peer combinations and needs a per-client trim.
    #[serde(default = "default_sensitivity")]
    pub sensitivity: u16,
    /// SHA-256 fingerprint of the peer's certificate, when known.
    ///
    /// This is the identity of the peer, independent of its address. When it
    /// is set, outgoing connections verify the server's certificate against
    /// it (TOFU pinning); when it is `None` the first successful connection
    /// learns and stores it.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// How a crossing point on the shared edge maps onto the other screen.
    #[serde(default)]
    pub edge_mapping: EdgeMapping,
    /// When the user last set [`Self::pos`] or [`Self::edge_mapping`] (Unix
    /// ms). Both PCs keep the newer placement of the two, mirrored, so they
    /// always complement each other. `None`: never set since this existed.
    #[serde(default)]
    pub placement_changed_at: Option<u64>,
}

/// How the point where the pointer crosses the shared edge maps onto the
/// other PC's edge.
#[derive(Debug, Default, Eq, Hash, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "mode")]
pub enum EdgeMapping {
    /// The same fraction of the edge: leaving at the middle enters at the
    /// middle, whatever the sizes of the two desktops.
    #[default]
    Proportional,
    /// Pixel for pixel, as drawn in the screen layout: `offset` is where the
    /// other desktop's edge starts, in pixels along this desktop's edge from
    /// its top (left/right side) or left end (top/bottom side); negative when
    /// it starts before. A crossing outside the shared stretch enters at its
    /// nearest end.
    Literal { offset: i32 },
}

/// One monitor of a desktop, in the coordinates that desktop's input
/// backends use (physical pixels on Windows, logical pixels on Wayland).
#[derive(Debug, Eq, Hash, PartialEq, Clone, Copy, Serialize, Deserialize)]
pub struct DisplayRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub fn default_sensitivity() -> u16 {
    100
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            hostname: Default::default(),
            fix_ips: Default::default(),
            pos: Default::default(),
            cmd: None,
            leave_cmd: None,
            sensitivity: default_sensitivity(),
            fingerprint: None,
            edge_mapping: EdgeMapping::default(),
            placement_changed_at: None,
        }
    }
}

pub type ClientHandle = u64;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ClientState {
    /// events should be sent to and received from the client
    pub active: bool,
    /// The service activated this client on its own to complete an incoming
    /// session (the peer controls this machine), instead of the user turning
    /// it on.
    ///
    /// The outgoing link then only exists as the reverse half of the peer's
    /// session: controls that scale motion sent to the peer (the per-client
    /// sensitivity) cannot have any effect and the frontend hides them. An
    /// explicit user activation or a disconnect clears the marker.
    #[serde(default)]
    pub auto_activated: bool,
    /// `active` address of the client, used to send data to.
    /// This should generally be the socket address where data
    /// was last received from.
    pub active_addr: Option<SocketAddr>,
    /// tracks whether or not the client is available for emulation
    pub alive: bool,
    /// smoothed round-trip time to the peer in milliseconds, if known
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    /// smoothed absolute RTT variation (jitter) in milliseconds
    #[serde(default)]
    pub jitter_ms: Option<u32>,
    /// percentage of ping rounds without a reply since the link was established
    #[serde(default)]
    pub loss_percent: Option<u8>,
    /// last connection-attempt/handshake error for this client, if any
    #[serde(default)]
    pub last_error: Option<String>,
    /// Six-digit pairing code while the other PC has not approved this one
    /// yet: the dial saw its certificate, but it refused ours. The other
    /// screen shows the same code in its connection request; matching codes
    /// mean nothing sits in between. `None` once connected.
    #[serde(default)]
    pub pairing_code: Option<String>,
    /// Unix timestamp in milliseconds of the **last `Pong` received on the
    /// current outgoing link**, or `None` while no round-trip has been proven
    /// yet (fresh handshake, peer that never answers, or a service build that
    /// predates this field).
    ///
    /// This is the only field that is direct evidence of a working round-trip:
    /// `active_addr` only proves that the DTLS handshake completed and `alive`
    /// is the peer's emulation flag (set optimistically at the handshake). The
    /// frontend must not claim "connected" from `active_addr` alone; it derives
    /// freshness from this timestamp when it is available and falls back to the
    /// cadence of `FrontendEvent::State` updates otherwise. Cleared when the
    /// link goes down (disconnect/deactivate).
    #[serde(default)]
    pub last_pong_at: Option<u64>,
    /// Unix timestamp in milliseconds since which the peer has not answered
    /// at all: the link to it dropped, or every dial since then went
    /// unanswered (the PC is off or gone from the network). The service keeps
    /// redialing so the link comes back by itself; frontends show the client
    /// as disconnected once [`ClientState::peer_offline`] says so. `None`
    /// while linked, while the peer answers (even if it refuses this PC) and
    /// while the client is off.
    #[serde(default)]
    pub unreachable_since: Option<u64>,
    /// The last unanswered dial got "port unreachable" back: the other PC is
    /// up, but Lan Mouse is not running on it (or listens on another port).
    /// `false` when it stayed silent, which a PC that is off and a firewall
    /// that drops the dial (Windows with Lan Mouse closed) look like alike.
    /// Only meaningful while [`Self::unreachable_since`] is set.
    #[serde(default)]
    pub peer_port_closed: bool,
    /// ips from dns
    pub dns_ips: Vec<IpAddr>,
    /// all ip addresses associated with a particular client
    /// e.g. Laptops usually have at least an ethernet and a wifi port
    /// which have different ip addresses
    pub ips: HashSet<IpAddr>,
    /// client has pressed keys
    pub has_pressed_keys: bool,
    /// dns resolving in progress
    pub resolving: bool,
    /// Peer's build short commit hash from the [`Hello`] proto
    /// event. `None` means we haven't received a Hello yet — either
    /// the connection is fresh, or the peer is on an older build
    /// that predates the Hello event. The frontend uses this to
    /// soft-warn on version mismatch.
    pub peer_commit: Option<[u8; 8]>,
    /// wire protocol version advertised by the peer (0 for legacy peers)
    #[serde(default)]
    pub peer_proto_version: u8,
    /// optional protocol features advertised by the peer
    #[serde(default)]
    pub peer_capabilities: u32,
    /// whether [`Self::peer_capabilities`] was actually reported by the peer
    /// (a legacy peer never reports anything, which is not the same as
    /// "not asked yet").
    #[serde(default)]
    pub peer_caps_known: bool,
    /// address of an active incoming connection from this peer, if any
    #[serde(default)]
    pub incoming_addr: Option<SocketAddr>,
    /// capabilities the peer advertised it grants to this machine
    /// (`incoming` on the peer side); only present on peers that speak the
    /// permission negotiation extension
    #[serde(default)]
    pub peer_incoming_caps: Option<u8>,
    /// capabilities the peer expects to use on this machine (`outgoing` on
    /// the peer side)
    #[serde(default)]
    pub peer_outgoing_caps: Option<u8>,
    /// application version advertised by the peer, when it sent version info
    #[serde(default)]
    pub peer_app_version: Option<AppVersion>,
    /// version/build compatibility with this peer
    #[serde(default)]
    pub compatibility: PeerCompatibility,
    /// latency percentiles of the link (probe round-trips and motion cadence)
    #[serde(default)]
    pub latency: LinkLatency,
    /// Monitors of the peer's desktop, when it shared its layout
    /// ([`lan_mouse_proto`] `DISPLAY_LAYOUT`); empty otherwise.
    #[serde(default)]
    pub peer_displays: Vec<DisplayRect>,
}

/// How long an enabled client may go without any answer from its peer before
/// frontends show it as disconnected instead of "connecting".
pub const PEER_OFFLINE_AFTER_MS: u64 = 20_000;

impl ClientState {
    /// The client is on, but its peer has not answered for
    /// [`PEER_OFFLINE_AFTER_MS`] and no link exists in either direction: the
    /// other PC is off or unreachable. The service still redials it.
    pub fn peer_offline(&self, now_ms: u64) -> bool {
        self.active
            && self.active_addr.is_none()
            && self.incoming_addr.is_none()
            && self.pairing_code.is_none()
            && self
                .unreachable_since
                .is_some_and(|since| now_ms.saturating_sub(since) >= PEER_OFFLINE_AFTER_MS)
    }
}

/// Latency percentiles of a peer link, in microseconds over a recent window.
///
/// Every field is `None` until enough samples exist; the round-trip fields
/// stay `None` for peers that do not answer latency probes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkLatency {
    /// median round-trip time of the latency probes
    #[serde(default)]
    pub rtt_p50_us: Option<u32>,
    /// 99th percentile round-trip time of the latency probes
    #[serde(default)]
    pub rtt_p99_us: Option<u32>,
    /// latency probes without a reply, per thousand
    #[serde(default)]
    pub probe_loss_permille: Option<u16>,
    /// median interval between motion datagrams sent to the peer while moving
    #[serde(default)]
    pub send_gap_p50_us: Option<u32>,
    /// 99th percentile of the send interval
    #[serde(default)]
    pub send_gap_p99_us: Option<u32>,
    /// median interval between motion events received from the peer
    #[serde(default)]
    pub recv_gap_p50_us: Option<u32>,
    /// 99th percentile of the receive interval
    #[serde(default)]
    pub recv_gap_p99_us: Option<u32>,
}

/// Compatibility of the peer's app/protocol with this build.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerCompatibility {
    /// The handshake has not supplied version information yet.
    #[default]
    Unknown,
    Compatible,
    /// Can connect, but the user should know; the service may require consent.
    Warning {
        reason: String,
    },
    /// Must not be used for input; the service closes the session.
    Incompatible {
        reason: String,
    },
}

impl PeerCompatibility {
    pub fn incompatible(&self) -> bool {
        matches!(self, Self::Incompatible { .. })
    }

    pub fn warning(&self) -> Option<&str> {
        match self {
            Self::Warning { reason } => Some(reason),
            _ => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Warning { reason } | Self::Incompatible { reason } => Some(reason),
            _ => None,
        }
    }
}

/// Evaluate whether a peer may be used. Protocol/major differences are hard
/// failures; build/minor differences are warnings. `strict` upgrades every
/// difference to an incompatibility.
pub fn evaluate_compatibility(
    local_proto: u8,
    peer_proto: u8,
    local_version: AppVersion,
    peer_version: Option<AppVersion>,
    local_commit: &str,
    peer_commit: Option<&str>,
    strict: bool,
) -> PeerCompatibility {
    // Protocol 0 is the legacy no-Hello/no-version case; it is handled as an
    // unknown-version warning below, not as a wire mismatch.
    if peer_proto != local_proto && peer_proto != 0 {
        return PeerCompatibility::Incompatible {
            reason: format!("wire protocol mismatch: local v{local_proto}, peer v{peer_proto}"),
        };
    }
    let Some(peer_version) = peer_version else {
        return if strict {
            PeerCompatibility::Incompatible {
                reason: "peer did not report its app version (legacy build); strict version matching is enabled".to_string(),
            }
        } else {
            PeerCompatibility::Warning {
                reason: "peer did not report its app version (legacy build)".to_string(),
            }
        };
    };
    if peer_version.major != local_version.major {
        return PeerCompatibility::Incompatible {
            reason: format!(
                "app major version mismatch: local {local_version}, peer {peer_version}"
            ),
        };
    }
    if strict && peer_version != local_version {
        return PeerCompatibility::Incompatible {
            reason: format!(
                "version mismatch (strict mode): local {local_version}, peer {peer_version}"
            ),
        };
    }
    if peer_version.minor != local_version.minor {
        return PeerCompatibility::Warning {
            reason: format!(
                "app minor version differs: local {local_version}, peer {peer_version}"
            ),
        };
    }
    if let Some(peer_commit) = peer_commit {
        if !local_commit.trim_matches('\0').is_empty()
            && peer_commit.trim_matches('\0') != local_commit.trim_matches('\0')
        {
            return if strict {
                PeerCompatibility::Incompatible {
                    reason: format!(
                        "different build commit (strict mode): local {local_commit}, peer {peer_commit}"
                    ),
                }
            } else {
                PeerCompatibility::Warning {
                    reason: "different build commit (same app version)".to_string(),
                }
            };
        }
    }
    PeerCompatibility::Compatible
}

/// Bitset of input capabilities granted in one direction.
///
/// The three capabilities can be granted independently, so a device may e.g.
/// only move the pointer and use the clipboard but never type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities(pub u8);

impl Capabilities {
    pub const NONE: Self = Self(0);
    pub const POINTER: Self = Self(1 << 0);
    pub const KEYBOARD: Self = Self(1 << 1);
    pub const CLIPBOARD: Self = Self(1 << 2);
    /// Peer may read this machine's clipboard (it is sent to them).
    pub const CLIPBOARD_READ: Self = Self(1 << 3);
    /// Peer may write this machine's clipboard (their frames are applied).
    pub const CLIPBOARD_WRITE: Self = Self(1 << 4);
    pub const ALL: Self = Self(1 | 2 | 4 | 8 | 16);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Whether the peer may read this machine's clipboard.
    ///
    /// The legacy `clipboard` capability (both directions) still grants it.
    pub fn allows_clipboard_read(self) -> bool {
        self.intersects(Self::CLIPBOARD) || self.intersects(Self::CLIPBOARD_READ)
    }

    /// Whether the peer may write this machine's clipboard.
    pub fn allows_clipboard_write(self) -> bool {
        self.intersects(Self::CLIPBOARD) || self.intersects(Self::CLIPBOARD_WRITE)
    }

    /// Parse a comma separated list such as `pointer,clipboard`.
    pub fn from_names(names: &str) -> Option<Self> {
        let mut caps = Self::NONE;
        for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            caps = match name {
                "pointer" | "mouse" => Self(caps.0 | Self::POINTER.0),
                "keyboard" | "keys" => Self(caps.0 | Self::KEYBOARD.0),
                "clipboard" => Self(caps.0 | Self::CLIPBOARD.0),
                "clipboard-read" => Self(caps.0 | Self::CLIPBOARD_READ.0),
                "clipboard-write" => Self(caps.0 | Self::CLIPBOARD_WRITE.0),
                "all" => Self::ALL,
                "none" => Self::NONE,
                _ => return None,
            };
        }
        Some(caps)
    }

    /// Human readable capability names, in stable order.
    pub fn names(self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.contains(Self::POINTER) {
            names.push("pointer");
        }
        if self.contains(Self::KEYBOARD) {
            names.push("keyboard");
        }
        if self.contains(Self::CLIPBOARD) {
            names.push("clipboard");
        } else {
            if self.contains(Self::CLIPBOARD_READ) {
                names.push("clipboard-read");
            }
            if self.contains(Self::CLIPBOARD_WRITE) {
                names.push("clipboard-write");
            }
        }
        names
    }

    /// Compact summary for logs and CLI output.
    pub fn summary(self) -> String {
        if self.is_empty() {
            "none".to_string()
        } else {
            self.names().join(",")
        }
    }
}

/// Permission granted in one direction between two devices.
///
/// What a drag (a mouse button held down) does when it reaches the edge to
/// another PC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DragAcross {
    /// the cursor stays at the edge until the button is let go, so the drag
    /// goes on on this PC (a drag cannot continue on the other one)
    #[default]
    Hold,
    /// the drag ends at the edge (the button is let go on this PC) and the
    /// cursor crosses
    Cross,
}

/// `incoming` is authoritative and enforced by the machine that receives the
/// input; `outgoing` is a local guard that decides whether this machine may
/// control the peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectionPolicy {
    /// whether this direction is allowed at all
    #[serde(default)]
    pub allowed: bool,
    /// capabilities granted when `allowed`
    #[serde(default)]
    pub capabilities: Capabilities,
}

impl DirectionPolicy {
    pub fn allow_all() -> Self {
        Self {
            allowed: true,
            capabilities: Capabilities::ALL,
        }
    }

    pub fn deny() -> Self {
        Self {
            allowed: false,
            capabilities: Capabilities::NONE,
        }
    }

    pub fn allows(&self, capability: Capabilities) -> bool {
        self.allowed && self.capabilities.contains(capability)
    }

    /// Whether the direction is enabled with at least one capability.
    ///
    /// A direction with `allowed = true` but no capabilities is connect-only:
    /// the peer can stay connected but cannot do anything, so no link needs to
    /// be activated for it.
    pub fn grants_anything(&self) -> bool {
        self.allowed && !self.capabilities.is_empty()
    }

    /// Whether any input capability (pointer or keyboard) is granted.
    pub fn allows_input(&self) -> bool {
        self.allowed
            && (self.capabilities.intersects(Capabilities::POINTER)
                || self.capabilities.intersects(Capabilities::KEYBOARD))
    }
}

/// One device known to this machine, as shown to the frontend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceView {
    /// stable identity: SHA-256 fingerprint of the peer certificate
    pub fingerprint: String,
    /// user visible name (renameable)
    pub name: String,
    /// where the device sits relative to this one
    pub position: Position,
    /// route hints (outgoing connections)
    pub addresses: Vec<IpAddr>,
    pub port: u16,
    /// what the device may do here (enforced locally)
    pub incoming: DirectionPolicy,
    /// what this machine may do there (local guard)
    pub outgoing: DirectionPolicy,
    /// outgoing link is activated
    pub active: bool,
    /// a session (incoming or outgoing) is live
    pub connected: bool,
    /// how the device was authorized (`manual`, `pairing`, `address`, `legacy`)
    pub source: String,
}

/// One persisted audit event, newest first in history snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// unix timestamp in seconds
    pub ts: u64,
    /// machine readable event name (`grant_created`, `revoke`, ...)
    pub event: String,
    #[serde(default)]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub addr: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

/// An address range that auto-authorizes connecting devices with fixed
/// permissions.
///
/// Replaces the old `trusted_ips` list, which always granted full access:
/// every device adopted through a rule now gets exactly the capabilities the
/// rule carries, and the user can still narrow or revoke it per device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressRuleView {
    /// `192.168.1.50` or `10.0.0.0/24`
    pub address: String,
    /// permissions the adopted device gets in the incoming direction
    pub incoming: DirectionPolicy,
    /// permissions the adopted device gets in the outgoing direction
    pub outgoing: DirectionPolicy,
    /// the range authorizes more than a typical local subnet
    pub broad: bool,
}

/// A device asking to connect that has not been authorized yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingView {
    pub fingerprint: String,
    pub addr: SocketAddr,
    /// name reported by discovery, when known
    pub name: Option<String>,
    /// six-digit comparison code derived from both fingerprints
    #[serde(default)]
    pub sas: String,
    /// fingerprint previously known for the same address/name, when this
    /// request looks like a certificate change
    #[serde(default)]
    pub previous_fingerprint: Option<String>,
    /// unix timestamp (seconds) of the first/last attempt
    pub first_seen: u64,
    pub last_seen: u64,
    pub attempts: u32,
}

/// How a device is reached on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LinkKind {
    Wired,
    Wireless,
    #[default]
    Unknown,
}

impl LinkKind {
    /// Freedesktop icon name for this link kind.
    pub fn icon_name(&self) -> &'static str {
        match self {
            LinkKind::Wired => "network-wired-symbolic",
            LinkKind::Wireless => "network-wireless-symbolic",
            LinkKind::Unknown => "network-offline-symbolic",
        }
    }
}

impl std::fmt::Display for LinkKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkKind::Wired => write!(f, "wired"),
            LinkKind::Wireless => write!(f, "wireless"),
            LinkKind::Unknown => write!(f, "unknown"),
        }
    }
}

/// One entry of the network table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    pub ip: std::net::IpAddr,
    /// Host name reported by the peer (our builds only).
    pub hostname: Option<String>,
    /// Listen port reported by the peer.
    pub port: Option<u16>,
    /// Build version reported by the peer.
    pub version: Option<String>,
    /// Wired/wireless, as reported by the peer or derived from our route.
    pub link: LinkKind,
    /// The host answered the discovery beacon (runs this fork).
    pub lan_mouse: bool,
    /// Already configured as a client of this machine.
    pub configured: bool,
    /// Certificate fingerprint reported by the peer (our builds only), so a
    /// device can be authorized before it ever connects.
    #[serde(default)]
    pub fingerprint: Option<String>,
    /// Whether that fingerprint is already known/authorized locally. Discovery
    /// beacons are unauthenticated, so the UI must not present an unknown
    /// fingerprint as verified.
    #[serde(default)]
    pub fingerprint_verified: bool,
    /// Unix timestamp in milliseconds when this device was last seen by a
    /// scan or announcement.
    #[serde(default)]
    pub last_seen: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FrontendEvent {
    /// IPC version spoken by the service (reply to [`FrontendRequest::Hello`])
    Hello { ipc_version: u16 },
    /// full snapshot of the known devices and their policies
    Devices(Vec<DeviceView>),
    /// full snapshot of unauthorized connection requests
    PendingRequests(Vec<PendingView>),
    /// devices adopted during the pairing window that just closed, for review
    PairingReview(Vec<DeviceView>),
    /// recent audit events, newest first
    ConnectionHistory(Vec<HistoryEntry>),
    /// serialized permission policy (JSON) produced by `ExportPolicy`
    PolicyExport { json: String },
    /// a client was created
    Created(ClientHandle, ClientConfig, ClientState),
    /// no such client
    NoSuchClient(ClientHandle),
    /// state changed
    State(ClientHandle, ClientConfig, ClientState),
    /// the client was deleted
    Deleted(ClientHandle),
    /// new port, reason of failure (if failed)
    PortChanged(u16, Option<String>),
    /// list of all clients, used for initial state synchronization
    Enumerate(Vec<(ClientHandle, ClientConfig, ClientState)>),
    /// an error occured
    Error(String),
    /// sensitivity of input received from peers through the absolute pointer,
    /// in percent (100 = screen-relative 1:1)
    AbsoluteSensitivity(u16),
    /// what a drag that reaches the edge does
    DragAcross(DragAcross),
    /// monitors of this desktop as the input capture sees them (empty while
    /// no capture backend has reported them)
    LocalDisplays(Vec<DisplayRect>),
    /// Windows: the motion sent to peers follows the system pointer
    /// acceleration
    WindowsPointerAcceleration(bool),
    /// the Wi-Fi radios are kept awake with a tiny constant traffic while a
    /// peer is connected
    KeepWifiAwake(bool),
    /// a diagnostic report was written to this file
    DiagnosticReport(String),
    /// the diagnostic logs of a connected PC arrived and were saved here
    /// (answer to [`FrontendRequest::CollectLogs`])
    PeerReport { peer: String, path: String },
    /// capture status
    CaptureStatus(Status),
    /// emulation status
    EmulationStatus(Status),
    /// authorized public key fingerprints have been updated
    AuthorizedUpdated(HashMap<String, String>),
    /// public key fingerprint of this device
    PublicKeyFingerprint(String),
    /// new device connected
    DeviceConnected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// incoming device entered the screen
    DeviceEntered {
        fingerprint: String,
        addr: SocketAddr,
        pos: Position,
    },
    /// incoming disconnected
    IncomingDisconnected(SocketAddr),
    /// failed connection attempt (approval for fingerprint required)
    ConnectionAttempt {
        addr: SocketAddr,
        fingerprint: String,
        /// six-digit code to compare with the other machine
        #[serde(default)]
        sas: String,
        /// set when the same address previously presented another certificate
        #[serde(default)]
        previous_fingerprint: Option<String>,
    },
    /// a known device showed up with a different certificate than before
    CertificateChanged {
        old_fingerprint: String,
        new_fingerprint: String,
        name: String,
        addr: SocketAddr,
        /// six-digit comparison code for the new certificate
        #[serde(default)]
        sas: String,
    },
    /// runtime diagnostics (backends, protocol version, …)
    Diagnostics(Diagnostics),
    /// result of a network scan
    NetworkScan(Vec<DiscoveredDevice>),
    /// result of an explicit Lan Mouse probe
    ProbeResult {
        ip: std::net::IpAddr,
        lan_mouse: bool,
    },
    /// addresses allowed to connect without an authorization prompt
    TrustedAddresses(Vec<String>),
    /// structured view of the auto-authorizing address rules
    AddressRules(Vec<AddressRuleView>),
    /// whether the pairing window is currently open
    PairingActive(bool),
    /// clipboard synchronization status
    ClipboardStatus(ClipboardStatus),
}

/// Runtime state of the clipboard integration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardStatus {
    /// user-controlled toggle
    pub enabled: bool,
    /// selected backend (`portal`, `windows`, `macos`, …)
    pub backend: Option<String>,
    /// whether a backend could be initialized
    pub available: bool,
    /// number of snapshots applied from a peer since startup
    pub applied: u64,
    /// number of local clipboard changes detected since startup. A zero here
    /// while copying means the backend is not observing the clipboard at all.
    #[serde(default)]
    pub detected: u64,
    /// last error, if any
    pub last_error: Option<String>,
}

impl ClipboardStatus {
    /// One-line summary for the UI and logs.
    pub fn summary(&self) -> String {
        if !self.enabled {
            return "disabled".to_string();
        }
        if !self.available {
            return "backend unavailable".to_string();
        }
        let backend = self.backend.as_deref().unwrap_or("unknown backend");
        let mut summary = format!(
            "{backend} · {} received · {} local",
            self.applied, self.detected
        );
        if let Some(error) = &self.last_error {
            summary.push_str(&format!(" · {error}"));
        }
        summary
    }
}

/// Runtime information about the local instance, used to diagnose why a
/// device can (or cannot) send or receive input.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Diagnostics {
    /// input-capture backend actually in use, if any
    pub capture_backend: Option<String>,
    /// input-emulation backend actually in use, if any
    pub emulation_backend: Option<String>,
    /// desktop session type (e.g. `wayland` / `x11`), Unix only
    pub session_type: Option<String>,
    /// desktop environment (e.g. `GNOME`), Unix only
    pub desktop: Option<String>,
    /// listen port
    pub port: u16,
    /// wire protocol version of this build
    pub proto_version: u8,
    /// protocol features implemented by this build
    pub capabilities: u32,
    /// clipboard backend in use, if any
    #[serde(default)]
    pub clipboard_backend: Option<String>,
    /// whether clipboard synchronization is enabled
    #[serde(default)]
    pub clipboard_enabled: bool,
    /// Last connection/handshake error reported by a client.
    #[serde(default)]
    pub last_connection_error: Option<String>,
    /// Latency tuning in effect (timer resolution, QoS, Wi-Fi low-latency
    /// mode), as a one-line description. `None` from services that predate it.
    #[serde(default)]
    pub network_tuning: Option<String>,
}

/// [`ClientState::last_error`] of a client whose dial the other PC refused
/// while nobody on this PC had asked to connect: the service stops retrying
/// and frontends show a translated hint instead of a raw error.
pub const LAST_ERROR_NOT_ACCEPTED: &str = "the other PC does not accept this PC (it may have been reset or removed it): press Connect to ask it again";

#[derive(Debug, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub enum FrontendRequest {
    /// announce the frontend IPC version
    Hello { ipc_version: u16 },
    /// request the device snapshot
    ListDevices,
    /// request the pending-request snapshot
    ListPending,
    /// update the permissions of a known device
    SetDevicePolicy {
        fingerprint: String,
        incoming: DirectionPolicy,
        outgoing: DirectionPolicy,
    },
    /// Move the keyboard and mouse to this client now, as if the pointer had
    /// crossed its edge; `None` brings them back to this PC.
    GoTo(Option<ClientHandle>),
    /// rename a device (display only; the fingerprint stays the identity)
    RenameDevice { fingerprint: String, name: String },
    /// revoke a device: close live sessions, deny the fingerprint and drop it
    RevokeDevice {
        fingerprint: String,
        /// close sessions that are currently live
        disconnect: bool,
    },
    /// approve or deny a pending connection request
    RespondPending {
        fingerprint: String,
        accept: bool,
        name: Option<String>,
        position: Option<Position>,
        incoming: Option<DirectionPolicy>,
        outgoing: Option<DirectionPolicy>,
    },
    /// activate/deactivate client
    Activate(ClientHandle, bool),
    /// add a new client
    Create,
    /// Add a client atomically with every field already configured.
    ///
    /// The Network "Add" button used `Create` followed by several update
    /// requests; a slow/partial update could leave an empty client that never
    /// connected. This variant applies the whole config before activation.
    AddClient {
        hostname: Option<String>,
        fix_ips: Vec<IpAddr>,
        port: u16,
        position: Position,
        fingerprint: Option<String>,
    },
    /// change the listen port (recreate udp listener)
    ChangePort(u16),
    /// remove a client
    Delete(ClientHandle),
    /// request an enumeration of all clients
    Enumerate(),
    /// resolve dns
    ResolveDns(ClientHandle),
    /// update hostname
    UpdateHostname(ClientHandle, Option<String>),
    /// update port
    UpdatePort(ClientHandle, u16),
    /// update position
    UpdatePosition(ClientHandle, Position),
    /// update the motion scale of a client, in percent
    UpdateSensitivity(ClientHandle, u16),
    /// update how a crossing point maps onto the client's edge
    UpdateEdgeMapping(ClientHandle, EdgeMapping),
    /// update the sensitivity of input received from peers through the
    /// absolute pointer (also used by backends that use absolute injection)
    SetAbsoluteSensitivity(u16),
    /// what a drag that reaches the edge does
    SetDragAcross(DragAcross),
    /// Windows: make the motion sent to peers follow the system pointer
    /// acceleration ("Enhance pointer precision")
    SetWindowsPointerAcceleration(bool),
    /// keep the Wi-Fi radios awake while a peer is connected
    SetKeepWifiAwake(bool),
    /// write a diagnostic report of this PC (answered with `DiagnosticReport`)
    CreateDiagnosticReport,
    /// write this PC's report and fetch the logs of every connected PC that
    /// supports it (answered with `DiagnosticReport` and one `PeerReport`
    /// per PC)
    CollectLogs,
    /// update fix-ips
    UpdateFixIps(ClientHandle, Vec<IpAddr>),
    /// pin (or clear) the expected certificate fingerprint of a client
    UpdateFingerprint(ClientHandle, Option<String>),
    /// request reenabling input capture
    EnableCapture,
    /// request reenabling input emulation
    EnableEmulation,
    /// synchronize all state
    Sync,
    /// authorize fingerprint (description, fingerprint)
    AuthorizeKey(String, String),
    /// Authorize a device and configure the reverse direction in one step.
    ///
    /// `position` is where the peer sits relative to this device. The service
    /// stores the fingerprint and, as soon as the peer's connection is
    /// accepted (which yields its address), creates and activates a client
    /// entry for it, so both machines can control each other without editing
    /// the config by hand.
    AuthorizeDevice {
        fingerprint: String,
        name: String,
        position: Position,
    },
    /// remove fingerprint (fingerprint)
    RemoveAuthorizedKey(String),
    /// change the hook command
    UpdateEnterHook(u64, Option<String>),
    /// change the leave hook command
    UpdateLeaveHook(u64, Option<String>),
    /// save config file
    SaveConfiguration,
    /// enable or disable clipboard synchronization
    SetClipboardEnabled(bool),
    /// rescan the local network
    ScanNetwork,
    /// explicitly test a host for a Lan Mouse listener
    ProbeDevice { ip: std::net::IpAddr, port: u16 },
    /// allow connections from this address (IP or CIDR) without a prompt,
    /// granting full access (legacy)
    TrustAddress(String),
    /// allow connections from this address with explicit permissions
    AddAddressRule {
        address: String,
        incoming: DirectionPolicy,
        outgoing: DirectionPolicy,
    },
    /// request the structured address-rule list
    ListAddressRules,
    /// request the most recent audit entries
    ListHistory { limit: u32 },
    /// serialize devices, address rules and revocations (JSON)
    ExportPolicy,
    /// replace the permission policy from a JSON bundle
    ImportPolicy { json: String },
    /// remove an address from the allowlist
    UntrustAddress(String),
    /// deny a device, optionally only for a limited time
    DenyDevice {
        fingerprint: String,
        /// seconds until the deny expires; `None` means permanent
        expires_in: Option<u64>,
    },
    /// grant a device for the current session only; the grant is dropped when
    /// the peer disconnects
    GrantSession {
        fingerprint: String,
        name: Option<String>,
        position: Option<Position>,
        incoming: DirectionPolicy,
    },
    /// accept any device that connects during the next `seconds`
    StartPairing(u64),
    /// accept one device during the next `seconds`, granting these permissions
    StartPairingScoped {
        seconds: u64,
        incoming: DirectionPolicy,
        outgoing: DirectionPolicy,
    },
    /// Ask the service to shut down gracefully.
    ///
    /// The service finishes the current work, terminates capture, emulation,
    /// clipboard and DNS and removes its IPC socket. This is an additive
    /// variant: a newer CLI can send it to a newer service, while older
    /// services simply answer with an `Error` (or ignore the undecodable
    /// line) and keep running, so callers must use a bounded wait.
    Shutdown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Status {
    #[default]
    Disabled,
    Enabled,
}

impl From<Status> for bool {
    fn from(status: Status) -> Self {
        match status {
            Status::Enabled => true,
            Status::Disabled => false,
        }
    }
}

#[cfg(unix)]
const LAN_MOUSE_SOCKET_NAME: &str = "lan-mouse-socket.sock";

#[derive(Debug, Error)]
pub enum SocketPathError {
    #[error("could not determine $XDG_RUNTIME_DIR: `{0}`")]
    XdgRuntimeDirNotFound(VarError),
    #[error("could not determine $HOME: `{0}`")]
    HomeDirNotFound(VarError),
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let xdg_runtime_dir =
        env::var("XDG_RUNTIME_DIR").map_err(SocketPathError::XdgRuntimeDirNotFound)?;
    Ok(Path::new(xdg_runtime_dir.as_str()).join(LAN_MOUSE_SOCKET_NAME))
}

#[cfg(all(unix, target_os = "macos"))]
pub fn default_socket_path() -> Result<PathBuf, SocketPathError> {
    let home = env::var("HOME").map_err(SocketPathError::HomeDirNotFound)?;
    Ok(Path::new(home.as_str())
        .join("Library")
        .join("Caches")
        .join(LAN_MOUSE_SOCKET_NAME))
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(unix)]
pub fn is_service_running() -> bool {
    let Ok(socket_path) = default_socket_path() else {
        return false;
    };
    std::os::unix::net::UnixStream::connect(socket_path).is_ok()
}

/// Check if a lan-mouse service is already running by probing the IPC socket.
#[cfg(windows)]
pub fn is_service_running() -> bool {
    connect::connect_loopback().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn edge_mapping_defaults_to_proportional_and_round_trips() {
        let legacy: ClientConfig = serde_json::from_value(serde_json::json!({
            "hostname": null, "fix_ips": [], "port": 4242, "pos": "left",
            "cmd": null, "leave_cmd": null
        }))
        .expect("a config without edge_mapping still decodes");
        assert_eq!(legacy.edge_mapping, EdgeMapping::Proportional);
        let literal = EdgeMapping::Literal { offset: -120 };
        assert_eq!(
            serde_json::to_value(literal).unwrap(),
            serde_json::json!({"mode": "literal", "offset": -120})
        );
        assert_eq!(json_roundtrip(literal), literal);
    }

    fn json_roundtrip<T>(value: T) -> T
    where
        T: Serialize + DeserializeOwned,
    {
        let encoded = serde_json::to_value(&value).expect("serialize");
        let decoded = serde_json::from_value(encoded.clone()).expect("deserialize");
        let re_encoded = serde_json::to_value(&decoded).expect("re-serialize");
        assert_eq!(encoded, re_encoded);
        decoded
    }

    #[test]
    fn add_client_request_round_trips_with_all_fields() {
        let request = FrontendRequest::AddClient {
            hostname: Some("peer".to_string()),
            fix_ips: vec!["192.0.2.1".parse().expect("ip")],
            port: 4242,
            position: Position::Left,
            fingerprint: Some("aa:bb".to_string()),
        };
        let value = serde_json::to_value(&request).expect("serialize");
        assert_eq!(value["AddClient"]["position"], "left");
        assert_eq!(value["AddClient"]["port"], 4242);
        assert_eq!(value["AddClient"]["fix_ips"][0], "192.0.2.1");
        json_roundtrip(request);
    }

    #[test]
    fn position_opposite_is_involutive() {
        for pos in [
            Position::Left,
            Position::Right,
            Position::Top,
            Position::Bottom,
        ] {
            assert_eq!(pos.opposite().opposite(), pos);
            assert_ne!(pos.opposite(), pos);
        }
    }

    #[test]
    fn position_display_and_parse_roundtrip() {
        for (pos, text) in [
            (Position::Left, "left"),
            (Position::Right, "right"),
            (Position::Top, "top"),
            (Position::Bottom, "bottom"),
        ] {
            assert_eq!(pos.to_string(), text);
            assert_eq!(text.parse::<Position>().expect("parse"), pos);
        }
        assert!("diagonal".parse::<Position>().is_err());
    }

    #[test]
    fn position_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&Position::Top).expect("ser"),
            "\"top\""
        );
        let decoded: Position = serde_json::from_str("\"right\"").expect("de");
        assert_eq!(decoded, Position::Right);
    }

    #[test]
    fn client_state_roundtrips() {
        let state = ClientState {
            active: true,
            auto_activated: true,
            active_addr: Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
                4242,
            )),
            alive: true,
            rtt_ms: Some(12),
            jitter_ms: Some(2),
            loss_percent: Some(0),
            last_error: Some("timeout".to_string()),
            pairing_code: Some("482913".to_string()),
            last_pong_at: Some(1_700_000_000_123),
            unreachable_since: None,
            peer_port_closed: true,
            dns_ips: vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3))],
            ips: HashSet::from([IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))]),
            has_pressed_keys: true,
            resolving: false,
            peer_commit: Some(*b"abcd1234"),
            peer_proto_version: 1,
            peer_capabilities: 0b101,
            peer_caps_known: true,
            incoming_addr: Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)),
                51234,
            )),
            peer_incoming_caps: Some(0b101),
            peer_outgoing_caps: Some(0b011),
            peer_app_version: None,
            compatibility: PeerCompatibility::Unknown,
            latency: LinkLatency {
                rtt_p50_us: Some(2_500),
                rtt_p99_us: Some(9_000),
                probe_loss_permille: Some(4),
                ..Default::default()
            },
            peer_displays: vec![DisplayRect {
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
            }],
        };
        let decoded = json_roundtrip(state);
        assert!(decoded.auto_activated);
        assert_eq!(decoded.latency.rtt_p99_us, Some(9_000));
        assert_eq!(decoded.peer_displays[0].x, -1920);
        assert_eq!(decoded.latency.probe_loss_permille, Some(4));
        assert_eq!(decoded.latency.recv_gap_p99_us, None);
        assert_eq!(decoded.rtt_ms, Some(12));
        assert_eq!(decoded.jitter_ms, Some(2));
        assert_eq!(decoded.loss_percent, Some(0));
        assert_eq!(decoded.last_pong_at, Some(1_700_000_000_123));
        assert!(decoded.peer_port_closed);
        assert_eq!(decoded.peer_proto_version, 1);
        assert_eq!(decoded.peer_capabilities, 0b101);
    }

    #[test]
    fn client_state_from_an_older_peer_uses_defaults() {
        // Shape emitted by a build predating RTT/Hello extensions.
        let legacy = serde_json::json!({
            "active": true,
            "active_addr": null,
            "alive": false,
            "dns_ips": [],
            "ips": ["192.168.1.10"],
            "has_pressed_keys": false,
            "resolving": false,
            "peer_commit": null
        });
        let state: ClientState = serde_json::from_value(legacy).expect("legacy state");
        assert!(!state.auto_activated);
        assert_eq!(state.rtt_ms, None);
        assert_eq!(state.latency, LinkLatency::default());
        // A service predating the round-trip timestamp must not make the
        // frontend claim liveness: the field defaults to "unknown".
        assert_eq!(state.last_pong_at, None);
        assert_eq!(state.peer_proto_version, 0);
        assert_eq!(state.peer_capabilities, 0);
    }

    #[test]
    fn frontend_events_roundtrip() {
        json_roundtrip(FrontendEvent::NoSuchClient(7));
        json_roundtrip(FrontendEvent::Deleted(3));
        json_roundtrip(FrontendEvent::Error("boom".into()));
        json_roundtrip(FrontendEvent::PortChanged(4242, None));
        json_roundtrip(FrontendEvent::PortChanged(4243, Some("in use".into())));
        json_roundtrip(FrontendEvent::CaptureStatus(Status::Disabled));
        json_roundtrip(FrontendEvent::EmulationStatus(Status::Enabled));
        json_roundtrip(FrontendEvent::ConnectionAttempt {
            addr: "192.168.1.5:4242".parse().unwrap(),
            fingerprint: "aa:bb".into(),
            sas: "123456".into(),
            previous_fingerprint: Some("cc:dd".into()),
        });
        json_roundtrip(FrontendEvent::CertificateChanged {
            old_fingerprint: "cc:dd".into(),
            new_fingerprint: "aa:bb".into(),
            name: "laptop".into(),
            addr: "192.168.1.5:4242".parse().unwrap(),
            sas: "123456".into(),
        });
        json_roundtrip(FrontendEvent::Diagnostics(Diagnostics {
            capture_backend: Some("libei".into()),
            emulation_backend: Some("wlroots".into()),
            session_type: Some("wayland".into()),
            desktop: Some("GNOME".into()),
            port: 4242,
            proto_version: 1,
            capabilities: 0,
            clipboard_backend: Some("portal".into()),
            clipboard_enabled: true,
            last_connection_error: None,
            network_tuning: Some("1 ms timers".into()),
        }));
        json_roundtrip(FrontendEvent::State(
            1,
            ClientConfig::default(),
            ClientState::default(),
        ));
        json_roundtrip(FrontendEvent::ClipboardStatus(ClipboardStatus {
            enabled: true,
            backend: Some("portal".into()),
            available: true,
            applied: 3,
            detected: 4,
            last_error: None,
        }));
    }

    #[test]
    fn frontend_requests_roundtrip() {
        json_roundtrip(FrontendRequest::Activate(1, true));
        json_roundtrip(FrontendRequest::Create);
        json_roundtrip(FrontendRequest::Delete(2));
        json_roundtrip(FrontendRequest::UpdatePosition(3, Position::Bottom));
        json_roundtrip(FrontendRequest::UpdateFixIps(
            4,
            vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
        ));
        json_roundtrip(FrontendRequest::AuthorizeKey("pc".into(), "fp".into()));
        json_roundtrip(FrontendRequest::AuthorizeDevice {
            fingerprint: "fp".into(),
            name: "pc".into(),
            position: Position::Right,
        });
        json_roundtrip(FrontendRequest::EnableCapture);
        json_roundtrip(FrontendRequest::SaveConfiguration);
        json_roundtrip(FrontendRequest::SetClipboardEnabled(true));
        json_roundtrip(FrontendRequest::Shutdown);
    }

    #[test]
    fn clipboard_status_summary_covers_every_state() {
        assert_eq!(ClipboardStatus::default().summary(), "disabled");
        let unavailable = ClipboardStatus {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(unavailable.summary(), "backend unavailable");
        let ok = ClipboardStatus {
            enabled: true,
            available: true,
            backend: Some("portal".into()),
            applied: 7,
            ..Default::default()
        };
        assert_eq!(ok.summary(), "portal · 7 received · 0 local");
        let both = ClipboardStatus {
            detected: 3,
            ..ok.clone()
        };
        assert_eq!(both.summary(), "portal · 7 received · 3 local");
        let failed = ClipboardStatus {
            last_error: Some("permission denied".into()),
            ..ok
        };
        assert!(failed.summary().contains("permission denied"));
    }

    #[test]
    fn diagnostics_default_is_serializable() {
        let decoded = json_roundtrip(Diagnostics::default());
        assert_eq!(decoded.port, 0);
        assert!(decoded.capture_backend.is_none());
    }

    #[test]
    fn client_config_defaults() {
        let config = ClientConfig::default();
        assert_eq!(config.port, DEFAULT_PORT);
        assert_eq!(config.pos, Position::Left);
        assert!(config.hostname.is_none());
        assert!(config.fix_ips.is_empty());
    }

    #[test]
    fn default_port_matches_the_documented_value() {
        assert_eq!(DEFAULT_PORT, 4242);
    }
}

#[cfg(all(test, unix))]
mod ipc_tests {
    use super::*;
    use futures::StreamExt;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    fn json_roundtrip<T>(value: T) -> T
    where
        T: Serialize + DeserializeOwned,
    {
        let encoded = serde_json::to_value(&value).expect("serialize");
        let decoded: T = serde_json::from_value(encoded.clone()).expect("deserialize");
        let re_encoded = serde_json::to_value(&decoded).expect("re-serialize");
        assert_eq!(encoded, re_encoded);
        decoded
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn socket_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("lan-mouse-ipc-tests");
        std::fs::create_dir_all(&dir).expect("test dir");
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        dir.join(format!("{}-{id}-{name}.sock", std::process::id()))
    }

    #[tokio::test]
    async fn service_and_frontend_exchange_json_lines() {
        let path = socket_path("roundtrip");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let (mut reader, mut writer) = connect_async_at(&path, Some(Duration::from_secs(2)))
            .await
            .expect("connect");

        writer
            .request(FrontendRequest::Enumerate())
            .await
            .expect("request");

        let mut saw_enumerate = false;
        for _ in 0..5 {
            let request = tokio::time::timeout(Duration::from_secs(5), listener.next())
                .await
                .expect("timed out waiting for request")
                .expect("listener closed");
            // The listener emits a synthetic `Sync` when a frontend connects.
            if matches!(request, Ok(FrontendRequest::Enumerate())) {
                saw_enumerate = true;
                break;
            }
        }
        assert!(saw_enumerate, "the request never reached the service");

        listener
            .broadcast(FrontendEvent::PortChanged(4242, None))
            .await;
        let event = tokio::time::timeout(Duration::from_secs(5), reader.next())
            .await
            .expect("timed out waiting for event")
            .expect("reader closed");
        assert!(matches!(event, Ok(FrontendEvent::PortChanged(4242, None))));

        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    /// `cli shutdown` (or a tray's Quit) sends its request and closes at once,
    /// while the service writes the full sync every new frontend gets. That
    /// write fails on the closed socket; the request already sent must still
    /// be read, or Quit does nothing.
    #[tokio::test]
    async fn a_request_sent_just_before_closing_is_not_lost() {
        let path = socket_path("send-and-close");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let (reader, mut writer) = connect_async_at(&path, Some(Duration::from_secs(2)))
            .await
            .expect("connect");
        writer
            .request(FrontendRequest::Shutdown)
            .await
            .expect("request");
        drop((reader, writer));

        let first = tokio::time::timeout(Duration::from_secs(5), listener.next())
            .await
            .expect("timed out waiting for the connect sync")
            .expect("listener closed");
        assert!(matches!(first, Ok(FrontendRequest::Sync)));
        // the full sync: written to a frontend that is gone
        for _ in 0..10 {
            if listener.frontend_count() == 0 {
                break;
            }
            listener
                .broadcast(FrontendEvent::PortChanged(4242, None))
                .await;
        }
        assert_eq!(listener.frontend_count(), 0, "the write never failed");

        let request = tokio::time::timeout(Duration::from_secs(5), listener.next())
            .await
            .expect("the request sent before closing was lost")
            .expect("listener closed");
        assert!(matches!(request, Ok(FrontendRequest::Shutdown)));

        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn a_second_listener_on_the_same_path_is_rejected() {
        let path = socket_path("duplicate");
        let first = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("first listener");
        let second = AsyncFrontendListener::new_at(path.clone()).await;
        assert!(matches!(
            second,
            Err(IpcListenerCreationError::AlreadyRunning)
        ));
        drop(first);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn connecting_to_a_missing_socket_times_out() {
        let path = socket_path("missing");
        let result = connect_async_at(&path, Some(Duration::from_millis(200))).await;
        assert!(matches!(result, Err(ConnectionError::Timeout)));
    }

    #[tokio::test]
    async fn stale_socket_file_is_replaced() {
        let path = socket_path("stale");
        // Simulate a crash that left the socket file behind.
        std::fs::write(&path, b"").expect("stale socket file");
        let listener = AsyncFrontendListener::new_at(path.clone()).await;
        assert!(listener.is_ok(), "stale socket must be cleaned up");
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn capabilities_parse_and_summarise() {
        assert_eq!(
            Capabilities::from_names("pointer,keyboard").expect("parse"),
            Capabilities(Capabilities::POINTER.0 | Capabilities::KEYBOARD.0)
        );
        assert_eq!(
            Capabilities::from_names("mouse, keys, clipboard").expect("parse"),
            Capabilities(
                Capabilities::POINTER.0 | Capabilities::KEYBOARD.0 | Capabilities::CLIPBOARD.0
            )
        );
        assert_eq!(
            Capabilities::from_names("all").expect("parse"),
            Capabilities::ALL
        );
        assert_eq!(Capabilities::from_names("nonsense"), None);
        assert_eq!(
            Capabilities::ALL.names(),
            vec!["pointer", "keyboard", "clipboard"]
        );
        assert_eq!(Capabilities::NONE.summary(), "none");
        assert!(Capabilities::ALL.contains(Capabilities::CLIPBOARD));
        assert!(!Capabilities::NONE.intersects(Capabilities::POINTER));
    }

    #[test]
    fn clipboard_capabilities_split_read_and_write() {
        let legacy = Capabilities::CLIPBOARD;
        assert!(legacy.allows_clipboard_read());
        assert!(legacy.allows_clipboard_write());

        let read_only = Capabilities::CLIPBOARD_READ;
        assert!(read_only.allows_clipboard_read());
        assert!(!read_only.allows_clipboard_write());

        let write_only = Capabilities::CLIPBOARD_WRITE;
        assert!(!write_only.allows_clipboard_read());
        assert!(write_only.allows_clipboard_write());

        assert_eq!(
            Capabilities::from_names("clipboard-read")
                .expect("parse")
                .names(),
            vec!["clipboard-read"]
        );
        assert_eq!(
            Capabilities::from_names("pointer,clipboard-write")
                .expect("parse")
                .names(),
            vec!["pointer", "clipboard-write"]
        );
        assert!(Capabilities::ALL.allows_clipboard_read());
        assert!(Capabilities::ALL.allows_clipboard_write());
    }

    #[test]
    fn direction_policy_serialisation_roundtrips() {
        let policy = DirectionPolicy {
            allowed: true,
            capabilities: Capabilities(Capabilities::POINTER.0 | Capabilities::CLIPBOARD.0),
        };
        let decoded = json_roundtrip(policy);
        assert_eq!(decoded, policy);
        assert!(decoded.allows(Capabilities::POINTER));
        assert!(!decoded.allows(Capabilities::KEYBOARD));
        assert!(decoded.allows_input());
        assert!(!DirectionPolicy::deny().allows_input());
        assert!(decoded.grants_anything());
        assert!(DirectionPolicy::allow_all().grants_anything());
        assert!(!DirectionPolicy::deny().grants_anything());
        assert!(
            !DirectionPolicy {
                allowed: true,
                capabilities: Capabilities::NONE,
            }
            .grants_anything(),
            "connect-only directions do not need a link"
        );
        assert!(!DirectionPolicy::default().allowed, "default is deny");
    }

    #[test]
    fn device_and_pending_views_roundtrip() {
        let device = DeviceView {
            fingerprint: "aa:bb".into(),
            name: "laptop".into(),
            position: Position::Right,
            addresses: vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2))],
            port: DEFAULT_PORT,
            incoming: DirectionPolicy {
                allowed: true,
                capabilities: Capabilities::KEYBOARD,
            },
            outgoing: DirectionPolicy::deny(),
            active: true,
            connected: true,
            source: "manual".into(),
        };
        assert_eq!(json_roundtrip(device.clone()), device);

        let pending = PendingView {
            fingerprint: "cc:dd".into(),
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3)), 4242),
            name: Some("desktop".into()),
            sas: "654321".into(),
            previous_fingerprint: Some("ee:ff".into()),
            first_seen: 1,
            last_seen: 2,
            attempts: 3,
        };
        assert_eq!(json_roundtrip(pending.clone()), pending);
    }

    #[test]
    fn policy_export_and_import_roundtrip() {
        json_roundtrip(FrontendEvent::PolicyExport { json: "{}".into() });
        json_roundtrip(FrontendRequest::ExportPolicy);
        let request = FrontendRequest::ImportPolicy {
            json: "{\"devices\":[]}".into(),
        };
        assert_eq!(json_roundtrip(request.clone()), request);
    }

    #[test]
    fn history_entries_and_requests_roundtrip() {
        let entry = HistoryEntry {
            ts: 1_790_000_000,
            event: "grant_created".into(),
            fingerprint: Some("aa:bb".into()),
            name: Some("laptop".into()),
            addr: Some("10.0.0.2:4242".into()),
            detail: Some("source=manual incoming=[pointer]".into()),
        };
        assert_eq!(json_roundtrip(entry.clone()), entry);
        let request = FrontendRequest::ListHistory { limit: 25 };
        assert_eq!(json_roundtrip(request.clone()), request);
    }

    #[test]
    fn address_rule_views_and_requests_roundtrip() {
        let rule = AddressRuleView {
            address: "10.0.0.0/24".into(),
            incoming: DirectionPolicy {
                allowed: true,
                capabilities: Capabilities::CLIPBOARD,
            },
            outgoing: DirectionPolicy::deny(),
            broad: true,
        };
        assert_eq!(json_roundtrip(rule.clone()), rule);

        let requests = vec![
            FrontendRequest::AddAddressRule {
                address: "10.0.0.0/24".into(),
                incoming: DirectionPolicy::allow_all(),
                outgoing: DirectionPolicy::deny(),
            },
            FrontendRequest::ListAddressRules,
        ];
        for request in requests {
            assert_eq!(json_roundtrip(request.clone()), request);
        }
    }

    #[test]
    fn permission_requests_roundtrip() {
        let requests = vec![
            FrontendRequest::ListDevices,
            FrontendRequest::ListPending,
            FrontendRequest::SetDevicePolicy {
                fingerprint: "aa".into(),
                incoming: DirectionPolicy::allow_all(),
                outgoing: DirectionPolicy::deny(),
            },
            FrontendRequest::RenameDevice {
                fingerprint: "aa".into(),
                name: "new name".into(),
            },
            FrontendRequest::RevokeDevice {
                fingerprint: "aa".into(),
                disconnect: true,
            },
            FrontendRequest::RespondPending {
                fingerprint: "bb".into(),
                accept: true,
                name: Some("peer".into()),
                position: Some(Position::Bottom),
                incoming: Some(DirectionPolicy::allow_all()),
                outgoing: Some(DirectionPolicy::deny()),
            },
            FrontendRequest::DenyDevice {
                fingerprint: "cc".into(),
                expires_in: Some(3600),
            },
            FrontendRequest::GrantSession {
                fingerprint: "dd".into(),
                name: Some("visitor".into()),
                position: Some(Position::Left),
                incoming: DirectionPolicy {
                    allowed: true,
                    capabilities: Capabilities::KEYBOARD,
                },
            },
        ];
        for request in requests {
            assert_eq!(json_roundtrip(request.clone()), request);
        }
    }

    // ---- hardening regression tests: framing, caps, lifecycle ----

    /// Encode a request as one JSON line.
    fn request_line(request: &FrontendRequest) -> Vec<u8> {
        let mut line = serde_json::to_vec(request).expect("serialize request");
        line.push(b'\n');
        line
    }

    async fn raw_connect(path: &std::path::Path) -> tokio::net::UnixStream {
        tokio::net::UnixStream::connect(path)
            .await
            .expect("raw frontend connect")
    }

    async fn write_raw(stream: &mut tokio::net::UnixStream, bytes: &[u8]) {
        use tokio::io::AsyncWriteExt as _;
        stream.write_all(bytes).await.expect("write raw");
        stream.flush().await.expect("flush raw");
    }

    /// Read listener requests until `predicate` matches, panicking on timeout.
    async fn wait_for_request(
        listener: &mut AsyncFrontendListener,
        mut predicate: impl FnMut(&FrontendRequest) -> bool,
    ) -> FrontendRequest {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for a request");
            match tokio::time::timeout(remaining, listener.next()).await {
                Ok(Some(Ok(request))) if predicate(&request) => return request,
                Ok(Some(Ok(_))) | Ok(Some(Err(_))) => continue,
                Ok(None) => panic!("listener closed"),
                Err(_) => panic!("timed out waiting for a request"),
            }
        }
    }

    /// Poll the listener until `predicate` holds (drives accepts and cleanup
    /// without requiring any particular item to be produced).
    async fn drive_until(
        listener: &mut AsyncFrontendListener,
        mut predicate: impl FnMut(&AsyncFrontendListener) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !predicate(listener) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out driving the listener");
            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(20)), listener.next())
                .await;
        }
    }

    #[tokio::test]
    async fn unix_socket_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let path = socket_path("perms");
        let listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "the IPC socket must not be group/world accessible"
        );
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn malformed_json_line_does_not_kill_the_connection() {
        let path = socket_path("badjson");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let mut raw = raw_connect(&path).await;
        // a frontend first (the first line must be JSON), then a bad line
        write_raw(&mut raw, &request_line(&FrontendRequest::ListDevices)).await;
        write_raw(&mut raw, b"this is not json\n").await;
        write_raw(&mut raw, &request_line(&FrontendRequest::Enumerate())).await;

        // The decode error is surfaced to the service (which logs it) ...
        let error = wait_for_event(&mut listener, |result| {
            matches!(result, Err(IpcError::Json(_)))
        })
        .await;
        assert!(matches!(error, Err(IpcError::Json(_))));
        // ...and the next line from the same connection is still consumed.
        wait_for_request(&mut listener, |request| {
            matches!(request, FrontendRequest::Enumerate())
        })
        .await;
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    /// Read listener items until the predicate matches.
    async fn wait_for_event(
        listener: &mut AsyncFrontendListener,
        mut predicate: impl FnMut(&Result<FrontendRequest, IpcError>) -> bool,
    ) -> Result<FrontendRequest, IpcError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for a listener item"
            );
            match tokio::time::timeout(remaining, listener.next()).await {
                Ok(Some(item)) if predicate(&item) => return item,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("listener closed"),
                Err(_) => panic!("timed out waiting for a listener item"),
            }
        }
    }

    #[tokio::test]
    async fn partial_frame_is_assembled_until_the_newline_arrives() {
        let path = socket_path("partial");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let mut raw = raw_connect(&path).await;
        let line = request_line(&FrontendRequest::Enumerate());
        let split = line.len() / 2;
        write_raw(&mut raw, &line[..split]).await;
        // Nothing may be decoded before the newline arrives (the synthetic
        // Sync for the new connection is the only allowed item).
        if let Ok(Some(Ok(request))) =
            tokio::time::timeout(Duration::from_millis(100), listener.next()).await
        {
            assert!(
                matches!(request, FrontendRequest::Sync),
                "a partial line must not be decoded early"
            );
        }
        write_raw(&mut raw, &line[split..]).await;
        wait_for_request(&mut listener, |request| {
            matches!(request, FrontendRequest::Enumerate())
        })
        .await;
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    /// A web page can make the browser POST to the loopback IPC port
    /// (Windows): the HTTP header lines are not requests, but the body can
    /// carry one, e.g. authorizing an attacker's certificate. The first line
    /// of a connection must be a JSON message, so such a connection is closed
    /// before its body is read.
    #[tokio::test]
    async fn an_http_request_cannot_smuggle_a_command_in_its_body() {
        use tokio::io::AsyncReadExt as _;

        let path = socket_path("http");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let mut attacker = raw_connect(&path).await;
        let body = request_line(&FrontendRequest::AuthorizeKey(
            "evil".to_string(),
            "AA:BB".to_string(),
        ));
        let mut request = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1:5252\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(&body);
        write_raw(&mut attacker, &request).await;

        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while let Ok(Some(item)) = tokio::time::timeout_at(deadline, listener.next()).await {
            if let Ok(request) = item {
                assert!(
                    !matches!(request, FrontendRequest::AuthorizeKey(..)),
                    "a command smuggled in an HTTP body was accepted"
                );
            }
        }
        // and the connection was dropped
        let mut buf = [0u8; 64];
        let read = tokio::time::timeout(Duration::from_secs(2), attacker.read(&mut buf)).await;
        assert!(
            matches!(read, Ok(Ok(0)) | Ok(Err(_))),
            "connection still open: {read:?}"
        );

        // a real frontend still works, unknown later lines included
        let mut good = raw_connect(&path).await;
        write_raw(&mut good, &request_line(&FrontendRequest::ListDevices)).await;
        write_raw(&mut good, b"{\"SomeFutureRequest\":1}\n").await;
        write_raw(&mut good, &request_line(&FrontendRequest::Enumerate())).await;
        wait_for_request(&mut listener, |request| {
            matches!(request, FrontendRequest::Enumerate())
        })
        .await;
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn invalid_utf8_line_closes_only_that_connection() {
        use tokio::io::AsyncReadExt as _;

        let path = socket_path("utf8");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let mut bad = raw_connect(&path).await;
        let mut good = raw_connect(&path).await;
        write_raw(&mut bad, b"\xff\xfe not utf8\n").await;
        write_raw(&mut good, &request_line(&FrontendRequest::ListDevices)).await;

        wait_for_request(&mut listener, |request| {
            matches!(request, FrontendRequest::ListDevices)
        })
        .await;
        drive_until(&mut listener, |listener| listener.frontend_count() == 1).await;
        assert_eq!(
            listener.frontend_count(),
            1,
            "the broken connection is gone"
        );
        // One more poll lets `SelectAll` drop the finished stream, which closes
        // the underlying socket.
        let _ = tokio::time::timeout(Duration::from_millis(50), listener.next()).await;

        // The broken peer observes a clean EOF; the healthy peer stays open.
        let mut buf = [0u8; 16];
        let read = tokio::time::timeout(Duration::from_secs(5), bad.read(&mut buf))
            .await
            .expect("timeout waiting for EOF")
            .expect("read");
        assert_eq!(read, 0, "the broken frontend must see EOF");
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn oversized_line_closes_only_that_connection() {
        use tokio::io::AsyncWriteExt as _;

        let path = socket_path("oversize");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let bad = raw_connect(&path).await;
        let mut good = raw_connect(&path).await;
        write_raw(&mut good, &request_line(&FrontendRequest::ListDevices)).await;

        // One oversized line with no newline: the writer runs in the
        // background because the service stops reading once the cap is hit.
        let mut bad_stream = bad;
        let writer = tokio::spawn(async move {
            let oversized = vec![b'x'; crate::listen::MAX_MESSAGE_LINE + 16];
            let _ = bad_stream.write_all(&oversized).await;
            let _ = bad_stream.flush().await;
            bad_stream
        });

        wait_for_request(&mut listener, |request| {
            matches!(request, FrontendRequest::ListDevices)
        })
        .await;
        drive_until(&mut listener, |listener| listener.frontend_count() == 1).await;
        assert_eq!(
            listener.frontend_count(),
            1,
            "only the oversized connection is dropped"
        );
        let _bad = writer.await.expect("writer task");
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn frontend_connection_cap_is_enforced_and_recoverable() {
        let path = socket_path("cap");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let cap = crate::listen::MAX_FRONTENDS;
        let mut clients = Vec::new();
        for expected in 1..=cap {
            clients.push(raw_connect(&path).await);
            drive_until(&mut listener, |listener| {
                listener.frontend_count() == expected
            })
            .await;
        }
        assert_eq!(listener.frontend_count(), cap);

        // One more connection is rejected instead of growing the fd/thread
        // usage without bound.
        let extra = raw_connect(&path).await;
        let _ = tokio::time::timeout(Duration::from_millis(100), listener.next()).await;
        assert_eq!(listener.frontend_count(), cap, "the cap must hold");
        drop(extra);

        // Freeing a slot lets a new frontend in again.
        drop(clients.remove(0));
        drive_until(&mut listener, |listener| {
            listener.frontend_count() == cap - 1
        })
        .await;
        let mut fresh = raw_connect(&path).await;
        write_raw(&mut fresh, &request_line(&FrontendRequest::ListDevices)).await;
        wait_for_request(&mut listener, |request| {
            matches!(request, FrontendRequest::ListDevices)
        })
        .await;
        assert_eq!(listener.frontend_count(), cap);
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn broadcast_reaches_every_connected_frontend() {
        let path = socket_path("broadcast");
        let mut listener = AsyncFrontendListener::new_at(path.clone())
            .await
            .expect("listener");
        let (mut first, _first_writer) = connect_async_at(&path, Some(Duration::from_secs(2)))
            .await
            .expect("first frontend");
        let (mut second, _second_writer) = connect_async_at(&path, Some(Duration::from_secs(2)))
            .await
            .expect("second frontend");
        drive_until(&mut listener, |listener| listener.frontend_count() == 2).await;

        listener
            .broadcast(FrontendEvent::PortChanged(4242, None))
            .await;
        for reader in [&mut first, &mut second] {
            let event = reader
                .next_event(Some(Duration::from_secs(5)))
                .await
                .expect("io")
                .expect("event");
            assert!(matches!(event, FrontendEvent::PortChanged(4242, None)));
        }
        drop(listener);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn async_reader_skips_unknown_events_and_times_out() {
        use tokio::io::AsyncWriteExt as _;

        let path = socket_path("async-reader");
        let server = tokio::net::UnixListener::bind(&path).expect("raw server");
        let (mut reader, _writer) = connect_async_at(&path, Some(Duration::from_secs(2)))
            .await
            .expect("connect");
        let (mut stream, _) = server.accept().await.expect("accept");

        // No data yet: a missing answer must time out instead of hanging.
        assert!(
            reader
                .next_event(Some(Duration::from_millis(50)))
                .await
                .expect("io")
                .is_none()
        );

        stream
            .write_all(b"{\"SomeFutureEvent\":{\"unknown\":true}}\n")
            .await
            .expect("write unknown event");
        stream
            .write_all(b"{\"PortChanged\":[4242,null]}\n")
            .await
            .expect("write known event");
        let event = reader
            .next_event(Some(Duration::from_secs(5)))
            .await
            .expect("io")
            .expect("event");
        assert!(matches!(event, FrontendEvent::PortChanged(4242, None)));
        drop(stream);
        drop(server);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn compatibility_rejects_protocol_and_major_mismatches() {
        let local = AppVersion::new(0, 2, 15);
        assert!(matches!(
            evaluate_compatibility(1, 2, local, Some(local), "local", Some("local"), false),
            PeerCompatibility::Incompatible { .. }
        ));
        assert!(matches!(
            evaluate_compatibility(
                1,
                1,
                local,
                Some(AppVersion::new(1, 0, 0)),
                "local",
                Some("local"),
                false
            ),
            PeerCompatibility::Incompatible { .. }
        ));
    }

    #[test]
    fn compatibility_warns_on_minor_build_and_legacy_differences() {
        let local = AppVersion::new(0, 2, 15);
        assert!(
            evaluate_compatibility(
                1,
                1,
                local,
                Some(AppVersion::new(0, 3, 0)),
                "local",
                Some("local"),
                false
            )
            .warning()
            .is_some()
        );
        assert!(
            evaluate_compatibility(1, 1, local, Some(local), "local", Some("peer"), false)
                .warning()
                .is_some()
        );
        assert!(
            evaluate_compatibility(1, 1, local, None, "local", None, false)
                .warning()
                .is_some()
        );
        assert_eq!(
            evaluate_compatibility(1, 1, local, Some(local), "same", Some("same"), false),
            PeerCompatibility::Compatible
        );
    }

    #[test]
    fn strict_compatibility_blocks_version_build_and_legacy_differences() {
        let local = AppVersion::new(0, 2, 15);
        for compatibility in [
            evaluate_compatibility(
                1,
                1,
                local,
                Some(AppVersion::new(0, 2, 14)),
                "local",
                Some("local"),
                true,
            ),
            evaluate_compatibility(1, 1, local, Some(local), "local", Some("peer"), true),
            evaluate_compatibility(1, 1, local, None, "local", None, true),
        ] {
            assert!(
                compatibility.incompatible(),
                "strict mode must reject every difference: {compatibility:?}"
            );
        }
    }
}
