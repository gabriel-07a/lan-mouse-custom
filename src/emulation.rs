use crate::config::local_commit;
use crate::devices::DeviceStore;
use crate::handoff_trace;
use crate::listen::{LanMouseListener, ListenEvent, ListenerCommand, ListenerCreationError};
use futures::{FutureExt, StreamExt};
use input_emulation::{EmulationHandle, InputEmulation, InputEmulationError, PointerEdge};
use input_event::{Event, KeyboardEvent, PointerEvent};
use lan_mouse_proto::clipboard::ClipboardFrame;
use lan_mouse_proto::{CAPABILITIES, PROTO_VERSION, Position, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use std::{
    cell::Cell,
    collections::HashMap,
    net::SocketAddr,
    rc::Rc,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::{
    select,
    sync::mpsc::UnboundedReceiver,
    task::{JoinHandle, spawn_local},
};

/// How long the listening side tolerates silence (no ping, no input) before
/// it releases held keys and tears the emulation handle down. Wide enough
/// to survive Wi-Fi jitter and a couple of lost pings.
const EMULATION_TIMEOUT: Duration = Duration::from_secs(3);

/// Minimal listener surface used by the emulation task.
///
/// Boxed so tests can inject `ListenEvent`s and capture replies without a real
/// DTLS/UDP listener; production uses [`LanMouseListener`].
#[async_trait::async_trait(?Send)]
pub(crate) trait ListenerPort {
    async fn next(&mut self) -> Option<ListenEvent>;
    async fn reply(&self, addr: SocketAddr, event: ProtoEvent);
    async fn reply_raw(&self, addr: SocketAddr, bytes: &[u8]);
    async fn get_certificate_fingerprint(&self, addr: SocketAddr) -> Option<String>;
    async fn disconnect(&self, addr: SocketAddr);
    async fn disconnect_fingerprint(&self, fingerprint: &str) -> Vec<SocketAddr>;
    fn request_port_change(&mut self, port: u16);
    async fn port_changed(&mut self) -> Result<u16, ListenerCreationError>;
    async fn terminate(&mut self);
}

#[async_trait::async_trait(?Send)]
impl ListenerPort for LanMouseListener {
    async fn next(&mut self) -> Option<ListenEvent> {
        StreamExt::next(self).await
    }

    async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
        LanMouseListener::reply(self, addr, event).await;
    }

    async fn reply_raw(&self, addr: SocketAddr, bytes: &[u8]) {
        LanMouseListener::reply_raw(self, addr, bytes).await;
    }

    async fn get_certificate_fingerprint(&self, addr: SocketAddr) -> Option<String> {
        LanMouseListener::get_certificate_fingerprint(self, addr).await
    }

    async fn disconnect(&self, addr: SocketAddr) {
        LanMouseListener::disconnect(self, addr).await;
    }

    async fn disconnect_fingerprint(&self, fingerprint: &str) -> Vec<SocketAddr> {
        LanMouseListener::disconnect_fingerprint(self, fingerprint).await
    }

    fn request_port_change(&mut self, port: u16) {
        LanMouseListener::request_port_change(self, port);
    }

    async fn port_changed(&mut self) -> Result<u16, ListenerCreationError> {
        LanMouseListener::port_changed(self).await
    }

    async fn terminate(&mut self) {
        LanMouseListener::terminate(self).await;
    }
}

/// emulation handling events received from a listener
pub(crate) struct Emulation {
    task: JoinHandle<()>,
    request_tx: Sender<EmulationRequest>,
    event_rx: Receiver<EmulationEvent>,
    selected_backend: Rc<Cell<Option<input_emulation::Backend>>>,
    reply_tx: Sender<ListenerCommand>,
}

pub(crate) enum EmulationEvent {
    Connected {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// a peer was auto-authorized (address rule or pairing window)
    AutoAuthorized {
        addr: SocketAddr,
        fingerprint: String,
        /// the pairing window accepted this peer (single use)
        from_pairing: bool,
        /// permissions granted by the address rule that adopted the device
        incoming: lan_mouse_ipc::DirectionPolicy,
        outgoing: lan_mouse_ipc::DirectionPolicy,
    },
    ConnectionAttempt {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// new connection
    Entered {
        /// address of the connection
        addr: SocketAddr,
        /// position of the connection
        pos: lan_mouse_ipc::Position,
        /// certificate fingerprint of the connection
        fingerprint: String,
    },
    /// connection closed
    Disconnected {
        addr: SocketAddr,
        /// the device, when this was its last open session
        gone: Option<String>,
    },
    /// the port of the listener has changed
    PortChanged(Result<u16, ListenerCreationError>),
    /// emulation was disabled
    EmulationDisabled,
    /// emulation was enabled
    EmulationEnabled,
    /// capture should be released
    ReleaseNotify,
    /// The remote pointer was pushed past one of our screen edges, detected by
    /// the emulation backend that injects the peer's input. The peer must
    /// release its capture so the cursor can come back (return hand-off).
    EdgeReturn {
        pos: lan_mouse_ipc::Position,
        /// Normalised position along the edge where the remote pointer exited.
        along: Option<f32>,
    },
    /// The peer driving this machine released its capture (`Leave`). Its
    /// incoming capture zones can be dropped and, once no session is left, the
    /// local capture may resume.
    PeerLeft {
        addr: SocketAddr,
        fingerprint: String,
    },
    /// peer sent us a Hello with its build commit hash. Used to
    /// populate `client_manager.peer_commit` from the listen side
    /// too — without this, peer-version visibility silently fails
    /// whenever the outgoing connection in the *other* direction is
    /// broken (one-way setups, asymmetric NAT, peer's TCP listener
    /// down). The connect-side path stays as the primary source;
    /// this is the defensive fallback.
    PeerHello {
        addr: SocketAddr,
        commit: [u8; 8],
        proto_version: u8,
        capabilities: u32,
        app_version: Option<lan_mouse_proto::AppVersion>,
    },
    /// A peer announced the permissions it grants to this machine
    /// (incoming_caps) and expects to use here (outgoing_caps).
    PeerPermissions {
        addr: SocketAddr,
        fingerprint: String,
        incoming_caps: u8,
        outgoing_caps: u8,
    },
    /// A peer revoked the permission grants of its session.
    PeerAuthRevoked { addr: SocketAddr, reason: u8 },
    /// Interval between consecutive motion events received from a peer while
    /// its pointer is moving (percentiles in microseconds), published at most
    /// once per second while the values change.
    InputCadence {
        addr: SocketAddr,
        p50_us: Option<u32>,
        p99_us: Option<u32>,
    },
    /// A peer reported its keyboard lock state on an incoming connection.
    RemoteLocks {
        addr: SocketAddr,
        locks: crate::lock_sync::Locks,
    },
    /// A peer sent part of its monitor layout on an incoming connection.
    RemoteDisplay {
        addr: SocketAddr,
        part: crate::edge_map::DisplayPart,
    },
    /// A peer asked for this PC's diagnostic logs, on an incoming connection.
    LogRequest { addr: SocketAddr, serial: u32 },
    /// Diagnostic log frame from a peer, on an incoming connection.
    LogFrame {
        addr: SocketAddr,
        frame: lan_mouse_proto::clipboard::ClipboardFrame,
    },
    /// A peer said where it placed this PC, on an incoming connection.
    RemotePlacement {
        addr: SocketAddr,
        placement: crate::edge_map::Placement,
    },
}

/// Forget the session at `addr`; returns its device when no other session of
/// it is open (a reconnect can open the new one before the old one closes).
fn take_last_session(
    fingerprints: &mut HashMap<SocketAddr, String>,
    addr: SocketAddr,
) -> Option<String> {
    let fingerprint = fingerprints.remove(&addr)?;
    (!fingerprints.values().any(|other| *other == fingerprint)).then_some(fingerprint)
}

/// Addresses of every live incoming session of \`fingerprint\`.
///
/// Used by revoke/deny-with-disconnect: a peer's session must be closed by its
/// certificate identity, not only when a capture zone already exists (peers
/// that are connected but not currently controlling this machine have no zone
/// in the service). Kept pure so the identity matching is unit-tested.
fn session_addrs_for_fingerprint(
    fingerprints: &HashMap<SocketAddr, String>,
    fingerprint: &str,
) -> Vec<SocketAddr> {
    let mut addrs: Vec<SocketAddr> = fingerprints
        .iter()
        .filter(|(_, fp)| fp.as_str() == fingerprint)
        .map(|(addr, _)| *addr)
        .collect();
    addrs.sort();
    addrs
}

/// Pseudo peer address of locally injected lock keys (lock sync). No real
/// connection uses the unspecified address with port 0.
const LOCK_SYNC_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), 0);

enum EmulationRequest {
    Reenable,
    Release(SocketAddr, u32, Option<f32>),
    /// close an active incoming connection (device revoked): also tells the
    /// peer this was an explicit user disconnect so it stops reconnecting
    Disconnect(SocketAddr),
    /// close an active incoming connection without the explicit-disconnect
    /// signal: the peer's own watchdog resets its capture. Used when a return
    /// hand-off cannot be confirmed (a lost datagram must not force the user
    /// to re-enable the device on the other machine).
    CloseSession(SocketAddr),
    /// close every live incoming session of a device identity (revoke/deny
    /// with disconnect), including sessions that never registered a capture
    /// zone
    DisconnectFingerprint(String),
    /// Create the (possibly portal-backed) emulation backend as soon as a peer
    /// session exists, instead of waiting for the first input. Idempotent.
    WarmUp,
    /// The peer no longer drives this machine.
    RemoteLeave,
    /// Update the absolute-pointer sensitivity (percent).
    SetAbsoluteSensitivity(u16),
    /// Whether a drag the peer drives here holds at the return edge
    /// (`drag_across = "hold"`).
    SetDragHolds(bool),
    /// Send this machine's keyboard lock state to an incoming peer.
    SendLocks(SocketAddr, crate::lock_sync::Locks),
    /// send extension events (monitor layout, placement) to the incoming
    /// peer; the caller checked its capabilities
    SendEvents(SocketAddr, Vec<ProtoEvent>),
    /// Inject a press and release of each of these keys locally (lock sync).
    TapKeys(Vec<u32>),
    /// Walk the local pointer into this edge (hotkey / "go to" on a desktop
    /// that only starts a capture at its edge barrier).
    PushPointer(input_capture::Position),
    /// let go of these mouse buttons on this machine (a drag ended at the edge)
    ReleaseButtons(Vec<u32>),
    /// The capture began (or the user went home): stop walking the pointer.
    StopPointerPush,
    ChangePort(u16),
    Terminate,
}

/// Backends without edge-return support drop the notifier sender, closing the
/// channel. The emulation loop must not poll `recv()` once that happens: a
/// closed unbounded receiver returns `Ready(None)` immediately forever and
/// would spin a CPU core at 100% (Linux/macOS/Dummy backends).
fn edge_return_notifier_active(rx: &UnboundedReceiver<(PointerEdge, Option<f32>)>) -> bool {
    !rx.is_closed()
}

/// Builds an emulation backend in place of the OS selection (desk simulator).
///
/// Called every time the lazily created backend is (re)started, exactly like
/// [`InputEmulation::new_with_portal`] is for OS backends.
pub(crate) type EmulationFactory = Rc<dyn Fn() -> InputEmulation>;

impl Emulation {
    /// OS backend only; the service uses [`Self::with_factory`].
    #[cfg(test)]
    pub(crate) fn new(
        backend: Option<input_emulation::Backend>,
        listener: LanMouseListener,
        clipboard_tx: Sender<(std::net::SocketAddr, ClipboardFrame)>,
        devices: Option<Arc<RwLock<DeviceStore>>>,
    ) -> Self {
        Self::with_factory(
            backend,
            None,
            listener,
            clipboard_tx,
            devices,
            Default::default(),
        )
    }

    /// Like [`Emulation::new`]; a `custom_backend` replaces the OS backend.
    pub(crate) fn with_factory(
        backend: Option<input_emulation::Backend>,
        custom_backend: Option<EmulationFactory>,
        listener: LanMouseListener,
        clipboard_tx: Sender<(std::net::SocketAddr, ClipboardFrame)>,
        devices: Option<Arc<RwLock<DeviceStore>>>,
        last_injected: crate::capture::LastInjected,
    ) -> Self {
        let selected_backend: Rc<Cell<Option<input_emulation::Backend>>> = Default::default();
        let emulation_proxy =
            EmulationProxy::with_factory(backend, custom_backend, selected_backend.clone());
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let (reply_tx, reply_rx) = channel();
        let emulation_task = ListenTask {
            listener: Box::new(listener),
            emulation_proxy,
            request_rx,
            event_tx,
            clipboard_tx,
            reply_rx,
            devices,
            fingerprints: Default::default(),
            peer_caps: Default::default(),
            last_injected,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            task,
            request_tx,
            event_rx,
            selected_backend,
            reply_tx,
        }
    }

    /// Handle used by the clipboard task to reply on incoming connections.
    pub(crate) fn reply_handle(&self) -> Sender<ListenerCommand> {
        self.reply_tx.clone()
    }

    /// The emulation backend that was actually selected, once initialized.
    pub(crate) fn backend(&self) -> Option<input_emulation::Backend> {
        self.selected_backend.get()
    }

    /// Ask the peer at `addr` to release its capture (return hand-off).
    ///
    /// A non-zero `serial` marks the request as retried: the peer answers it
    /// again even if it already released, which is what lets the requester
    /// recover from a lost `Leave`.
    pub(crate) fn send_leave_request(&self, addr: SocketAddr, serial: u32, along: Option<f32>) {
        self.request_tx
            .send(EmulationRequest::Release(addr, serial, along))
            .ok()
            .unwrap_or_default();
    }

    /// Close the incoming connection from `addr` (used when a device is
    /// revoked while its session is still live).
    pub(crate) fn disconnect(&self, addr: SocketAddr) {
        self.request_tx
            .send(EmulationRequest::Disconnect(addr))
            .ok()
            .unwrap_or_default();
    }

    /// Close the incoming connection from `addr` without the
    /// explicit-disconnect signal, so the peer's watchdog (not a "user
    /// disconnected" flag) resets its capture.
    pub(crate) fn close_session(&self, addr: SocketAddr) {
        self.request_tx
            .send(EmulationRequest::CloseSession(addr))
            .ok()
            .unwrap_or_default();
    }

    /// Close every live incoming session of \`fingerprint\` (revoke/deny).
    ///
    /// The peer is told this was an explicit user disconnect, so it deactivates
    /// its client instead of reconnecting.
    pub(crate) fn disconnect_fingerprint(&self, fingerprint: &str) {
        self.request_tx
            .send(EmulationRequest::DisconnectFingerprint(
                fingerprint.to_string(),
            ))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(EmulationRequest::Reenable)
            .ok()
            .unwrap_or_default();
    }

    /// Prepare the emulation backend for an incoming peer session.
    ///
    /// The backend is created lazily so an idle machine never shows a portal
    /// permission dialog; the first authorized session (or explicit enable)
    /// wakes it up. Idempotent while it is already running.
    pub(crate) fn warm_up(&self) {
        self.request_tx
            .send(EmulationRequest::WarmUp)
            .ok()
            .unwrap_or_default();
    }

    /// Update the absolute-pointer sensitivity (percent) live.
    pub(crate) fn set_absolute_sensitivity(&self, percent: u16) {
        self.request_tx
            .send(EmulationRequest::SetAbsoluteSensitivity(percent))
            .ok()
            .unwrap_or_default();
    }

    /// Whether a drag the peer drives here holds at the edge it would return
    /// through (`drag_across = "hold"`) instead of crossing back.
    pub(crate) fn set_drag_holds(&self, holds: bool) {
        self.request_tx
            .send(EmulationRequest::SetDragHolds(holds))
            .ok()
            .unwrap_or_default();
    }

    /// The peer no longer drives this machine.
    /// Send this machine's keyboard lock state to the incoming peer at
    /// `addr`. The caller checks that the peer advertised lock sync.
    pub(crate) fn send_locks(&self, addr: SocketAddr, locks: crate::lock_sync::Locks) {
        self.request_tx
            .send(EmulationRequest::SendLocks(addr, locks))
            .ok()
            .unwrap_or_default();
    }

    /// Send extension events to the incoming peer at `addr`. The caller
    /// checks that the peer advertised the matching capability.
    pub(crate) fn send_events(&self, addr: SocketAddr, events: Vec<ProtoEvent>) {
        self.request_tx
            .send(EmulationRequest::SendEvents(addr, events))
            .ok()
            .unwrap_or_default();
    }

    /// Toggle local locks by injecting their keys (lock sync).
    pub(crate) fn tap_keys(&self, keys: Vec<u32>) {
        self.request_tx
            .send(EmulationRequest::TapKeys(keys))
            .ok()
            .unwrap_or_default();
    }

    /// Inject a release of `buttons` into this machine's own desktop.
    pub(crate) fn release_buttons_locally(&self, buttons: Vec<u32>) {
        self.request_tx
            .send(EmulationRequest::ReleaseButtons(buttons))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn push_pointer(&self, pos: input_capture::Position) {
        self.request_tx
            .send(EmulationRequest::PushPointer(pos))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn stop_pointer_push(&self) {
        self.request_tx
            .send(EmulationRequest::StopPointerPush)
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn remote_leave(&self) {
        self.request_tx
            .send(EmulationRequest::RemoteLeave)
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn request_port_change(&self, port: u16) {
        self.request_tx
            .send(EmulationRequest::ChangePort(port))
            .ok()
            .unwrap_or_default()
    }

    pub(crate) async fn event(&mut self) -> EmulationEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    /// wait for termination
    pub(crate) async fn terminate(&mut self) {
        log::debug!("terminating emulation");
        self.request_tx
            .send(EmulationRequest::Terminate)
            .ok()
            .unwrap_or_default();
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }
}

/// Time between two steps of a pointer walk.
const POINTER_PUSH_STEP_INTERVAL: Duration = Duration::from_millis(4);
/// Pixels per step: ~7500 px/s, a fast but plausible flick.
const POINTER_PUSH_STEP_PX: f64 = 30.0;
/// Steps before giving up (9000 px: across any desktop and into the edge).
const POINTER_PUSH_STEPS: u32 = 300;

/// Walks the local pointer into one edge with relative motion, so the
/// desktop's capture barrier there starts a capture exactly as when the user
/// moves the mouse (the compositor routes injected motion through its
/// barriers). Stopped by the service once the capture began.
#[derive(Debug)]
struct PointerPush {
    pos: input_capture::Position,
    steps_left: u32,
}

impl PointerPush {
    fn new(pos: input_capture::Position) -> Self {
        Self {
            pos,
            steps_left: POINTER_PUSH_STEPS,
        }
    }

    fn step(&mut self) -> Event {
        self.steps_left = self.steps_left.saturating_sub(1);
        let px = POINTER_PUSH_STEP_PX;
        let (dx, dy) = match self.pos {
            input_capture::Position::Left => (-px, 0.0),
            input_capture::Position::Right => (px, 0.0),
            input_capture::Position::Top => (0.0, -px),
            input_capture::Position::Bottom => (0.0, px),
        };
        Event::Pointer(PointerEvent::Motion { time: 0, dx, dy })
    }

    fn done(&self) -> bool {
        self.steps_left == 0
    }
}

#[cfg(test)]
mod pointer_push_tests {
    use super::*;

    #[test]
    fn a_device_is_gone_only_with_its_last_session() {
        let addr = |port| SocketAddr::from(([127, 0, 0, 1], port));
        let mut sessions = HashMap::from([
            (addr(1), "a".to_string()),
            (addr(2), "a".to_string()),
            (addr(3), "b".to_string()),
        ]);
        assert_eq!(take_last_session(&mut sessions, addr(1)), None);
        assert_eq!(
            take_last_session(&mut sessions, addr(2)).as_deref(),
            Some("a")
        );
        assert_eq!(take_last_session(&mut sessions, addr(2)), None);
        assert_eq!(
            take_last_session(&mut sessions, addr(3)).as_deref(),
            Some("b")
        );
    }

    #[test]
    fn a_walk_moves_outward_and_ends() {
        let mut walk = PointerPush::new(input_capture::Position::Left);
        let mut total = 0.0;
        while !walk.done() {
            let Event::Pointer(PointerEvent::Motion { dx, dy, .. }) = walk.step() else {
                panic!("motion only");
            };
            assert!(dx < 0.0 && dy == 0.0);
            total += dx;
        }
        assert!(total <= -8000.0, "far enough for any desktop: {total}");
    }
}

/// Deduplicates `Enter` retransmissions per connection.
///
/// Serial `0` means a peer predating the serial field; those events are
/// never deduplicated because legacy peers always send `0`.
#[derive(Debug, Default)]
struct EnterDeduper {
    last: HashMap<SocketAddr, u32>,
}

impl EnterDeduper {
    /// Whether this `Enter` is a retransmission of the last handled one.
    fn is_duplicate(&self, addr: SocketAddr, serial: u32) -> bool {
        serial != 0 && self.last.get(&addr) == Some(&serial)
    }

    /// Remember a successfully handled `Enter`.
    fn record(&mut self, addr: SocketAddr, serial: u32) {
        self.last.insert(addr, serial);
    }

    fn clear(&mut self, addr: SocketAddr) {
        self.last.remove(&addr);
    }
}

struct ListenTask {
    listener: Box<dyn ListenerPort>,
    emulation_proxy: EmulationProxy,
    request_rx: Receiver<EmulationRequest>,
    event_tx: Sender<EmulationEvent>,
    clipboard_tx: Sender<(std::net::SocketAddr, ClipboardFrame)>,
    reply_rx: Receiver<ListenerCommand>,
    /// device policies used to answer permission negotiations
    devices: Option<Arc<RwLock<DeviceStore>>>,
    /// peer fingerprint per live connection, used for permission events
    fingerprints: HashMap<SocketAddr, String>,
    /// capabilities each live connection advertised in its `Hello`
    peer_caps: HashMap<SocketAddr, u32>,
    /// the last pointer motion a peer injected (read by the capture task)
    last_injected: crate::capture::LastInjected,
}

impl ListenTask {
    /// Handle a (possibly retransmitted) `Enter`/`EnterAt`.
    ///
    /// The absolute-pointer backend is armed *here*, before the `Ack` and
    /// before any queued `Input` datagram, so the first injected delta starts
    /// from the exact entry coordinate instead of the previous cursor
    /// position. The service still receives `Entered` for capture suppression
    /// and UI state, but no longer arms the backend (that would warp the
    /// cursor after the first motion had already been applied).
    async fn handle_enter(
        &mut self,
        addr: SocketAddr,
        pos: lan_mouse_proto::Position,
        serial: u32,
        along: Option<f32>,
        last_enter: &mut EnterDeduper,
    ) {
        handoff_trace::set_receiver_serial(&addr.to_string(), serial);
        handoff_trace::event(
            "receiver",
            "receiver.enter_received",
            Some(serial),
            Some(&addr.to_string()),
            &[("pos", format!("{pos:?}")), ("along", format!("{along:?}"))],
        );
        if last_enter.is_duplicate(addr, serial) {
            log::debug!("duplicate Enter({serial}) from {addr}, re-acking");
            self.listener.reply(addr, ProtoEvent::Ack(serial)).await;
            return;
        }
        let Some(fingerprint) = self.listener.get_certificate_fingerprint(addr).await else {
            return;
        };
        last_enter.record(addr, serial);
        self.emulation_proxy.open(addr);
        let edge = to_pointer_edge(to_ipc_pos(pos));
        // A source that has not (yet) said it filters its own activation
        // residual gets the wider positional deadband; neither waits.
        let source_guarded = self
            .peer_caps
            .get(&addr)
            .is_some_and(|caps| caps & lan_mouse_proto::capabilities::ENTRY_GUARDED != 0);
        self.emulation_proxy
            .begin_remote_control(edge, along, source_guarded);
        handoff_trace::event(
            "receiver",
            "receiver.armed",
            Some(serial),
            Some(&addr.to_string()),
            &[
                ("edge", format!("{edge:?}")),
                ("along", format!("{along:?}")),
            ],
        );
        log::debug!("handoff: armed {edge:?} along {along:?} before Ack");
        log::info!("releasing capture: {addr} entered this device");
        // Publish the hand-off before the Ack gives the peer permission to
        // start injecting input. The service must have installed the
        // remote-peer suppression by then; otherwise the first injected motion
        // can be mistaken for local input and both machines ping-pong control
        // at the shared edge (the old enter/leave cycle).
        self.event_tx
            .send(EmulationEvent::ReleaseNotify)
            .ok()
            .unwrap_or_default();
        self.event_tx
            .send(EmulationEvent::Entered {
                addr,
                pos: to_ipc_pos(pos),
                fingerprint,
            })
            .ok()
            .unwrap_or_default();
        self.listener.reply(addr, ProtoEvent::Ack(serial)).await;
        handoff_trace::event(
            "receiver",
            "receiver.ack_sent",
            Some(serial),
            Some(&addr.to_string()),
            &[],
        );
    }

    /// Tell the peer that this is a deliberate user disconnect.
    ///
    /// Events travel over DTLS/UDP without retransmission. A single lost
    /// AuthRevoke made the peer treat the close as a network drop and reconnect
    /// (the Disconnect button appeared to blink back), so send a few copies
    /// with short spacing before closing the transport.
    async fn explicit_disconnect(&mut self, addr: SocketAddr) {
        // Stop applying anything already queued for this session before the
        // transport closes (those datagrams predate the disconnect).
        self.emulation_proxy.remove(addr);
        self.event_tx
            .send(EmulationEvent::ReleaseNotify)
            .ok()
            .unwrap_or_default();
        for copy in 0..5 {
            self.listener
                .reply(
                    addr,
                    ProtoEvent::AuthRevoke {
                        session_id: 0,
                        reason: 1,
                    },
                )
                .await;
            if copy + 1 < 5 {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        }
        self.listener.disconnect(addr).await;
    }

    async fn run(mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        let mut last_response = HashMap::new();
        // Peers that entered this machine (an `Enter` since their last
        // `Leave`). Pointer motion from anybody else is not applied: it would
        // move this machine's own pointer as if it were local, across its
        // barriers, and start a capture back towards that peer - both PCs then
        // drove each other. It happens when a motion overtakes the `Enter`
        // (reordering, a lost `Enter`), or a stale one follows the `Leave`.
        let mut driving: std::collections::HashSet<SocketAddr> = Default::default();
        // Last `Enter` serial seen per connection, used to swallow
        // retransmissions without re-triggering `ReleaseNotify`.
        let mut last_enter = EnterDeduper::default();
        let mut rejected_connections = HashMap::new();
        // Arrival cadence of motion per peer, measured as the datagram leaves
        // the network (before the emulation queue), plus the last published
        // percentiles so unchanged values are not re-broadcast.
        let mut recv_cadence: HashMap<SocketAddr, crate::latency::CadenceMeter> = HashMap::new();
        let mut recv_published: HashMap<SocketAddr, (Option<u32>, Option<u32>)> = HashMap::new();
        // an active walk of the local pointer into an edge
        let mut push: Option<PointerPush> = None;
        loop {
            select! {
                _ = tokio::time::sleep(POINTER_PUSH_STEP_INTERVAL), if push.is_some() => {
                    let walk = push.as_mut().expect("guarded");
                    self.emulation_proxy.inject_local(walk.step());
                    if walk.done() {
                        log::info!("pointer walk into the {:?} edge ended without a capture", walk.pos);
                        push = None;
                    }
                }
                e = self.listener.next() => {match e {
                    Some(ListenEvent::Msg { event, addr }) => {
                        log::trace!("{event} <-<-<-<-<- {addr}");
                        last_response.insert(addr, Instant::now());
                        match event {
                            ProtoEvent::Enter { pos, serial } => {
                                driving.insert(addr);
                                self.handle_enter(addr, pos, serial, None, &mut last_enter).await;
                            }
                            ProtoEvent::EnterAt { pos, serial, along } => {
                                driving.insert(addr);
                                self.handle_enter(addr, pos, serial, Some(along), &mut last_enter).await;
                            }
                            ProtoEvent::Leave(_) => {
                                driving.remove(&addr);
                                self.emulation_proxy.remove(addr);
                                // Disarm edge tracking here, in wire order, like
                                // `handle_enter` arms it: done by the service
                                // after `PeerLeft`, it landed behind a quick
                                // re-entry's `Enter` and disarmed the new session.
                                self.emulation_proxy.end_remote_control();
                                self.listener.reply(addr, ProtoEvent::Ack(0)).await;
                                // The peer is no longer driving this machine.
                                // Without this the service kept the incoming
                                // capture zone (and on Windows the remote-active
                                // suppression) latched until the socket dropped.
                                let fingerprint = self
                                    .fingerprints
                                    .get(&addr)
                                    .cloned()
                                    .unwrap_or_default();
                                self.event_tx
                                    .send(EmulationEvent::PeerLeft { addr, fingerprint })
                                    .ok()
                                    .unwrap_or_default();
                            }
                            ProtoEvent::Input(event) => {
                                if let Event::Pointer(PointerEvent::Motion { dx, dy, .. }) = event {
                                    if !driving.contains(&addr) {
                                        log::debug!("dropping motion from {addr}: it has not entered this machine");
                                        continue;
                                    }
                                    recv_cadence.entry(addr).or_default().record(Instant::now());
                                    self.last_injected.set((dx, dy));
                                }
                                self.emulation_proxy.consume(event, addr)
                            }
                            ProtoEvent::AuthRequest {
                                session_id,
                                incoming_caps,
                                outgoing_caps,
                            } => {
                                let fingerprint = self
                                    .fingerprints
                                    .get(&addr)
                                    .cloned()
                                    .unwrap_or_default();
                                let (incoming, outgoing) = match (&self.devices, fingerprint.as_str()) {
                                    (Some(devices), fingerprint) if !fingerprint.is_empty() => {
                                        let store = devices.read().expect("lock");
                                        (store.incoming(fingerprint), store.outgoing(fingerprint))
                                    }
                                    _ => (
                                        lan_mouse_ipc::DirectionPolicy::allow_all(),
                                        lan_mouse_ipc::DirectionPolicy::allow_all(),
                                    ),
                                };
                                self.listener
                                    .reply(
                                        addr,
                                        ProtoEvent::AuthResponse {
                                            session_id,
                                            incoming_caps: incoming.capabilities.0,
                                            outgoing_caps: outgoing.capabilities.0,
                                        },
                                    )
                                    .await;
                                self.event_tx
                                    .send(EmulationEvent::PeerPermissions {
                                        addr,
                                        fingerprint,
                                        incoming_caps,
                                        outgoing_caps,
                                    })
                                    .ok()
                                    .unwrap_or_default();
                            }
                            ProtoEvent::AuthRevoke { reason, .. } => {
                                self.event_tx
                                    .send(EmulationEvent::PeerAuthRevoked { addr, reason })
                                    .ok()
                                    .unwrap_or_default();
                            }
                            ProtoEvent::LogRequest { serial } => {
                                self.event_tx
                                    .send(EmulationEvent::LogRequest { addr, serial })
                                    .ok()
                                    .unwrap_or_default();
                            }
                            ProtoEvent::LockState { known, on } => {
                                self.event_tx
                                    .send(EmulationEvent::RemoteLocks {
                                        addr,
                                        locks: crate::lock_sync::Locks { known, on },
                                    })
                                    .ok()
                                    .unwrap_or_default();
                            }
                            event @ ProtoEvent::Placement { .. } => {
                                if let Some(placement) = crate::edge_map::Placement::from_event(event) {
                                    self.event_tx
                                        .send(EmulationEvent::RemotePlacement { addr, placement })
                                        .ok()
                                        .unwrap_or_default();
                                }
                            }
                            event @ ProtoEvent::Display { .. } => {
                                if let Some(part) = crate::edge_map::DisplayPart::from_event(event) {
                                    self.event_tx
                                        .send(EmulationEvent::RemoteDisplay { addr, part })
                                        .ok()
                                        .unwrap_or_default();
                                }
                            }
                            // Echo only: a probe must never touch the
                            // emulation or the hand-off state.
                            ProtoEvent::LatencyProbe(seq) => {
                                self.listener.reply(addr, ProtoEvent::LatencyReply(seq)).await
                            }
                            ProtoEvent::Ping => self.listener.reply(addr, ProtoEvent::Pong {
                                alive: self.emulation_proxy.emulation_active.get(),
                                // Advertise what we understand so the peer
                                // can enable the extensions safely. Legacy
                                // peers ignore the trailing bytes.
                                capabilities: Some(CAPABILITIES),
                            }).await,
                            // Peer's version handshake. Echo our own
                            // commit back so the peer's connect-side
                            // receive_loop populates its `peer_commit`,
                            // AND publish a PeerHello upward so our
                            // service can populate ours from the listen
                            // side too — the connect side is the primary
                            // path, but if the outbound direction is
                            // broken (one-way setup, NAT, peer's TCP
                            // listener down) the version display would
                            // otherwise silently say "unknown" while
                            // the peer is in fact happily talking to us.
                            ProtoEvent::Hello {
                                commit,
                                proto_version,
                                capabilities,
                                app_version,
                            } => {
                                self.peer_caps.insert(addr, capabilities);
                                self.listener.reply(addr, ProtoEvent::Hello {
                                    commit: local_commit(),
                                    proto_version: PROTO_VERSION,
                                    capabilities: CAPABILITIES,
                                    app_version: Some(crate::local_app_version()),
                                }).await;
                                self.event_tx.send(EmulationEvent::PeerHello {
                                    addr,
                                    commit,
                                    proto_version,
                                    capabilities,
                                    app_version,
                                }).ok().unwrap_or_default();
                            }
                            _ => {}
                        }
                    }
                    Some(ListenEvent::Log { frame, addr }) => {
                        self.event_tx
                            .send(EmulationEvent::LogFrame { addr, frame })
                            .ok()
                            .unwrap_or_default();
                    }
                    Some(ListenEvent::Clipboard { frame, addr }) => {
                        if self.clipboard_tx.send((addr, frame)).is_err() {
                            log::debug!(
                                "clipboard task is not running, dropping a frame from {addr}"
                            );
                        }
                    }
                    Some(ListenEvent::Accept { addr, fingerprint }) => {
                        // A fresh connection from this address starts a new
                        // serial space; never dedupe against the old one.
                        self.fingerprints.insert(addr, fingerprint.clone());
                        last_enter.clear(addr);
                        last_response.insert(addr, Instant::now());
                        self.event_tx.send(EmulationEvent::Connected { addr, fingerprint }).ok().unwrap_or_default();
                    }
                    Some(ListenEvent::AutoAuthorized {
                        addr,
                        fingerprint,
                        from_pairing,
                        incoming,
                        outgoing,
                    }) => {
                        self.event_tx
                            .send(EmulationEvent::AutoAuthorized {
                                addr,
                                fingerprint,
                                from_pairing,
                                incoming,
                                outgoing,
                            })
                            .ok()
                            .unwrap_or_default();
                    }
                    Some(ListenEvent::Closed { addr }) => {
                        driving.remove(&addr);
                        let gone = take_last_session(&mut self.fingerprints, addr);
                        self.peer_caps.remove(&addr);
                        if last_response.remove(&addr).is_some() {
                            self.emulation_proxy.remove(addr);
                            last_enter.clear(addr);
                            self.event_tx
                                .send(EmulationEvent::Disconnected { addr, gone })
                                .ok()
                                .unwrap_or_default();
                        }
                    }
                    Some(ListenEvent::Rejected { addr, fingerprint }) => {
                        if rejected_connections.insert(fingerprint.clone(), Instant::now())
                            .is_none_or(|i| i.elapsed() >= Duration::from_secs(2)) {
                                self.event_tx.send(EmulationEvent::ConnectionAttempt { addr, fingerprint }).ok().unwrap_or_default();
                            }
                    }
                    None => break
                }}
                event = self.emulation_proxy.event() => {
                    self.event_tx.send(event).ok().unwrap_or_default();
                }
                command = self.reply_rx.recv() => match command.expect("channel closed") {
                    ListenerCommand::Reply(addr, bytes) => self.listener.reply_raw(addr, &bytes).await,
                },
                request = self.request_rx.recv() => match request.expect("channel closed") {
                    // reenable emulation
                    EmulationRequest::Reenable => self.emulation_proxy.reenable(),
                    // notify the other end that we hit a barrier (should release capture)
                    EmulationRequest::Release(addr, serial, along) => {
                        let event = match along {
                            Some(along) => ProtoEvent::LeaveAt { serial, along },
                            None => ProtoEvent::Leave(serial),
                        };
                        self.listener.reply(addr, event).await
                    }
                    EmulationRequest::Disconnect(addr) => {
                        // Tell the peer this is an explicit user disconnect so
                        // it deactivates its client instead of reconnecting.
                        self.explicit_disconnect(addr).await;
                    }
                    EmulationRequest::CloseSession(addr) => {
                        // No AuthRevoke: a forced "user disconnect" would make
                        // the peer deactivate the device until it is manually
                        // re-enabled - far worse than the recovery this is for.
                        self.emulation_proxy.remove(addr);
                        self.listener.disconnect(addr).await
                    }
                    EmulationRequest::DisconnectFingerprint(fingerprint) => {
                        // Close every session of this identity, not only the
                        // ones that already registered a capture zone: a revoke
                        // of a connected peer used to leave its DTLS session
                        // alive (peer stayed active with the cursor captured).
                        let addrs =
                            session_addrs_for_fingerprint(&self.fingerprints, &fingerprint);
                        for addr in addrs {
                            log::info!(
                                "closing incoming session from {addr}: device {fingerprint} revoked"
                            );
                            self.explicit_disconnect(addr).await;
                        }
                        // Also ask the listener to close sessions known by
                        // identity but not yet in the emulation map.
                        self.listener.disconnect_fingerprint(&fingerprint).await;
                    }
                    EmulationRequest::WarmUp => self.emulation_proxy.warm_up(),
                    EmulationRequest::RemoteLeave => self.emulation_proxy.end_remote_control(),
                    EmulationRequest::SendLocks(addr, locks) => {
                        self.listener
                            .reply(addr, ProtoEvent::LockState { known: locks.known, on: locks.on })
                            .await
                    }
                    EmulationRequest::SendEvents(addr, events) => {
                        for event in events {
                            self.listener.reply(addr, event).await;
                        }
                    }
                    EmulationRequest::TapKeys(keys) => self.emulation_proxy.tap_keys(&keys),
                    EmulationRequest::PushPointer(pos) => push = Some(PointerPush::new(pos)),
                    EmulationRequest::ReleaseButtons(buttons) => {
                        for button in buttons {
                            self.emulation_proxy.inject_local(Event::Pointer(PointerEvent::Button {
                                time: 0,
                                button,
                                state: 0,
                            }));
                        }
                    }
                    EmulationRequest::StopPointerPush => push = None,
                    EmulationRequest::SetAbsoluteSensitivity(percent) => self
                        .emulation_proxy
                        .set_absolute_sensitivity(percent as f64 / 100.0),
                    EmulationRequest::SetDragHolds(holds) => {
                        self.emulation_proxy.set_drag_holds(holds)
                    }
                    EmulationRequest::ChangePort(port) => {
                        self.listener.request_port_change(port);
                        let result = self.listener.port_changed().await;
                        self.event_tx.send(EmulationEvent::PortChanged(result)).ok().unwrap_or_default();
                    }
                    EmulationRequest::Terminate => break,
                },
                _ = interval.tick() => {
                    // A peer that stops sending pings/input is gone: release
                    // its held keys AND close the incoming transport. Before
                    // this, the DTLS session was kept forever, so dirty
                    // disconnects accumulated in the listener until the
                    // connection cap rejected every new peer until restart.
                    let now = Instant::now();
                    for (addr, meter) in &recv_cadence {
                        let cadence = (
                            meter.window().percentile(0.5),
                            meter.window().percentile(0.99),
                        );
                        if recv_published.insert(*addr, cadence) != Some(cadence) {
                            self.event_tx
                                .send(EmulationEvent::InputCadence {
                                    addr: *addr,
                                    p50_us: cadence.0,
                                    p99_us: cadence.1,
                                })
                                .ok()
                                .unwrap_or_default();
                        }
                    }
                    let expired: Vec<SocketAddr> = last_response
                        .iter()
                        .filter(|(_, seen)| now.duration_since(**seen) > EMULATION_TIMEOUT)
                        .map(|(addr, _)| *addr)
                        .collect();
                    for addr in expired {
                        log::warn!("releasing keys: {addr} not responding!");
                        driving.remove(&addr);
                        self.emulation_proxy.remove(addr);
                        last_response.remove(&addr);
                        last_enter.clear(addr);
                        recv_cadence.remove(&addr);
                        recv_published.remove(&addr);
                        self.listener.disconnect(addr).await;
                        let gone = take_last_session(&mut self.fingerprints, addr);
                        self.event_tx.send(EmulationEvent::Disconnected { addr, gone }).ok().unwrap_or_default();
                    }
                    // Rejected handshakes are deduplicated for a short window;
                    // drop old entries so a stream of random certificates cannot
                    // grow the map forever.
                    rejected_connections
                        .retain(|_, seen| seen.elapsed() < Duration::from_secs(60));
                }
            }
        }
        self.listener.terminate().await;
        self.emulation_proxy.terminate().await;
    }
}

/// proxy handling the actual input emulation,
/// discarding events when it is disabled
pub(crate) struct EmulationProxy {
    emulation_active: Rc<Cell<bool>>,
    exit_requested: Rc<Cell<bool>>,
    request_tx: Sender<ProxyRequest>,
    event_rx: Receiver<EmulationEvent>,
    task: JoinHandle<()>,
}

enum ProxyRequest {
    Input(Event, SocketAddr),
    Remove(SocketAddr),
    /// A new incoming session from this address started: queued input for it is
    /// valid again (a closed address is otherwise dropped, see Remove).
    Open(SocketAddr),
    /// Arm absolute-pointer edge-return tracking for a peer that entered
    /// through this local edge, at the normalised crossing coordinate.
    RemoteEnter {
        edge: PointerEdge,
        along: Option<f32>,
        /// the peer advertised `ENTRY_GUARDED`
        source_guarded: bool,
    },
    /// The peer released the machine.
    RemoteLeave,
    /// Set the absolute-pointer sensitivity gain (1.0 = 100%).
    SetAbsoluteSensitivity(f64),
    /// See [`EmulationRequest::SetDragHolds`].
    SetDragHolds(bool),
    Terminate,
    /// Automatic wake-up (peer session exists). Only starts the backend if no
    /// previous permission request was cancelled/failed.
    WarmUp,
    /// Explicit user request to (re)start the backend; overrides a blocked
    /// automatic start.
    Reenable,
}

impl EmulationProxy {
    #[cfg(test)]
    fn new(
        backend: Option<input_emulation::Backend>,
        selected_backend: Rc<Cell<Option<input_emulation::Backend>>>,
    ) -> Self {
        Self::with_factory(backend, None, selected_backend)
    }

    fn with_factory(
        backend: Option<input_emulation::Backend>,
        custom_backend: Option<EmulationFactory>,
        selected_backend: Rc<Cell<Option<input_emulation::Backend>>>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let emulation_active = Rc::new(Cell::new(false));
        let exit_requested = Rc::new(Cell::new(false));
        let allow_portal = !input_emulation::backend_needs_portal_consent(backend)
            || input_emulation::remote_desktop_consent_present();
        let emulation_task = EmulationTask {
            backend,
            custom_backend,
            exit_requested: exit_requested.clone(),
            request_rx,
            peeked_request: None,
            event_tx,
            handles: Default::default(),
            closed: Default::default(),
            next_id: 0,
            selected_backend,
            pending_remote: None,
            handoff_armed_at: None,
            trace_window_until: None,
            trace_last_input: None,
            handoff_window: None,
            allow_portal,
            absolute_sensitivity: 1.0,
            drag_holds: true,
        };
        let task = spawn_local(emulation_task.run());
        Self {
            emulation_active,
            exit_requested,
            request_tx,
            task,
            event_rx,
        }
    }

    async fn event(&mut self) -> EmulationEvent {
        let event = self.event_rx.recv().await.expect("channel closed");
        if let EmulationEvent::EmulationEnabled = event {
            self.emulation_active.replace(true);
        }
        if let EmulationEvent::EmulationDisabled = event {
            self.emulation_active.replace(false);
        }
        event
    }

    fn consume(&self, event: Event, addr: SocketAddr) {
        // ignore events if emulation is currently disabled
        if self.emulation_active.get() {
            self.request_tx
                .send(ProxyRequest::Input(event, addr))
                .ok()
                .unwrap_or_default();
        }
    }

    /// Inject one event on this machine (not peer input).
    fn inject_local(&self, event: Event) {
        self.request_tx
            .send(ProxyRequest::Input(event, LOCK_SYNC_ADDR))
            .ok()
            .unwrap_or_default();
    }

    /// Inject a press and release of each key on this machine.
    ///
    /// Not gated on `emulation_active`: like the first input of a peer, this
    /// may be what starts the (lazily created) emulation backend, with the
    /// same portal consent rules.
    fn tap_keys(&self, keys: &[u32]) {
        for &key in keys {
            for state in [1, 0] {
                let event = Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state,
                });
                self.request_tx
                    .send(ProxyRequest::Input(event, LOCK_SYNC_ADDR))
                    .ok()
                    .unwrap_or_default();
            }
        }
    }

    fn remove(&self, addr: SocketAddr) {
        self.request_tx
            .send(ProxyRequest::Remove(addr))
            .ok()
            .unwrap_or_default();
    }

    /// Mark a new incoming session from this address as active.
    fn open(&self, addr: SocketAddr) {
        self.request_tx
            .send(ProxyRequest::Open(addr))
            .ok()
            .unwrap_or_default();
    }

    /// Automatic wake-up: create the backend only if no permission request
    /// was cancelled before (never loops on a portal dialog).
    fn warm_up(&self) {
        self.request_tx
            .send(ProxyRequest::WarmUp)
            .ok()
            .unwrap_or_default();
    }

    /// Arm absolute-pointer edge-return tracking for a peer entering here.
    fn begin_remote_control(&self, edge: PointerEdge, along: Option<f32>, source_guarded: bool) {
        self.request_tx
            .send(ProxyRequest::RemoteEnter {
                edge,
                along,
                source_guarded,
            })
            .ok()
            .unwrap_or_default();
    }

    /// Update the absolute-pointer sensitivity live.
    fn set_absolute_sensitivity(&self, gain: f64) {
        self.request_tx
            .send(ProxyRequest::SetAbsoluteSensitivity(gain))
            .ok()
            .unwrap_or_default();
    }

    /// See [`InputEmulation::set_drag_holds`].
    fn set_drag_holds(&self, holds: bool) {
        self.request_tx
            .send(ProxyRequest::SetDragHolds(holds))
            .ok()
            .unwrap_or_default();
    }

    /// The peer released the machine: stop edge tracking.
    fn end_remote_control(&self) {
        self.request_tx
            .send(ProxyRequest::RemoteLeave)
            .ok()
            .unwrap_or_default();
    }

    fn reenable(&self) {
        self.request_tx
            .send(ProxyRequest::Reenable)
            .ok()
            .unwrap_or_default();
    }

    async fn terminate(&mut self) {
        self.exit_requested.replace(true);
        self.request_tx
            .send(ProxyRequest::Terminate)
            .ok()
            .unwrap_or_default();
        let _ = (&mut self.task).await;
    }
}

struct EmulationTask {
    backend: Option<input_emulation::Backend>,
    /// replaces `backend` when set (desk simulator)
    custom_backend: Option<EmulationFactory>,
    exit_requested: Rc<Cell<bool>>,
    request_rx: Receiver<ProxyRequest>,
    /// Next request already popped while draining consecutive motion events.
    peeked_request: Option<ProxyRequest>,
    event_tx: Sender<EmulationEvent>,
    handles: HashMap<SocketAddr, EmulationHandle>,
    /// addresses whose session was explicitly closed: input datagrams that were
    /// already queued in the channel must not be injected after the close
    closed: std::collections::HashSet<SocketAddr>,
    next_id: EmulationHandle,
    selected_backend: Rc<Cell<Option<input_emulation::Backend>>>,
    /// RemoteEnter/RemoteLeave received while the backend was still being
    /// created: they must not be dropped (the service does not re-send Enter).
    pending_remote: Option<(PointerEdge, Option<f32>, bool)>,
    /// When the backend was armed for the current hand-off; used to log the
    /// first injected input latency (debug only).
    handoff_armed_at: Option<Instant>,
    /// Input-gap instrumentation window after a hand-off (opt-in trace).
    trace_window_until: Option<Instant>,
    trace_last_input: Option<Instant>,
    /// the first seconds of the current incoming hand-off, for the
    /// connection log
    handoff_window: Option<ReceiverWindow>,
    /// Whether the portal-backed backend may be selected (persisted consent or
    /// an explicit user enable).
    allow_portal: bool,
    /// absolute-pointer sensitivity gain (1.0 = 100%), applied on creation and
    /// on every live update
    absolute_sensitivity: f64,
    /// `drag_across = "hold"`, applied on creation and on every live update
    drag_holds: bool,
}

/// Receive the next [`ProxyRequest`], returning `peeked` first if a previous
/// motion-coalescing pass already popped an item from `rx`.
async fn next_proxy_request(
    rx: &mut Receiver<ProxyRequest>,
    peeked: &mut Option<ProxyRequest>,
) -> Option<ProxyRequest> {
    if let Some(req) = peeked.take() {
        return Some(req);
    }
    rx.recv().await
}

/// Drain any immediately available `PointerEvent::Motion` requests for the same
/// `addr` from `rx` into `event`, stopping at the first non-motion or
/// different-peer request and storing it in `peeked` so event ordering is
/// strictly preserved.
fn coalesce_queued_motion(
    rx: &mut Receiver<ProxyRequest>,
    peeked: &mut Option<ProxyRequest>,
    event: Event,
    addr: SocketAddr,
) -> Event {
    let Event::Pointer(PointerEvent::Motion {
        mut time,
        mut dx,
        mut dy,
    }) = event
    else {
        return event;
    };
    debug_assert!(peeked.is_none());
    while let Some(next) = rx.recv().now_or_never() {
        match next {
            Some(ProxyRequest::Input(
                Event::Pointer(PointerEvent::Motion {
                    time: t2,
                    dx: dx2,
                    dy: dy2,
                }),
                addr2,
            )) if addr2 == addr => {
                time = t2;
                dx += dx2;
                dy += dy2;
            }
            Some(other) => {
                *peeked = Some(other);
                break;
            }
            None => break,
        }
    }
    Event::Pointer(PointerEvent::Motion { time, dx, dy })
}

/// The first seconds of an incoming hand-off (see [`crate::handoff_stats`]).
struct ReceiverWindow {
    peer: String,
    serial: Option<u32>,
    /// arming (the `Enter`) to the first injected input
    first_input_us: u64,
    stats: crate::handoff_stats::WindowStats,
}

impl EmulationTask {
    async fn run(mut self) {
        // Creating the emulation backend can present a portal permission dialog
        // (libei/RemoteDesktop on Wayland). Never ask at service startup: wait
        // until the first input actually has to be injected (or until the user
        // explicitly enables emulation again).
        let mut warmup: Option<(Event, SocketAddr)> = None;
        if !self.allow_portal {
            log::info!(
                "no saved portal consent: emulation will not open a permission dialog; enable emulation once in the UI to grant it"
            );
        }
        // Wait for the first reason to start the backend. A cancelled portal
        // permission must never loop: only this initial start is automatic,
        // later attempts require an explicit "enable emulation" request (see
        // the second loop below).
        loop {
            match next_proxy_request(&mut self.request_rx, &mut self.peeked_request)
                .await
                .expect("channel closed")
            {
                ProxyRequest::Terminate => return,
                // explicit user request: always allowed to (re)try
                ProxyRequest::Reenable => {
                    self.allow_portal = true;
                    break;
                }
                ProxyRequest::WarmUp => break,
                ProxyRequest::Input(event, addr) => {
                    warmup = Some((event, addr));
                    break;
                }
                ProxyRequest::RemoteEnter {
                    edge,
                    along,
                    source_guarded,
                } => {
                    self.pending_remote = Some((edge, along, source_guarded));
                }
                ProxyRequest::RemoteLeave => self.pending_remote = None,
                ProxyRequest::SetAbsoluteSensitivity(gain) => {
                    self.absolute_sensitivity = gain;
                }
                ProxyRequest::SetDragHolds(holds) => self.drag_holds = holds,
                ProxyRequest::Remove(..) | ProxyRequest::Open(..) => continue,
            }
        }

        let mut recovery = crate::recovery::Recovery::default();
        loop {
            let started = Instant::now();
            let result = self.do_emulation(warmup.take()).await;
            if self.exit_requested.get() {
                break;
            }
            let retry_in = match result {
                Ok(()) => None,
                Err(e) if e.cancelled_by_user() => {
                    log::warn!(
                        "input emulation permission was denied; automatic retries are disabled - enable emulation again to retry"
                    );
                    // A denied request invalidates the token anyway. Remove it
                    // so the next app start never opens an unsolicited dialog.
                    input_emulation::clear_remote_desktop_consent();
                    None
                }
                Err(e) => match recovery.after_failure(started.elapsed()) {
                    // The session died or could not start for another reason:
                    // a suspend/resume or a screen lock invalidates the GNOME
                    // RemoteDesktop session. A new one restores the saved
                    // consent without a dialog, so start it again by itself.
                    Some(delay) => {
                        log::warn!(
                            "input emulation stopped ({e}); restarting it in {} s (attempt {})",
                            delay.as_secs(),
                            recovery.attempts
                        );
                        crate::conn_log::record(
                            "backend.restart",
                            serde_json::json!({
                                "backend": "emulation",
                                "reason": e.to_string(),
                                "attempt": recovery.attempts,
                                "in_s": delay.as_secs(),
                            }),
                        );
                        Some(delay)
                    }
                    None => {
                        log::warn!(
                            "input emulation could not start ({e}) after {} automatic attempts; enable emulation again to retry",
                            recovery.attempts
                        );
                        None
                    }
                },
            };
            // Tell the frontend/peers the truth: input cannot be injected
            // until a new session is up (a denied portal permission must not
            // keep advertising an active backend).
            self.event_tx
                .send(EmulationEvent::EmulationDisabled)
                .ok()
                .unwrap_or_default();
            // Wait for the retry delay (any input or warm-up from a peer
            // retries at once) or, with no automatic retry, for an explicit
            // enable request.
            let deadline = retry_in.map(|delay| tokio::time::Instant::now() + delay);
            loop {
                let request = match deadline {
                    Some(deadline) => tokio::select! {
                        request = next_proxy_request(&mut self.request_rx, &mut self.peeked_request) => request,
                        _ = tokio::time::sleep_until(deadline) => break,
                    },
                    None => {
                        next_proxy_request(&mut self.request_rx, &mut self.peeked_request).await
                    }
                };
                match request.expect("channel closed") {
                    ProxyRequest::Reenable => {
                        self.allow_portal = true;
                        recovery = crate::recovery::Recovery::default();
                        break;
                    }
                    ProxyRequest::Terminate => return,
                    ProxyRequest::Input(event, addr) if deadline.is_some() => {
                        warmup = Some((event, addr));
                        break;
                    }
                    ProxyRequest::WarmUp if deadline.is_some() => break,
                    // never open a portal dialog again on its own after the
                    // automatic attempts ran out
                    ProxyRequest::Input(..) | ProxyRequest::WarmUp => {}
                    ProxyRequest::RemoteEnter {
                        edge,
                        along,
                        source_guarded,
                    } => {
                        self.pending_remote = Some((edge, along, source_guarded));
                    }
                    ProxyRequest::RemoteLeave => self.pending_remote = None,
                    ProxyRequest::SetAbsoluteSensitivity(gain) => {
                        self.absolute_sensitivity = gain;
                    }
                    ProxyRequest::SetDragHolds(holds) => self.drag_holds = holds,
                    ProxyRequest::Remove(addr) => {
                        self.closed.insert(addr);
                    }
                    ProxyRequest::Open(addr) => {
                        self.closed.remove(&addr);
                    }
                }
            }
        }
    }

    /// Emulation handle of `addr`, created on first use.
    async fn handle_for(
        &mut self,
        emulation: &mut InputEmulation,
        addr: SocketAddr,
    ) -> EmulationHandle {
        match self.handles.get(&addr) {
            Some(&handle) => handle,
            None => {
                let handle = self.next_id;
                self.next_id += 1;
                emulation.create(handle).await;
                self.handles.insert(addr, handle);
                handle
            }
        }
    }

    /// Inject one input event, creating the emulation target for the peer on
    /// first use.
    async fn consume_input(
        &mut self,
        emulation: &mut InputEmulation,
        event: Event,
        addr: SocketAddr,
    ) -> Result<(), InputEmulationError> {
        if self.closed.contains(&addr) {
            return Ok(());
        }
        if addr == LOCK_SYNC_ADDR {
            // Local lock toggle, not peer input: no hand-off bookkeeping.
            let handle = self.handle_for(emulation, addr).await;
            return emulation
                .consume_untracked(event, handle)
                .await
                .map_err(InputEmulationError::from);
        }
        let now = Instant::now();
        if let Some(armed) = self.handoff_armed_at.take() {
            let elapsed = armed.elapsed();
            self.flush_handoff_window();
            let peer = addr.to_string();
            self.handoff_window = Some(ReceiverWindow {
                serial: handoff_trace::receiver_serial(&peer),
                peer,
                first_input_us: elapsed.as_micros() as u64,
                stats: crate::handoff_stats::WindowStats::new(now),
            });
            log::debug!(
                "handoff: first input applied {} us after arming",
                elapsed.as_micros()
            );
            handoff_trace::event(
                "receiver",
                "receiver.first_input",
                handoff_trace::receiver_serial(&addr.to_string()),
                Some(&addr.to_string()),
                &[("elapsed_us", elapsed.as_micros().to_string())],
            );
            if handoff_trace::enabled() {
                self.trace_window_until =
                    Some(now + handoff_trace::window(Duration::from_millis(300)));
                self.trace_last_input = Some(now);
            }
        } else if self.trace_window_until.is_some_and(|until| now < until) {
            if let Some(last) = self.trace_last_input {
                let gap = now.saturating_duration_since(last);
                if gap > handoff_trace::INPUT_GAP_WARN {
                    handoff_trace::event(
                        "receiver",
                        "receiver.input_gap_exceeded",
                        handoff_trace::receiver_serial(&addr.to_string()),
                        Some(&addr.to_string()),
                        &[
                            ("gap_us", gap.as_micros().to_string()),
                            (
                                "threshold_us",
                                handoff_trace::INPUT_GAP_WARN.as_micros().to_string(),
                            ),
                        ],
                    );
                }
            }
            self.trace_last_input = Some(now);
        }
        let (dist, src) = match event {
            Event::Pointer(PointerEvent::Motion { time, dx, dy }) => {
                (dx.hypot(dy), (time != 0).then_some(time))
            }
            _ => (0.0, None),
        };
        let handle = self.handle_for(emulation, addr).await;
        let inject_started = Instant::now();
        let result = emulation
            .consume(event, handle)
            .await
            .map_err(InputEmulationError::from);
        let inject_us = inject_started.elapsed().as_micros();
        if let Some(window) = &mut self.handoff_window {
            if window.stats.expired(now) {
                self.flush_handoff_window();
            } else {
                window.stats.motion(now, Some(inject_us as u64), dist, src);
            }
        }
        if handoff_trace::enabled()
            && self
                .trace_window_until
                .is_some_and(|until| Instant::now() < until)
        {
            let peer = addr.to_string();
            handoff_trace::event(
                "receiver",
                "receiver.input_applied",
                handoff_trace::receiver_serial(&peer),
                Some(&peer),
                &[("inject_us", inject_us.to_string())],
            );
        }
        result
    }

    /// Write the summary of the incoming hand-off window, if one is open.
    fn flush_handoff_window(&mut self) {
        let Some(window) = self.handoff_window.take() else {
            return;
        };
        let mut fields = window.stats.summary();
        fields["peer"] = serde_json::json!(window.peer);
        fields["serial"] = serde_json::json!(window.serial);
        fields["first_input_us"] = serde_json::json!(window.first_input_us);
        if window.stats.slow() {
            log::info!(
                "handoff from {}: input arrived with stalls (max gap {} ms)",
                window.peer,
                fields["gap_max_us"].as_u64().unwrap_or(0) / 1000
            );
        }
        crate::conn_log::record("handoff.receiver", fields);
    }

    /// Create the emulation backend while preserving semantic requests that
    /// arrive during the (possibly slow, portal-backed) creation.
    async fn create_emulation(&mut self) -> Result<Option<InputEmulation>, InputEmulationError> {
        if let Some(factory) = &self.custom_backend {
            return Ok(Some(factory()));
        }
        let create = InputEmulation::new_with_portal(self.backend, self.allow_portal);
        tokio::pin!(create);
        loop {
            tokio::select! {
                result = &mut create => return Ok(Some(result?)),
                request = next_proxy_request(&mut self.request_rx, &mut self.peeked_request) => match request.expect("channel closed") {
                    ProxyRequest::Terminate => return Ok(None),
                    ProxyRequest::RemoteEnter {
                        edge,
                        along,
                        source_guarded,
                    } => {
                        self.pending_remote = Some((edge, along, source_guarded));
                    }
                    ProxyRequest::RemoteLeave => self.pending_remote = None,
                    ProxyRequest::Remove(addr) => {
                        self.closed.insert(addr);
                    }
                    ProxyRequest::Open(addr) => {
                        self.closed.remove(&addr);
                    }
                    ProxyRequest::SetAbsoluteSensitivity(gain) => {
                        self.absolute_sensitivity = gain;
                    }
                    ProxyRequest::SetDragHolds(holds) => self.drag_holds = holds,
                    ProxyRequest::WarmUp
                    | ProxyRequest::Reenable
                    | ProxyRequest::Input(..) => {
                        // the start decision has already been made
                    }
                },
            }
        }
    }

    async fn do_emulation(
        &mut self,
        warmup: Option<(Event, SocketAddr)>,
    ) -> Result<(), InputEmulationError> {
        log::info!("creating input emulation ...");
        let Some(mut emulation) = self.create_emulation().await? else {
            return Ok(());
        };
        self.selected_backend.set(Some(emulation.backend()));

        // The emulation backend that injects the peer's input is the component
        // that can see the remote pointer being pushed past a screen edge on
        // platforms where the capture backend cannot (absolute Windows
        // injection, injected motion that does not trigger compositor
        // barriers). It reports the hand-off request through this channel.
        let (edge_return_tx, mut edge_return_rx) = tokio::sync::mpsc::unbounded_channel();
        emulation.set_edge_return_notifier(edge_return_tx);

        // used to send enabled and disabled events
        let _emulation_guard = DropGuard::new(
            self.event_tx.clone(),
            EmulationEvent::EmulationEnabled,
            EmulationEvent::EmulationDisabled,
        );

        // Apply the persisted absolute-pointer sensitivity before any input.
        emulation.set_absolute_sensitivity(self.absolute_sensitivity);
        emulation.set_drag_holds(self.drag_holds);

        // create active handles
        if let Err(e) = self.create_clients(&mut emulation).await {
            emulation.terminate().await;
            return Err(e);
        }

        // A peer may have entered while the portal was still coming up: replay
        // the edge so absolute tracking arms for this session.
        if let Some((edge, along, source_guarded)) = self.pending_remote {
            emulation
                .begin_remote_control(edge, along, source_guarded)
                .await;
            self.handoff_armed_at = Some(Instant::now());
        }

        // The input that triggered the (lazy) backend start is injected first so
        // the hand-off does not lose the first motion.
        if let Some((event, addr)) = warmup {
            if let Err(e) = self.consume_input(&mut emulation, event, addr).await {
                emulation.terminate().await;
                return Err(e);
            }
        }

        let res = self
            .do_emulation_session(&mut emulation, &mut edge_return_rx)
            .await;
        // FIXME replace with async drop when stabilized
        emulation.terminate().await;
        res
    }

    async fn create_clients(
        &mut self,
        emulation: &mut InputEmulation,
    ) -> Result<(), InputEmulationError> {
        for handle in self.handles.values().copied().collect::<Vec<_>>() {
            emulation.create(handle).await;
        }
        Ok(())
    }

    async fn do_emulation_session(
        &mut self,
        emulation: &mut InputEmulation,
        edge_return_rx: &mut UnboundedReceiver<(PointerEdge, Option<f32>)>,
    ) -> Result<(), InputEmulationError> {
        loop {
            tokio::select! {
                // Backends without edge-return support drop the notifier in
                // the default `set_edge_return_notifier` implementation, so
                // the channel is already closed for them. Without this guard
                // `recv()` would return `Ready(None)` forever and spin a CPU
                // core at 100% (Linux/macOS/Dummy backends).
                edge = edge_return_rx.recv(), if edge_return_notifier_active(edge_return_rx) => {
                    if let Some((edge, along)) = edge {
                        log::debug!(
                            "emulation observed a return hand-off through {edge:?} (along {along:?})"
                        );
                        self.event_tx
                            .send(EmulationEvent::EdgeReturn {
                                pos: edge_to_ipc_pos(edge),
                                along,
                            })
                            .ok()
                            .unwrap_or_default();
                    } else {
                        log::debug!("edge-return notifier closed; hand-off disabled");
                    }
                },
                e = next_proxy_request(&mut self.request_rx, &mut self.peeked_request) => match e.expect("channel closed") {
                    ProxyRequest::Input(event, addr) => {
                        let event = coalesce_queued_motion(
                            &mut self.request_rx,
                            &mut self.peeked_request,
                            event,
                            addr,
                        );
                        // Datagrams queued before an explicit close are dropped
                        // instead of being injected after it (see Remove).
                        self.consume_input(emulation, event, addr).await?;
                    },
                    ProxyRequest::Remove(addr) => {
                        self.closed.insert(addr);
                        if let Some(handle) = self.handles.remove(&addr) {
                            emulation.destroy(handle).await;
                        }
                    }
                    ProxyRequest::Open(addr) => {
                        self.closed.remove(&addr);
                    }
                    ProxyRequest::RemoteEnter {
                        edge,
                        along,
                        source_guarded,
                    } => {
                        // Remember the edge: if the backend restarts while the
                        // peer still drives, creation replays it and arms the
                        // new backend instead of injecting relative-only input.
                        self.pending_remote = Some((edge, along, source_guarded));
                        emulation
                            .begin_remote_control(edge, along, source_guarded)
                            .await;
                        self.handoff_armed_at = Some(Instant::now());
                    }
                    ProxyRequest::RemoteLeave => {
                        self.pending_remote = None;
                        self.handoff_armed_at = None;
                        self.flush_handoff_window();
                        emulation.end_remote_control().await;
                    }
                    ProxyRequest::SetAbsoluteSensitivity(gain) => {
                        self.absolute_sensitivity = gain;
                        emulation.set_absolute_sensitivity(gain);
                    }
                    ProxyRequest::SetDragHolds(holds) => {
                        self.drag_holds = holds;
                        emulation.set_drag_holds(holds);
                    }
                    ProxyRequest::Terminate => break Ok(()),
                    ProxyRequest::Reenable | ProxyRequest::WarmUp => continue,
                },
            }
        }
    }
}

fn edge_to_ipc_pos(edge: PointerEdge) -> lan_mouse_ipc::Position {
    match edge {
        PointerEdge::Left => lan_mouse_ipc::Position::Left,
        PointerEdge::Right => lan_mouse_ipc::Position::Right,
        PointerEdge::Top => lan_mouse_ipc::Position::Top,
        PointerEdge::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

/// Map the local entry edge to the libei pointer edge.
fn to_pointer_edge(pos: lan_mouse_ipc::Position) -> PointerEdge {
    match pos {
        lan_mouse_ipc::Position::Left => PointerEdge::Left,
        lan_mouse_ipc::Position::Right => PointerEdge::Right,
        lan_mouse_ipc::Position::Top => PointerEdge::Top,
        lan_mouse_ipc::Position::Bottom => PointerEdge::Bottom,
    }
}

fn to_ipc_pos(pos: Position) -> lan_mouse_ipc::Position {
    match pos {
        Position::Left => lan_mouse_ipc::Position::Left,
        Position::Right => lan_mouse_ipc::Position::Right,
        Position::Top => lan_mouse_ipc::Position::Top,
        Position::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).ok().unwrap_or_default();
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .ok()
            .unwrap_or_default();
    }
}

#[cfg(test)]
mod enter_deduper_tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn addr(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, last)), 4242)
    }

    #[test]
    fn repeated_serial_is_a_duplicate() {
        let mut deduper = EnterDeduper::default();
        assert!(!deduper.is_duplicate(addr(1), 5));
        deduper.record(addr(1), 5);
        assert!(deduper.is_duplicate(addr(1), 5));
    }

    #[test]
    fn new_serial_is_not_a_duplicate() {
        let mut deduper = EnterDeduper::default();
        assert!(!deduper.is_duplicate(addr(1), 5));
        deduper.record(addr(1), 5);
        assert!(!deduper.is_duplicate(addr(1), 6));
        deduper.record(addr(1), 6);
        assert!(
            !deduper.is_duplicate(addr(1), 5),
            "an older serial is not a retry"
        );
    }

    #[test]
    fn legacy_serial_zero_is_never_deduplicated() {
        let mut deduper = EnterDeduper::default();
        assert!(!deduper.is_duplicate(addr(1), 0));
        deduper.record(addr(1), 0);
        assert!(!deduper.is_duplicate(addr(1), 0));
    }

    #[test]
    fn connections_are_isolated() {
        let mut deduper = EnterDeduper::default();
        deduper.record(addr(1), 5);
        assert!(!deduper.is_duplicate(addr(2), 5), "different peer");
    }

    #[test]
    fn clear_forgets_the_serial_space() {
        let mut deduper = EnterDeduper::default();
        deduper.record(addr(1), 5);
        assert!(deduper.is_duplicate(addr(1), 5));
        deduper.clear(addr(1));
        assert!(!deduper.is_duplicate(addr(1), 5));
    }
}

#[cfg(test)]
mod edge_return_guard_tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn closed_edge_return_channel_is_disabled() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<(PointerEdge, Option<f32>)>();
        assert!(edge_return_notifier_active(&rx));
        drop(tx);
        assert!(!edge_return_notifier_active(&rx));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn closed_edge_return_arm_does_not_busy_loop() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(PointerEdge, Option<f32>)>();
        drop(tx);
        let mut arm_polls = 0usize;
        let result = tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                tokio::select! {
                    edge = rx.recv(), if edge_return_notifier_active(&rx) => {
                        arm_polls += 1;
                        let _ = edge;
                    }
                    _ = tokio::task::yield_now() => break,
                }
            }
        })
        .await;
        assert!(result.is_ok(), "the loop should yield, not spin");
        assert_eq!(arm_polls, 0, "a closed notifier must be disabled");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backend whose session ends on the first event, like a GNOME
    /// RemoteDesktop session invalidated by a suspend.
    struct DiesOnFirstEvent {
        dies: bool,
    }

    #[async_trait::async_trait]
    impl input_emulation::Emulation for DiesOnFirstEvent {
        async fn consume(
            &mut self,
            _event: Event,
            _handle: EmulationHandle,
        ) -> Result<(), input_emulation::EmulationError> {
            if self.dies {
                Err(input_emulation::EmulationError::EndOfStream)
            } else {
                Ok(())
            }
        }
        async fn create(&mut self, _handle: EmulationHandle) {}
        async fn destroy(&mut self, _handle: EmulationHandle) {}
        async fn terminate(&mut self) {}
    }

    async fn next_event(proxy: &mut EmulationProxy) -> EmulationEvent {
        tokio::time::timeout(Duration::from_secs(10), proxy.event())
            .await
            .expect("an emulation event")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_session_lost_across_a_suspend_starts_again_by_itself() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let created = Rc::new(Cell::new(0usize));
                let factory: EmulationFactory = {
                    let created = created.clone();
                    Rc::new(move || {
                        created.set(created.get() + 1);
                        InputEmulation::from_backend(Box::new(DiesOnFirstEvent {
                            dies: created.get() == 1,
                        }))
                    })
                };
                let mut proxy =
                    EmulationProxy::with_factory(None, Some(factory), Rc::new(Cell::new(None)));
                proxy.warm_up();
                assert!(matches!(
                    next_event(&mut proxy).await,
                    EmulationEvent::EmulationEnabled
                ));
                let peer: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
                proxy.consume(
                    Event::Pointer(PointerEvent::Motion {
                        time: 0,
                        dx: 1.0,
                        dy: 0.0,
                    }),
                    peer,
                );
                // The session dies, is reported as such, and comes back.
                loop {
                    match next_event(&mut proxy).await {
                        EmulationEvent::EmulationDisabled => continue,
                        EmulationEvent::EmulationEnabled => break,
                        _ => panic!("unexpected emulation event"),
                    }
                }
                assert_eq!(created.get(), 2, "a second session was started");
                proxy.terminate().await;
            })
            .await;
    }

    #[test]
    fn session_addrs_match_by_full_fingerprint_identity() {
        let mut map = HashMap::new();
        let a: SocketAddr = "127.0.0.1:1000".parse().expect("addr");
        let b: SocketAddr = "127.0.0.2:2000".parse().expect("addr");
        let c: SocketAddr = "127.0.0.3:3000".parse().expect("addr");
        map.insert(a, "aa:bb".to_string());
        map.insert(b, "aa:bb".to_string());
        map.insert(c, "cc:dd".to_string());

        assert_eq!(
            session_addrs_for_fingerprint(&map, "aa:bb"),
            vec![a, b],
            "every live session of the identity must be returned"
        );
        assert_eq!(session_addrs_for_fingerprint(&map, "cc:dd"), vec![c]);
        assert!(
            session_addrs_for_fingerprint(&map, "aa").is_empty(),
            "a fingerprint prefix must not match"
        );
        assert!(session_addrs_for_fingerprint(&map, "aa:bb:cc").is_empty());
        assert!(session_addrs_for_fingerprint(&map, "").is_empty());
        assert!(session_addrs_for_fingerprint(&HashMap::new(), "aa:bb").is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn coalesce_queued_motion_merges_same_peer_and_preserves_order() {
        let (tx, mut rx) = channel::<ProxyRequest>();
        let mut peeked = None;
        let peer: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
        let other: SocketAddr = "127.0.0.2:4242".parse().expect("addr");

        tx.send(ProxyRequest::Input(
            Event::Pointer(PointerEvent::Motion {
                time: 2,
                dx: 3.5,
                dy: -1.5,
            }),
            peer,
        ))
        .expect("send");
        tx.send(ProxyRequest::Input(
            Event::Pointer(PointerEvent::Motion {
                time: 3,
                dx: -0.5,
                dy: 4.0,
            }),
            peer,
        ))
        .expect("send");
        tx.send(ProxyRequest::Input(
            Event::Pointer(PointerEvent::Button {
                time: 4,
                button: 1,
                state: 1,
            }),
            peer,
        ))
        .expect("send");
        tx.send(ProxyRequest::Input(
            Event::Pointer(PointerEvent::Motion {
                time: 5,
                dx: 10.0,
                dy: 10.0,
            }),
            other,
        ))
        .expect("send");

        let merged = coalesce_queued_motion(
            &mut rx,
            &mut peeked,
            Event::Pointer(PointerEvent::Motion {
                time: 1,
                dx: 1.0,
                dy: 2.0,
            }),
            peer,
        );
        assert_eq!(
            merged,
            Event::Pointer(PointerEvent::Motion {
                time: 3,
                dx: 4.0,
                dy: 4.5,
            })
        );

        // The button event must be yielded next in exact sequence.
        let Some(ProxyRequest::Input(next_ev, next_addr)) =
            next_proxy_request(&mut rx, &mut peeked).await
        else {
            panic!("expected button input next");
        };
        assert_eq!(next_addr, peer);
        assert_eq!(
            next_ev,
            Event::Pointer(PointerEvent::Button {
                time: 4,
                button: 1,
                state: 1,
            })
        );

        // And the motion from the other peer must follow without being merged into `peer`.
        let Some(ProxyRequest::Input(other_ev, other_addr)) =
            next_proxy_request(&mut rx, &mut peeked).await
        else {
            panic!("expected other peer motion next");
        };
        assert_eq!(other_addr, other);
        assert_eq!(
            other_ev,
            Event::Pointer(PointerEvent::Motion {
                time: 5,
                dx: 10.0,
                dy: 10.0,
            })
        );
    }

    use std::cell::RefCell;

    struct FakeListener {
        fingerprint: Option<String>,
        replies: Rc<RefCell<Vec<(SocketAddr, ProtoEvent)>>>,
    }

    #[async_trait::async_trait(?Send)]
    impl ListenerPort for FakeListener {
        async fn next(&mut self) -> Option<ListenEvent> {
            std::future::pending::<()>().await;
            unreachable!()
        }

        async fn reply(&self, addr: SocketAddr, event: ProtoEvent) {
            self.replies.borrow_mut().push((addr, event));
        }

        async fn reply_raw(&self, _addr: SocketAddr, _bytes: &[u8]) {}

        async fn get_certificate_fingerprint(&self, _addr: SocketAddr) -> Option<String> {
            self.fingerprint.clone()
        }

        async fn disconnect(&self, _addr: SocketAddr) {}

        async fn disconnect_fingerprint(&self, _fingerprint: &str) -> Vec<SocketAddr> {
            Vec::new()
        }

        fn request_port_change(&mut self, _port: u16) {}

        async fn port_changed(&mut self) -> Result<u16, ListenerCreationError> {
            std::future::pending::<()>().await;
            unreachable!()
        }

        async fn terminate(&mut self) {}
    }

    type RecordedReplies = Rc<RefCell<Vec<(SocketAddr, ProtoEvent)>>>;
    type ListenFixture = (ListenTask, Receiver<EmulationEvent>, RecordedReplies);

    fn listen_task(fingerprint: Option<&str>) -> ListenFixture {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let (clipboard_tx, _clipboard_rx) = channel();
        let (_reply_tx, reply_rx) = channel();
        let replies = Rc::new(RefCell::new(Vec::new()));
        let listener = FakeListener {
            fingerprint: fingerprint.map(str::to_string),
            replies: replies.clone(),
        };
        let proxy = EmulationProxy::new(
            Some(input_emulation::Backend::Dummy),
            Rc::new(Cell::new(None)),
        );
        let task = ListenTask {
            listener: Box::new(listener),
            emulation_proxy: proxy,
            request_rx,
            event_tx,
            clipboard_tx,
            reply_rx,
            devices: None,
            fingerprints: HashMap::new(),
            peer_caps: HashMap::new(),
            last_injected: Default::default(),
        };
        let _ = request_tx;
        (task, event_rx, replies)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enter_publishes_release_and_entered_before_acking() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (mut task, mut events, replies) = listen_task(Some("aa:bb"));
                let addr: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
                let mut deduper = EnterDeduper::default();
                task.handle_enter(
                    addr,
                    lan_mouse_proto::Position::Right,
                    7,
                    Some(0.25),
                    &mut deduper,
                )
                .await;

                assert!(matches!(
                    replies.borrow().as_slice(),
                    [(_, ProtoEvent::Ack(7))]
                ));
                assert!(matches!(
                    events.recv().now_or_never(),
                    Some(Some(EmulationEvent::ReleaseNotify))
                ));
                match events.recv().now_or_never() {
                    Some(Some(EmulationEvent::Entered {
                        pos, fingerprint, ..
                    })) => {
                        assert_eq!(pos, lan_mouse_ipc::Position::Right);
                        assert_eq!(fingerprint, "aa:bb");
                    }
                    _ => panic!("expected Entered"),
                }

                // A retransmitted serial is re-acked without publishing a second
                // hand-off or re-arming the backend.
                task.handle_enter(
                    addr,
                    lan_mouse_proto::Position::Right,
                    7,
                    Some(0.25),
                    &mut deduper,
                )
                .await;
                assert_eq!(replies.borrow().len(), 2);
                assert!(events.recv().now_or_never().is_none());

                task.emulation_proxy.terminate().await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enter_without_a_fingerprint_is_ignored() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (mut task, mut events, replies) = listen_task(None);
                let addr: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
                let mut deduper = EnterDeduper::default();
                task.handle_enter(addr, lan_mouse_proto::Position::Left, 1, None, &mut deduper)
                    .await;
                assert!(replies.borrow().is_empty());
                assert!(events.recv().now_or_never().is_none());
                task.emulation_proxy.terminate().await;
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn enter_at_crosses_an_in_memory_wire_and_is_acked() {
        use lan_mouse_test_support::{
            transport::{LinkConfig, memory_link},
            wire::encode,
        };

        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (mut sender, mut receiver) =
                    memory_link(LinkConfig::default(), LinkConfig::default());
                let (mut task, mut events, replies) = listen_task(Some("aa:bb"));
                let addr: SocketAddr = "127.0.0.1:4242".parse().expect("addr");
                let mut deduper = EnterDeduper::default();

                let enter = ProtoEvent::EnterAt {
                    pos: lan_mouse_proto::Position::Right,
                    serial: 9,
                    along: 0.25,
                };
                assert_eq!(sender.send(encode(enter)), 1);
                let bytes = receiver.recv().await.expect("EnterAt datagram");
                let decoded = ProtoEvent::try_from(bytes.as_slice()).expect("decode");
                match decoded {
                    ProtoEvent::EnterAt { pos, serial, along } => {
                        task.handle_enter(addr, pos, serial, Some(along), &mut deduper)
                            .await
                    }
                    _ => panic!("expected EnterAt"),
                }

                // The listener's Ack is encoded and sent back over the same
                // in-memory link; the sender decodes it without any real socket.
                let reply = replies.borrow().first().cloned().expect("listener replied");
                assert_eq!(receiver.send(encode(reply.1)), 1);
                let ack_bytes = sender.recv().await.expect("Ack datagram");
                assert!(matches!(
                    ProtoEvent::try_from(ack_bytes.as_slice()).expect("decode ack"),
                    ProtoEvent::Ack(9)
                ));

                // The hand-off is published before/independently from the Ack.
                assert!(matches!(
                    events.recv().now_or_never(),
                    Some(Some(EmulationEvent::ReleaseNotify))
                ));
                assert!(matches!(
                    events.recv().now_or_never(),
                    Some(Some(EmulationEvent::Entered { .. }))
                ));

                task.emulation_proxy.terminate().await;
            })
            .await;
    }
}
