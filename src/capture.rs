use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, InputCapture, InputCaptureError, Position,
};
use input_event::{Event, KeyboardEvent, PointerEvent, scancode};
use lan_mouse_proto::ProtoEvent;
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::handoff::outgoing::{EnterTick, Outgoing, Verdict};
use crate::handoff_trace;
use crate::{
    coalesce::MotionCoalescer,
    connect::{LanMouseConnection, LanMouseConnectionError},
};

/// Minimal connection surface used by the capture task.
///
/// Boxed so tests can drive the task with a deterministic fake instead of a
/// real DTLS/UDP connection; production uses [`LanMouseConnection`].
#[async_trait::async_trait(?Send)]
pub(crate) trait CaptureConnection {
    fn peer_supports_enter_ack(&self, handle: CaptureHandle) -> bool;
    fn peer_supports_serialized_leave(&self, handle: CaptureHandle) -> bool;
    fn peer_supports_edge_coordinate(&self, handle: CaptureHandle) -> bool;
    /// Whether the peer advertised the optional protocol feature `cap`.
    /// Test fakes speak no optional feature by default.
    fn peer_supports(&self, _handle: CaptureHandle, _cap: u32) -> bool {
        false
    }
    fn peer_rtt_ms(&self, handle: CaptureHandle) -> Option<u32>;
    /// Address the outgoing link of `handle` talks to, for logs.
    fn peer_addr(&self, _handle: CaptureHandle) -> Option<std::net::SocketAddr> {
        None
    }
    fn is_connected(&self, handle: CaptureHandle) -> bool;
    fn ensure_connected(&self, handle: CaptureHandle);
    async fn send_with_grace(
        &self,
        event: ProtoEvent,
        handle: CaptureHandle,
        grace: Duration,
    ) -> Result<(), LanMouseConnectionError>;
    async fn send_now(
        &self,
        event: ProtoEvent,
        handle: CaptureHandle,
    ) -> Result<(), LanMouseConnectionError>;
    async fn recv(&mut self) -> (CaptureHandle, ProtoEvent);
    async fn disconnect(&self, handle: CaptureHandle);
    async fn drop_transport(&self, handle: CaptureHandle);
    /// Close every link and dial nothing more: the capture task has stopped.
    async fn shut_down(&self) {}
}

#[async_trait::async_trait(?Send)]
impl CaptureConnection for LanMouseConnection {
    async fn shut_down(&self) {
        LanMouseConnection::shut_down(self).await
    }

    fn peer_supports_enter_ack(&self, handle: CaptureHandle) -> bool {
        LanMouseConnection::peer_supports_enter_ack(self, handle)
    }

    fn peer_supports_serialized_leave(&self, handle: CaptureHandle) -> bool {
        LanMouseConnection::peer_supports_serialized_leave(self, handle)
    }

    fn peer_supports_edge_coordinate(&self, handle: CaptureHandle) -> bool {
        LanMouseConnection::peer_supports_edge_coordinate(self, handle)
    }

    fn peer_supports(&self, handle: CaptureHandle, cap: u32) -> bool {
        LanMouseConnection::peer_supports(self, handle, cap)
    }

    fn peer_addr(&self, handle: CaptureHandle) -> Option<std::net::SocketAddr> {
        LanMouseConnection::peer_addr(self, handle)
    }

    fn peer_rtt_ms(&self, handle: CaptureHandle) -> Option<u32> {
        LanMouseConnection::peer_rtt_ms(self, handle)
    }

    fn is_connected(&self, handle: CaptureHandle) -> bool {
        LanMouseConnection::is_connected(self, handle)
    }

    fn ensure_connected(&self, handle: CaptureHandle) {
        LanMouseConnection::ensure_connected(self, handle);
    }

    async fn send_with_grace(
        &self,
        event: ProtoEvent,
        handle: CaptureHandle,
        grace: Duration,
    ) -> Result<(), LanMouseConnectionError> {
        LanMouseConnection::send_with_grace(self, event, handle, grace).await
    }

    async fn send_now(
        &self,
        event: ProtoEvent,
        handle: CaptureHandle,
    ) -> Result<(), LanMouseConnectionError> {
        LanMouseConnection::send_now(self, event, handle).await
    }

    async fn recv(&mut self) -> (CaptureHandle, ProtoEvent) {
        LanMouseConnection::recv(self).await
    }

    async fn disconnect(&self, handle: CaptureHandle) {
        LanMouseConnection::disconnect(self, handle).await;
    }

    async fn drop_transport(&self, handle: CaptureHandle) {
        LanMouseConnection::drop_transport(self, handle).await;
    }
}

/// Builds a capture backend in place of the OS selection (desk simulator).
///
/// Called again whenever the capture session is recreated (reenable after a
/// backend failure), exactly like [`InputCapture::new`] is for OS backends.
pub(crate) type CaptureFactory = Rc<dyn Fn() -> InputCapture>;

/// The last pointer motion a remote peer injected into this machine, shared
/// by the emulation (which writes it) and the capture task (which reads it to
/// tell a return push at the entry edge from settling jitter there).
pub(crate) type LastInjected = Rc<Cell<(f64, f64)>>;

pub(crate) struct Capture {
    last_injected: LastInjected,
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
    selected_backend: Rc<Cell<Option<input_capture::Backend>>>,
}

pub(crate) enum ICaptureEvent {
    /// The local pointer entered the capture zone of an incoming connection
    /// (local take-back). Carries the normalised crossing coordinate along
    /// the edge when the backend reported one (`BeginAt`), so the return
    /// hand-off puts the peer's cursor back where this one left.
    CaptureBegin(CaptureHandle, Option<f32>),
    /// capture disabled
    CaptureDisabled,
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is only triggered when the capture was
    /// explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// The previously active client was left, i.e. capture
    /// was released for the given handle. Mirrors
    /// [`ICaptureEvent::ClientEntered`] for the leave side
    /// and fires on every release path (release-bind chord,
    /// remote `Leave`, explicit `Release` request, send
    /// failure, or destroy of the active capture).
    ClientLeft(u64),
    /// A peer reported its keyboard lock state on the outgoing connection.
    RemoteLocks(CaptureHandle, crate::lock_sync::Locks),
    /// A peer sent part of its monitor layout on the outgoing connection.
    RemoteDisplay(CaptureHandle, crate::edge_map::DisplayPart),
    /// A peer said where it placed this PC, on the outgoing connection.
    RemotePlacement(CaptureHandle, crate::edge_map::Placement),
    /// A peer asked for this PC's diagnostic logs, on the outgoing connection.
    LogRequest(CaptureHandle, u32),
    /// A switch hotkey was typed while driving `from` (see
    /// [`crate::switch_hotkey`]); the service picks the target PC.
    Switch {
        target: crate::switch_hotkey::SwitchTarget,
        from: Option<CaptureHandle>,
    },
    /// The backend cannot start a capture by itself: walk the local pointer
    /// into this edge so its barrier starts it (see [`Capture::enter`]).
    PushPointer(CaptureHandle, Position),
    /// A drag reached the edge with `drag_across = "cross"`: let go of these
    /// buttons on this machine before the capture is retried.
    ReleaseLocalButtons(Vec<u32>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

#[derive(Clone, Debug)]
enum CaptureRequest {
    /// pre-establish the connection for an active client
    Connect(CaptureHandle),
    /// capture must release the mouse
    Release,
    /// add a capture client
    Create(CaptureHandle, Position, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// explicit user disconnect: revoke/close the outgoing transport
    Disconnect(CaptureHandle),
    /// close the outgoing transport without notifying the peer (the client
    /// entry was deleted/merged: the peer must not see an explicit disconnect)
    DropTransport(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    /// scale the motion of a client (1.0 = unchanged)
    SetSensitivity(CaptureHandle, f64),
    /// replace the capabilities this machine may use on the client
    SetOutgoingCaps(CaptureHandle, lan_mouse_ipc::Capabilities),
    /// edge a remote peer entered through while it drives this machine;
    /// `None` means no peer is driving us
    SetRemotePeer(Option<lan_mouse_ipc::Position>),
    /// what a drag that reaches the edge does
    SetDragAcross(lan_mouse_ipc::DragAcross),
    /// send this machine's keyboard lock state to the client
    SendLocks(CaptureHandle, crate::lock_sync::Locks),
    /// send extension events (monitor layout, placement) to the client when
    /// it advertised the capability bit
    SendEvents(CaptureHandle, u32, Vec<ProtoEvent>),
    /// pixel-for-pixel crossing conversion for the client (`None` =
    /// proportional)
    SetEdgeMap(CaptureHandle, Option<crate::edge_map::LiteralEdge>),
    /// do not forward lock keys until the given instant (a lock key was just
    /// injected locally)
    SuppressLockKeys(Instant),
    /// move the keyboard and mouse to this client now (hotkey / "go to")
    Enter(CaptureHandle),
}

/// The first seconds of an outgoing hand-off (see [`crate::handoff_stats`]):
/// the motion the OS delivered and the packets sent for it.
struct ControllerWindow {
    client: CaptureHandle,
    peer: Option<String>,
    serial: Option<u32>,
    began: Instant,
    /// `Begin` to the peer's `Ack`
    ack_us: Option<u64>,
    capture: crate::handoff_stats::WindowStats,
    send: crate::handoff_stats::WindowStats,
    /// how long each motion waited between the OS hook and this task, µs
    /// (Windows only)
    queue_us: Vec<u64>,
}

/// Whether `backend` stamps motion with [`input_capture::capture_clock_origin`].
fn stamps_with_service_clock(backend: input_capture::Backend) -> bool {
    #[cfg(windows)]
    {
        matches!(backend, input_capture::Backend::Windows)
    }
    #[cfg(not(windows))]
    {
        let _ = backend;
        false
    }
}

impl Capture {
    /// OS backend only; the service uses [`Self::with_factory`].
    #[cfg(test)]
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
        motion_batch_ms: u64,
        connect_grace_ms: u64,
    ) -> Self {
        Self::with_factory(
            backend,
            None,
            conn,
            release_bind,
            motion_batch_ms,
            connect_grace_ms,
        )
    }

    /// Like [`Capture::new`]; a `custom_backend` replaces the OS backend.
    pub(crate) fn with_factory(
        backend: Option<input_capture::Backend>,
        custom_backend: Option<CaptureFactory>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
        motion_batch_ms: u64,
        connect_grace_ms: u64,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let cancellation_token = CancellationToken::new();
        let selected_backend: Rc<Cell<Option<input_capture::Backend>>> = Default::default();
        let last_injected = LastInjected::default();
        let capture_task = CaptureTask::new(TaskParts {
            last_injected: last_injected.clone(),
            backend,
            custom_backend,
            cancellation_token: cancellation_token.clone(),
            conn: Box::new(conn),
            motion_batch_ms,
            grace: Duration::from_millis(connect_grace_ms),
            release_bind,
            event_tx,
            request_rx,
            selected_backend: selected_backend.clone(),
        });
        let task = spawn_local(capture_task.run());
        Self {
            last_injected,
            cancellation_token,
            request_tx,
            task,
            event_rx,
            selected_backend,
        }
    }

    /// The capture backend that was actually selected, once initialized.
    pub(crate) fn backend(&self) -> Option<input_capture::Backend> {
        self.selected_backend.get()
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .ok()
            .unwrap_or_default();
    }

    /// Warm up the connection for `handle` so the first capture does not
    /// have to pay the DTLS handshake.
    pub(crate) fn connect(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Connect(handle))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: lan_mouse_ipc::Position,
        capture_type: CaptureType,
    ) {
        let pos = to_capture_pos(pos);
        self.request_tx
            .send(CaptureRequest::Create(handle, pos, capture_type))
            .ok()
            .unwrap_or_default();
    }

    /// Scale the motion forwarded to a client.
    /// Update the capabilities allowed in the outgoing direction for a client.
    ///
    /// Events that need a capability the user did not grant are dropped by
    /// the capture task instead of being sent to the peer.
    /// Send this machine's keyboard lock state to `handle` (only when the
    /// peer advertised lock sync).
    pub(crate) fn send_locks(&self, handle: CaptureHandle, locks: crate::lock_sync::Locks) {
        self.request_tx
            .send(CaptureRequest::SendLocks(handle, locks))
            .ok()
            .unwrap_or_default();
    }

    /// Send extension events to `handle` when the peer advertised
    /// `capability` (legacy peers close the link on an unknown event).
    pub(crate) fn send_events(
        &self,
        handle: CaptureHandle,
        capability: u32,
        events: Vec<ProtoEvent>,
    ) {
        self.request_tx
            .send(CaptureRequest::SendEvents(handle, capability, events))
            .ok()
            .unwrap_or_default();
    }

    /// Convert crossing coordinates for `handle` pixel for pixel (`None`:
    /// pass them through, the proportional mapping).
    pub(crate) fn set_edge_map(
        &self,
        handle: CaptureHandle,
        map: Option<crate::edge_map::LiteralEdge>,
    ) {
        self.request_tx
            .send(CaptureRequest::SetEdgeMap(handle, map))
            .ok()
            .unwrap_or_default();
    }

    /// Stop forwarding lock keys for a moment: a lock key was just injected
    /// here and must not be captured and sent back to the peer.
    pub(crate) fn suppress_lock_keys(&self, until: Instant) {
        self.request_tx
            .send(CaptureRequest::SuppressLockKeys(until))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn set_outgoing_caps(
        &self,
        handle: CaptureHandle,
        caps: lan_mouse_ipc::Capabilities,
    ) {
        self.request_tx
            .send(CaptureRequest::SetOutgoingCaps(handle, caps))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn set_sensitivity(&self, handle: CaptureHandle, scale: f64) {
        self.request_tx
            .send(CaptureRequest::SetSensitivity(handle, scale))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .ok()
            .unwrap_or_default();
    }

    /// Close the outgoing transport of a client after an explicit user
    /// disconnect. The service marks the client inactive first so the
    /// reconnect loop does not restart it.
    pub(crate) fn disconnect(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Disconnect(handle))
            .ok()
            .unwrap_or_default();
    }

    /// Close the outgoing transport of a client without telling the peer.
    ///
    /// Used when the client entry disappears (deleted, config reload, merged
    /// duplicate): an explicit-disconnect notification would deactivate the
    /// peer's own configured client for us, which is not what a local bookkeeping
    /// change means. The service removes the client from the manager first, so
    /// the connection layer sees it as inactive and does not reconnect.
    pub(crate) fn drop_transport(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::DropTransport(handle))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) fn release(&self) {
        self.request_tx
            .send(CaptureRequest::Release)
            .ok()
            .unwrap_or_default();
    }

    /// Move the keyboard and mouse to `handle` now, as if the pointer had
    /// crossed its edge. Backends that cannot start a capture by themselves
    /// answer with [`ICaptureEvent::PushPointer`].
    pub(crate) fn enter(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Enter(handle))
            .ok()
            .unwrap_or_default();
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        self.event_rx.recv().await.expect("channel closed")
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }

    /// What a drag that reaches the edge does.
    pub(crate) fn set_drag_across(&self, policy: lan_mouse_ipc::DragAcross) {
        let _ = self.request_tx.send(CaptureRequest::SetDragAcross(policy));
    }

    /// A remote peer started driving this machine from `peer`'s edge, or
    /// stopped driving it (`None`).
    /// Shared with the emulation, which records what peers inject.
    pub(crate) fn last_injected(&self) -> LastInjected {
        self.last_injected.clone()
    }

    pub(crate) fn set_remote_peer(&self, peer: Option<lan_mouse_ipc::Position>) {
        let _ = self.request_tx.send(CaptureRequest::SetRemotePeer(peer));
    }
}

/// Base cadence for checking `Enter` retransmission and connection grace expiry.
const ENTER_RETRY_TICK: Duration = Duration::from_millis(25);
/// Minimum adaptive `Enter` retransmission interval.
const ENTER_RETRY_MIN: Duration = Duration::from_millis(25);
/// Maximum adaptive `Enter` retransmission interval on high-RTT links.
const ENTER_RETRY_MAX: Duration = Duration::from_millis(100);
/// Default `Enter` retransmission interval before the first RTT sample arrives.
const ENTER_RETRY_DEFAULT: Duration = Duration::from_millis(35);
/// Minimum interval between `Enter` packets paired with input while the
/// hand-off is still unacknowledged. The regular retry timer only fires every
/// 25-100 ms, which would stall the first click or movement after a lost
/// `Enter` for that long; pairing repairs it within a couple of milliseconds
/// without flooding the link with hand-off packets.
const ENTER_PAIR_THROTTLE: Duration = Duration::from_millis(5);
/// Maximum time a discrete event (`Button`, `Keyboard`, `Enter`) may wait for
/// an in-flight connection attempt on a single capture loop iteration before
/// falling back to the `disconnected_since` grace tracker.
const DISCRETE_SEND_BUDGET: Duration = Duration::from_millis(15);
/// How long after a remote peer starts driving this machine an incoming
/// (`EnterOnly`) capture begin is treated as settling jitter instead of a local
/// take-back request.
///
/// While the peer drives, the injected absolute pointer is parked 1-2 px inside
/// the shared edge; every barrier re-activation there reports a `Begin` on the
/// incoming capture and used to become a `request_handoff(addr, None)` - the
/// observed `along=None` storm (up to 10 requests/s). A deliberate local
/// take-back after this short dwell is still reported (once per driving
/// session; the service retries a request until the peer confirms).
const REMOTE_ENTRY_DWELL: Duration = Duration::from_millis(300);
/// How often a drag held at an edge checks whether its button is up again.
const DRAG_HOLD_POLL: Duration = Duration::from_millis(20);
/// How often the motion coalescing ratio is logged.
const STATS_INTERVAL: Duration = Duration::from_secs(10);

/// Compute the adaptive `Enter` retransmission interval from the smoothed RTT.
///
/// Uses `clamp(2 * rtt, 25ms, 100ms)` when RTT is known and `35ms` otherwise so
/// a lost `Enter` on a LAN/Wi-Fi link recovers quickly without flooding a slow
/// or congested link with duplicate handoff packets.
fn adaptive_enter_retry_interval(rtt_ms: Option<u32>) -> Duration {
    match rtt_ms {
        Some(rtt) => Duration::from_millis(u64::from(rtt).saturating_mul(2))
            .clamp(ENTER_RETRY_MIN, ENTER_RETRY_MAX),
        None => ENTER_RETRY_DEFAULT,
    }
}

/// Signed component of a pointer motion that points out of the screen edge the
/// peer entered through, in logical px.
///
/// Positive values are the hand-off's activation residual (the compositor's
/// warp and the push's backswing); negative values are forward motion that
/// carries the remote cursor into its screen. `Position` is the local capture's
/// peer position (the side the pointer is leaving through), so the receiver
/// sees the opposite edge and the reverse direction is the crossing axis
/// reversed.
fn handoff_outward_px(pos: Position, dx: f64, dy: f64) -> f64 {
    match pos {
        // The peer sits left, so crossing motion is negative dx and reverse is
        // positive dx.
        Position::Left => dx,
        Position::Right => -dx,
        Position::Top => dy,
        Position::Bottom => -dy,
    }
}

/// Debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = $prev
            .get()
            .is_none_or(|instant: Instant| instant.elapsed() > $dur);
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    /// see [`LastInjected`]
    last_injected: LastInjected,
    backend: Option<input_capture::Backend>,
    /// replaces `backend` when set (desk simulator)
    custom_backend: Option<CaptureFactory>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Position, CaptureType)>,
    coalescer: MotionCoalescer,
    conn: Box<dyn CaptureConnection>,
    /// the hand-off this PC's mouse is in, if any (see [`Outgoing`])
    outgoing: Outgoing,
    /// When the current hand-off began; used to log the first motion latency
    /// (debug only).
    handoff_begin_at: Option<Instant>,
    /// Opt-in trace: local capture-to-capture motion gaps during the first
    /// 500 ms after a Begin, to separate source cadence from network jitter.
    trace_window_until: Option<Instant>,
    trace_last_motion: Option<Instant>,
    /// the first seconds of the current outgoing hand-off, for the
    /// connection log
    handoff_window: Option<ControllerWindow>,
    /// per-client motion scale (1.0 = unchanged)
    sensitivity: HashMap<CaptureHandle, f64>,
    /// literal crossing conversions; clients without one are proportional
    edge_maps: HashMap<CaptureHandle, crate::edge_map::LiteralEdge>,
    /// capabilities allowed in the outgoing direction, per client
    outgoing_caps: HashMap<CaptureHandle, lan_mouse_ipc::Capabilities>,
    /// lock keys are not forwarded before this instant (see
    /// [`CaptureRequest::SuppressLockKeys`])
    lock_keys_suppressed_until: Option<Instant>,
    /// edge a remote peer entered through while it drives this machine
    /// (`None` = no peer is driving us)
    remote_peer: Option<lan_mouse_ipc::Position>,
    /// When the remote peer started driving this machine (edge change or
    /// `None` -> `Some`), used for the incoming-capture take-back dwell.
    remote_peer_since: Option<Instant>,
    /// what a drag that reaches the edge does
    drag_across: lan_mouse_ipc::DragAcross,
    /// buttons this machine already let go of for a drag that crossed
    /// (`drag_across = "cross"`); their physical release, which arrives while
    /// captured, belongs to nobody and is not forwarded
    drag_released: std::collections::HashSet<u32>,
    /// an edge whose barrier is away while a drag holds at it
    held_drag: Option<(CaptureHandle, Position)>,
    /// key and button releases to send to the peer again
    release_repeats: crate::release_repeat::ReleaseRepeats,
    /// Whether a local take-back request was already surfaced for the current
    /// remote-driving session. The service retries a `request_handoff` until
    /// the peer confirms, so one request per session is enough; repeated
    /// incoming-capture begins are the `along=None` storm.
    enter_only_take_back_sent: bool,
    /// how long a failed motion send may stay down before the capture is
    /// released, matching `connect_grace_ms`
    grace: Duration,
    /// when the active connection was first seen as down
    disconnected_since: Option<Instant>,
    event_tx: Sender<ICaptureEvent>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    /// fixed way home: Right Shift held alone for 3 s
    emergency: crate::emergency_release::EmergencyRelease,
    /// AltGr + Right Shift (+ digit) while driving a peer
    switch_hotkey: crate::switch_hotkey::SwitchHotkey,
    /// an `Enter` request answered with a pointer push, and when
    pushed_entry: Option<(CaptureHandle, Instant)>,
    /// motion after a pushed entry began is our own push, not the user's
    drop_motion_until: Option<Instant>,
    request_rx: Receiver<CaptureRequest>,
    selected_backend: Rc<Cell<Option<input_capture::Backend>>>,
}

/// Everything [`CaptureTask::new`] needs; the rest of the task starts empty.
struct TaskParts {
    last_injected: LastInjected,
    backend: Option<input_capture::Backend>,
    custom_backend: Option<CaptureFactory>,
    cancellation_token: CancellationToken,
    conn: Box<dyn CaptureConnection>,
    motion_batch_ms: u64,
    grace: Duration,
    release_bind: Vec<scancode::Linux>,
    event_tx: Sender<ICaptureEvent>,
    request_rx: Receiver<CaptureRequest>,
    selected_backend: Rc<Cell<Option<input_capture::Backend>>>,
}

impl CaptureTask {
    /// The only place that lists the task's fields: tests build tasks through
    /// [`Self::for_test`], so a new field does not break them.
    fn new(parts: TaskParts) -> Self {
        Self {
            last_injected: parts.last_injected,
            backend: parts.backend,
            custom_backend: parts.custom_backend,
            cancellation_token: parts.cancellation_token,
            captures: Default::default(),
            coalescer: MotionCoalescer::new(parts.motion_batch_ms),
            outgoing_caps: Default::default(),
            lock_keys_suppressed_until: None,
            conn: parts.conn,
            outgoing: Outgoing::default(),
            handoff_begin_at: None,
            trace_window_until: None,
            trace_last_motion: None,
            handoff_window: None,
            sensitivity: Default::default(),
            edge_maps: Default::default(),
            remote_peer: None,
            remote_peer_since: None,
            drag_across: Default::default(),
            drag_released: Default::default(),
            held_drag: None,
            release_repeats: Default::default(),
            enter_only_take_back_sent: false,
            grace: parts.grace,
            disconnected_since: None,
            event_tx: parts.event_tx,
            request_rx: parts.request_rx,
            release_bind: Rc::new(RefCell::new(parts.release_bind)),
            emergency: Default::default(),
            switch_hotkey: Default::default(),
            pushed_entry: None,
            drop_motion_until: None,
            selected_backend: parts.selected_backend,
        }
    }

    /// A task on the dummy backend with coalescing off (every motion is
    /// observable on its own), a 1 s connect grace and no captures. Returns
    /// the `ICaptureEvent` receiver the service would read.
    #[cfg(test)]
    fn for_test(conn: Box<dyn CaptureConnection>) -> (Self, Receiver<ICaptureEvent>) {
        let (event_tx, event_rx) = channel();
        let (_request_tx, request_rx) = channel();
        let task = Self::new(TaskParts {
            last_injected: Default::default(),
            backend: Some(input_capture::Backend::Dummy),
            custom_backend: None,
            cancellation_token: CancellationToken::new(),
            conn,
            motion_batch_ms: 0,
            grace: Duration::from_millis(1000),
            release_bind: Vec::new(),
            event_tx,
            request_rx,
            selected_backend: Default::default(),
        });
        (task, event_rx)
    }
}

impl CaptureTask {
    fn add_capture(&mut self, handle: CaptureHandle, pos: Position, capture_type: CaptureType) {
        self.captures.push((handle, pos, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    fn is_default_capture_at(&self, pos: Position) -> bool {
        self.captures
            .iter()
            .any(|&(_, p, t)| p == pos && t == CaptureType::Default)
    }

    // Position of a registered capture, if it still exists.
    //
    // A backend event can legitimately arrive for a handle that was destroyed
    // in the meantime: when two captures share a screen edge (a Default one
    // and the incoming EnterOnly one), InputCapture fans one backend event out
    // to every id at that position and queues the copies; a Destroy request
    // processed before the queued copy is consumed leaves the copy pointing at
    // a dead handle. Dropping such an event is the only correct behaviour
    // (panicking took the whole service down).
    fn get_pos(&self, handle: CaptureHandle) -> Option<Position> {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .map(|(_, pos, _)| *pos)
    }

    // Capture type of a registered capture, if it still exists.
    fn get_type(&self, handle: CaptureHandle) -> Option<CaptureType> {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .map(|(_, _, capture_type)| *capture_type)
    }

    /// Update the edge a remote peer drives this machine from.
    ///
    /// A change of edge (including `None`<->`Some`) starts a new
    /// remote-driving session: the settling dwell restarts and a new local
    /// take-back request is allowed once. Re-sending the same edge (the
    /// service repeats it for retransmitted `Enter`s) keeps the state, so the
    /// one-request-per-session gate cannot be reset by a duplicate `Enter`.
    fn update_remote_peer(&mut self, peer: Option<lan_mouse_ipc::Position>) {
        if self.remote_peer == peer {
            return;
        }
        log::debug!("remote peer driving this machine changed: {peer:?}");
        self.remote_peer = peer;
        self.remote_peer_since = peer.map(|_| Instant::now());
        self.enter_only_take_back_sent = false;
    }

    /// Whether an incoming (`EnterOnly`) capture begin should be surfaced as a
    /// local take-back request.
    ///
    /// While a remote peer drives this machine, its injected absolute pointer
    /// is parked right at the shared edge; every barrier re-activation there
    /// (activation residual, compositor warp, injected jitter) reports a
    /// `Begin` on the incoming capture. Surfacing all of them made the service
    /// send a `request_handoff(addr, None)` per activation - the observed
    /// `along=None` storm (up to 10 per second), each release re-arming the
    /// barrier for the next one. The service retries an unconfirmed take-back
    /// request on its own, so a single request per remote-driving session is
    /// enough:
    ///
    /// * begins during [`REMOTE_ENTRY_DWELL`] after the peer started driving are
    ///   settling jitter and are ignored;
    /// * further begins in the same session are ignored (already requested);
    /// * after the dwell the first genuine local take-back is still reported,
    ///   and a new remote-driving session re-arms the gate.
    fn should_report_enter_only_begin(&mut self, capture_type: CaptureType) -> bool {
        if capture_type != CaptureType::EnterOnly || self.remote_peer.is_none() {
            return true;
        }
        if self.enter_only_take_back_sent {
            log::debug!(
                "ignoring repeated incoming-capture begin: take-back already requested for this remote session"
            );
            return false;
        }
        // Within the dwell a begin is settling jitter unless the peer's last
        // injected motion pushed out through the entry edge: that is a
        // return, however soon it comes (a backend that sees the injected
        // pointer touch its capture strip, like layer-shell, reports nothing
        // else, so the dwell used to keep the cursor on this screen).
        if self
            .remote_peer_since
            .is_some_and(|since| since.elapsed() < REMOTE_ENTRY_DWELL)
            && !self.last_injected_pushes_out()
        {
            log::debug!("ignoring incoming-capture begin during the remote-entry dwell");
            return false;
        }
        self.enter_only_take_back_sent = true;
        true
    }

    /// A capture began: decide what a drag (a held mouse button) does. `false`
    /// means the capture was given back and nothing crosses this time.
    ///
    /// - `hold`: the cursor stays at the edge until the button is let go;
    /// - `cross`: the button is let go on this machine (the drag ends at the
    ///   edge) and the next push crosses. The release must happen with the
    ///   pointer free: input injected during a capture would be captured too.
    async fn drag_allows_crossing(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
    ) -> Result<bool, CaptureError> {
        let held = capture.held_buttons().await.unwrap_or_default();
        if held.is_empty() {
            self.drag_released.clear();
            return Ok(true);
        }
        match self.drag_across {
            lan_mouse_ipc::DragAcross::Hold => {
                log::debug!("holding a drag at the edge: buttons {held:?} are down");
                capture.release().await?;
                // Take the barrier away while the button is down: the
                // pointer then rests at the edge like on a plain screen,
                // instead of activating and being released on every push.
                if let Some(pos) = self.get_pos(handle) {
                    capture.destroy(handle).await?;
                    self.held_drag = Some((handle, pos));
                }
                Ok(false)
            }
            lan_mouse_ipc::DragAcross::Cross => {
                if held
                    .iter()
                    .all(|button| self.drag_released.contains(button))
                {
                    return Ok(true);
                }
                capture.release().await?;
                self.drag_released.extend(held.iter().copied());
                self.event_tx
                    .send(ICaptureEvent::ReleaseLocalButtons(held))
                    .ok()
                    .unwrap_or_default();
                Ok(false)
            }
        }
    }

    /// A drag held at the edge: once every button is up again, put the
    /// barrier back.
    async fn resume_held_drag(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        if !capture.held_buttons().await.unwrap_or_default().is_empty() {
            return Ok(());
        }
        if let Some((handle, pos)) = self.held_drag.take() {
            // the client may have gone meanwhile
            if self.get_pos(handle) == Some(pos) {
                log::debug!("drag over: restoring the {pos} edge");
                capture.create(handle, pos).await?;
            }
        }
        Ok(())
    }

    /// Someone used this machine's own mouse while a peer drives it: the last
    /// hand that moved wins, so ask the peer to let go (the same take-back an
    /// incoming-capture begin requests), once per driving session.
    fn on_local_activity(&mut self, handle: CaptureHandle, capture_type: CaptureType) {
        if capture_type != CaptureType::EnterOnly
            || self.remote_peer.is_none()
            || self.enter_only_take_back_sent
        {
            return;
        }
        log::info!("this machine's own mouse moved while a peer drives it: taking control back");
        self.enter_only_take_back_sent = true;
        self.event_tx
            .send(ICaptureEvent::CaptureBegin(handle, None))
            .ok()
            .unwrap_or_default();
    }

    /// Whether the last motion a peer injected points out of this screen
    /// through the edge it entered by.
    fn last_injected_pushes_out(&self) -> bool {
        let Some(edge) = self.remote_peer else {
            return false;
        };
        let (dx, dy) = self.last_injected.get();
        match edge {
            lan_mouse_ipc::Position::Left => dx < 0.0,
            lan_mouse_ipc::Position::Right => dx > 0.0,
            lan_mouse_ipc::Position::Top => dy < 0.0,
            lan_mouse_ipc::Position::Bottom => dy > 0.0,
        }
    }

    /// Send the keyboard lock state to a peer that understands lock sync.
    async fn send_locks(&self, handle: CaptureHandle, locks: crate::lock_sync::Locks) {
        if !self
            .conn
            .peer_supports(handle, lan_mouse_proto::capabilities::LOCK_SYNC)
        {
            return;
        }
        let event = ProtoEvent::LockState {
            known: locks.known,
            on: locks.on,
        };
        if let Err(e) = self.conn.send_now(event, handle).await {
            log::debug!("could not send the lock state to client {handle}: {e}");
        }
    }

    /// Send extension events to a peer that advertised `capability`.
    async fn send_events(&self, handle: CaptureHandle, capability: u32, events: Vec<ProtoEvent>) {
        if !self.conn.peer_supports(handle, capability) {
            return;
        }
        for event in events {
            if let Err(e) = self.conn.send_now(event, handle).await {
                log::debug!("could not send {event} to client {handle}: {e}");
                return;
            }
        }
    }

    fn set_edge_map(&mut self, handle: CaptureHandle, map: Option<crate::edge_map::LiteralEdge>) {
        match map {
            Some(map) => self.edge_maps.insert(handle, map),
            None => self.edge_maps.remove(&handle),
        };
    }

    async fn run(mut self) {
        self.run_until_cancelled().await;
        // The capture task owns the connection: once it stops, nothing may
        // dial again with this PC's identity (see `LanMouseConnection::shut_down`).
        self.conn.shut_down().await;
    }

    async fn run_until_cancelled(&mut self) {
        let mut recovery = crate::recovery::Recovery::default();
        loop {
            let started = Instant::now();
            let result = self.do_capture().await;
            if self.cancellation_token.is_cancelled() {
                return;
            }
            // The backend stopped under the service (a portal session lost
            // across a suspend, hooks dropped, the display server gone): start
            // it again by itself, unless the user denied the permission.
            let retry_in = match result {
                Err(e) if e.cancelled_by_user() => {
                    log::warn!(
                        "input capture permission was denied; enable capture again to retry"
                    );
                    None
                }
                result => {
                    let why = match &result {
                        Err(e) => e.to_string(),
                        Ok(()) => "the backend closed".to_string(),
                    };
                    match recovery.after_failure(started.elapsed()) {
                        Some(delay) => {
                            log::warn!(
                                "input capture stopped ({why}); restarting it in {} s (attempt {})",
                                delay.as_secs(),
                                recovery.attempts
                            );
                            crate::conn_log::record(
                                "backend.restart",
                                serde_json::json!({
                                    "backend": "capture",
                                    "reason": why,
                                    "attempt": recovery.attempts,
                                    "in_s": delay.as_secs(),
                                }),
                            );
                            Some(delay)
                        }
                        None => {
                            log::warn!(
                                "input capture stopped ({why}) after {} automatic restarts; enable capture again to retry",
                                recovery.attempts
                            );
                            None
                        }
                    }
                }
            };
            let deadline = retry_in.map(|delay| tokio::time::Instant::now() + delay);
            loop {
                tokio::select! {
                    _ = async { tokio::time::sleep_until(deadline.expect("guarded")).await }, if deadline.is_some() => break,
                    r = self.request_rx.recv() => match r.expect("channel closed") {
                        CaptureRequest::Connect(h) => self.conn.ensure_connected(h),
                        CaptureRequest::Disconnect(h) => self.conn.disconnect(h).await,
                        CaptureRequest::DropTransport(h) => self.conn.drop_transport(h).await,
                        CaptureRequest::Reenable => {
                            recovery = crate::recovery::Recovery::default();
                            break;
                        }
                        CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                        CaptureRequest::Destroy(h) => self.remove_capture(h),
                        CaptureRequest::Release => { /* nothing to do */ }
                        CaptureRequest::SetReleaseBind(bind) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                        CaptureRequest::SetSensitivity(handle, scale) => {
                            self.sensitivity.insert(handle, scale);
                        }
                        CaptureRequest::SetOutgoingCaps(handle, caps) => {
                            self.outgoing_caps.insert(handle, caps);
                        }
                        CaptureRequest::SetRemotePeer(peer) => {
                            self.update_remote_peer(peer);
                        }
                        CaptureRequest::SetDragAcross(policy) => self.drag_across = policy,
                        // Lock sync works while the capture backend is down
                        // (e.g. a machine that only receives input).
                        CaptureRequest::SendLocks(h, locks) => self.send_locks(h, locks).await,
                        CaptureRequest::SendEvents(h, capability, events) => {
                            self.send_events(h, capability, events).await
                        }
                        CaptureRequest::SetEdgeMap(h, map) => self.set_edge_map(h, map),
                        CaptureRequest::SuppressLockKeys(until) => {
                            self.lock_keys_suppressed_until = Some(until);
                        }
                        CaptureRequest::Enter(h) => {
                            log::info!("cannot move to client {h}: input capture is not running");
                        }
                    },
                    _ = self.cancellation_token.cancelled() => return,
                }
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = match &self.custom_backend {
            Some(factory) => factory(),
            None => tokio::select! {
                r = InputCapture::new(self.backend) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            },
        };
        capture.set_remote_peer(self.remote_peer.map(to_capture_pos));
        self.selected_backend.set(Some(capture.backend()));

        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }

        let r = self.do_capture_session(&mut capture).await;

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let captures = self.captures.clone();
        for (handle, pos, _type) in captures {
            tokio::select! {
                r = capture.create(handle, pos) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        // Flush coalesced motion on its own cadence. The first tick of a
        // `tokio::time::interval` completes immediately, which is what we
        // want when a previous session left something pending.
        let mut flush_timer = self.coalescer.interval().map(|batch| {
            let mut timer = tokio::time::interval(batch);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            timer
        });

        // Retransmit `Enter` until the peer acknowledges it. A single lost
        // `Enter` otherwise leaves the peer holding its own capture (or
        // never releasing it) until the next crossing.
        let mut enter_retry = tokio::time::interval(ENTER_RETRY_TICK);
        enter_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        enter_retry.tick().await;

        // Report the coalescing ratio periodically so the effect of
        // `motion_batch_ms` can be verified from the logs.
        let mut drag_poll = tokio::time::interval(DRAG_HOLD_POLL);
        drag_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut stats_interval = tokio::time::interval(STATS_INTERVAL);
        stats_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        stats_interval.tick().await;

        loop {
            let release_due = self.release_repeats.next_due();
            let release_pending = release_due.is_some();
            let release_due = release_due.unwrap_or_else(Instant::now);
            tokio::select! {
                _ = stats_interval.tick() => {
                    let (events_in, batches_out) = self.coalescer.counters();
                    if events_in > 0 {
                        log::debug!(
                            "motion stats: {events_in} events in, {batches_out} packets out \
                             ({:.1} events/packet)",
                            events_in as f64 / batches_out.max(1) as f64
                        );
                    }
                },
                _ = async {
                    match flush_timer.as_mut() {
                        Some(timer) => { timer.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if !self.flush_motion().await {
                        log::warn!("releasing capture: failed to send coalesced motion");
                        self.release_capture(capture, None).await?;
                    }
                },
                _ = enter_retry.tick() => {
                    self.retransmit_enter(capture).await?;
                    if let Some(since) = self.disconnected_since {
                        if self.outgoing.active().is_some() && since.elapsed() >= self.grace {
                            log::warn!(
                                "releasing capture: connection stayed down for {:?}",
                                since.elapsed()
                            );
                            self.disconnected_since = None;
                            self.release_capture(capture, None).await?;
                        }
                    }
                },
                _ = tokio::time::sleep_until(release_due.into()), if release_pending => {
                    self.repeat_releases().await;
                },
                _ = drag_poll.tick(), if self.held_drag.is_some() => {
                    self.resume_held_drag(capture).await?;
                },
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
                (handle, event) = self.conn.recv() => {
                    // Lock state is independent of who is being controlled.
                    if let ProtoEvent::LockState { known, on } = event {
                        self.event_tx
                            .send(ICaptureEvent::RemoteLocks(
                                handle,
                                crate::lock_sync::Locks { known, on },
                            ))
                            .ok()
                            .unwrap_or_default();
                        continue;
                    }
                    // So are the peer's monitor layout and placement.
                    if let ProtoEvent::LogRequest { serial } = event {
                        self.event_tx
                            .send(ICaptureEvent::LogRequest(handle, serial))
                            .ok()
                            .unwrap_or_default();
                        continue;
                    }
                    if let Some(placement) = crate::edge_map::Placement::from_event(event) {
                        self.event_tx
                            .send(ICaptureEvent::RemotePlacement(handle, placement))
                            .ok()
                            .unwrap_or_default();
                        continue;
                    }
                    if let Some(part) = crate::edge_map::DisplayPart::from_event(event) {
                        self.event_tx
                            .send(ICaptureEvent::RemoteDisplay(handle, part))
                            .ok()
                            .unwrap_or_default();
                        continue;
                    }
                    if let Some(active) = self.outgoing.active() {
                        if handle != active {
                            // we only care about events coming from the client we are currently connected to
                            // only `Ack` and `Leave` are relevant
                            continue
                        }
                    }

                    match event {
                        // connection acknowlegded => set state to Sending
                        ProtoEvent::Ack(serial) => {
                            if let Some(window) = &mut self.handoff_window {
                                if window.ack_us.is_none() && window.client == handle {
                                    window.serial = Some(serial);
                                    window.ack_us = Some(window.began.elapsed().as_micros() as u64);
                                }
                            }
                            if self.outgoing.ack(serial) {
                                log::info!("client {handle} acknowledged the connection!");
                                if !self.flush_motion().await {
                                    log::warn!(
                                        "releasing capture: failed to send buffered motion"
                                    );
                                    self.release_capture(capture, None).await?;
                                }
                            } else {
                                log::debug!(
                                    "ignoring stale Ack({serial}) from client {handle} (waiting for {:?})",
                                    self.outgoing.awaiting_ack()
                                );
                            }
                        }
                        // The peer asks us to release our capture (return
                        // hand-off) or confirms that it already released its
                        // own. A non-zero serial marks a request the peer
                        // retries until it receives our confirmation, so if we
                        // no longer hold a capture we answer it again instead
                        // of silently dropping it (a single lost Leave used to
                        // leave the peer's remote-control state latched, with
                        // the cursor stuck on its screen).
                        ProtoEvent::Leave(serial) => {
                            if self.outgoing.is_active(handle) {
                                // A non-zero serial is an explicit return
                                // hand-off request. `Leave(0)` from a peer that
                                // advertises serialized requests is only the
                                // confirmation of that peer releasing its own
                                // capture (sent on every `Enter`); honouring it
                                // cancelled the capture we just acquired and
                                // bounced control between the machines at the
                                // shared edge. Legacy peers use `Leave(0)` as
                                // the request, so they keep the old behaviour.
                                if leave_releases_capture(
                                    serial,
                                    self.conn.peer_supports_serialized_leave(handle),
                                ) {
                                    log::info!(
                                        "releasing capture: left remote client device region (Leave({serial}))"
                                    );
                                    self.release_capture(capture, None).await?;
                                } else {
                                    log::debug!(
                                        "ignoring release confirmation Leave(0) from client {handle}"
                                    );
                                }
                            } else if serial != 0 {
                                log::debug!(
                                    "re-confirming capture release to {handle} (retried request {serial})"
                                );
                                if let Err(e) =
                                    self.conn.send_now(ProtoEvent::Leave(0), handle).await
                                {
                                    log::debug!("failed to re-confirm release: {e}");
                                }
                            }
                        },
                        ProtoEvent::LeaveAt { serial, along } => {
                            if self.outgoing.is_active(handle) {
                                let along = self
                                    .edge_maps
                                    .get(&handle)
                                    .map_or(along, |map| map.back_from_peer(along));
                                log::info!(
                                    "releasing capture at return coordinate {along:.3} (LeaveAt({serial}))"
                                );
                                self.release_capture(capture, Some(along)).await?;
                            } else if serial != 0 {
                                log::debug!(
                                    "re-confirming capture release to {handle} (retried LeaveAt({serial}))"
                                );
                                if let Err(e) =
                                    self.conn.send_now(ProtoEvent::Leave(0), handle).await
                                {
                                    log::debug!("failed to re-confirm release: {e}");
                                }
                            }
                        }
                        _ => {}
                    }
                },
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    CaptureRequest::Connect(h) => self.conn.ensure_connected(h),
                    CaptureRequest::Disconnect(h) => self.conn.disconnect(h).await,
                    CaptureRequest::DropTransport(h) => self.conn.drop_transport(h).await,
                    CaptureRequest::SetSensitivity(h, scale) => {
                        self.sensitivity.insert(h, scale);
                    }
                    CaptureRequest::SetOutgoingCaps(h, caps) => {
                        self.outgoing_caps.insert(h, caps);
                    }
                    CaptureRequest::SendLocks(h, locks) => self.send_locks(h, locks).await,
                    CaptureRequest::SendEvents(h, capability, events) => {
                        self.send_events(h, capability, events).await
                    }
                    CaptureRequest::SetEdgeMap(h, map) => self.set_edge_map(h, map),
                    CaptureRequest::SuppressLockKeys(until) => {
                        self.lock_keys_suppressed_until = Some(until);
                    }
                    CaptureRequest::Enter(h) => self.enter_client(capture, h).await?,
                    CaptureRequest::SetRemotePeer(peer) => {
                        self.update_remote_peer(peer);
                        capture.set_remote_peer(peer.map(to_capture_pos));
                    }
                    CaptureRequest::SetDragAcross(policy) => self.drag_across = policy,
                    CaptureRequest::Reenable => { /* already active */ },
                    CaptureRequest::Release => self.release_capture(capture, None).await?,
                    CaptureRequest::Create(h, p, t) => {
                        self.add_capture(h, p, t);
                        capture.create(h, p).await?;
                    }
                    CaptureRequest::Destroy(h) => {
                        // If the capture we're tearing down is the
                        // currently-active one, treat this as a
                        // release for hook purposes. The release_capture
                        // path also clears active_client and flushes
                        // pressed-key state to the peer; without this,
                        // `cli deactivate` (or a hostname change
                        // re-creating the client) would skip leave_hook.
                        if self.outgoing.is_active(h) {
                            self.release_capture(capture, None).await?;
                        }
                        self.remove_capture(h);
                        capture.destroy(h).await?;
                    }
                    CaptureRequest::SetReleaseBind(bind) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                },
                _ = self.cancellation_token.cancelled() => {
                    // Ctrl-C / SIGTERM / GUI close while controlling a peer:
                    // release the grab and send the synthesized key-ups and
                    // Leave, otherwise the peer keeps phantom-held keys and a
                    // grabbed pointer until its watchdog fires.
                    if self.outgoing.active().is_some() {
                        if let Err(e) = self.release_capture(capture, None).await {
                            log::warn!("failed to release the capture on shutdown: {e}");
                        }
                    }
                    break;
                },
            }
        }
        Ok(())
    }

    /// Whether the client's outgoing policy allows this capture event.
    fn outgoing_event_allowed(&self, handle: CaptureHandle, event: &CaptureEvent) -> bool {
        use lan_mouse_ipc::Capabilities;
        let Some(caps) = self.outgoing_caps.get(&handle).copied() else {
            // No policy registered yet: keep the previous (permissive)
            // behavior until the service pushes the real policy.
            return true;
        };
        match event {
            CaptureEvent::Begin | CaptureEvent::BeginAt(_) => {
                caps.intersects(Capabilities::POINTER) || caps.intersects(Capabilities::KEYBOARD)
            }
            CaptureEvent::Input(Event::Pointer(_)) => caps.contains(Capabilities::POINTER),
            CaptureEvent::Input(Event::Keyboard(_)) => caps.contains(Capabilities::KEYBOARD),
            // handled before any policy check (`on_local_activity`)
            CaptureEvent::LocalActivity => false,
        }
    }

    /// Build the hand-off event for `handle`.
    ///
    /// `EnterAt` is only used when the peer advertised
    /// [`lan_mouse_proto::capabilities::EDGE_COORDINATE`] and the capture
    /// backend reported where the pointer crossed; otherwise the legacy
    /// `Enter` keeps the old edge-centre fallback.
    fn enter_event(
        &self,
        handle: CaptureHandle,
        opposite_pos: lan_mouse_proto::Position,
    ) -> ProtoEvent {
        match self.outgoing.along() {
            Some(along) if self.conn.peer_supports_edge_coordinate(handle) => ProtoEvent::EnterAt {
                pos: opposite_pos,
                serial: self.outgoing.serial(),
                along: self
                    .edge_maps
                    .get(&handle)
                    .map_or(along, |map| map.toward_peer(along)),
            },
            _ => ProtoEvent::Enter {
                pos: opposite_pos,
                serial: self.outgoing.serial(),
            },
        }
    }

    /// Send a key release to the driven peer right away (no-op for any other
    /// event, or when nothing is driven).
    async fn forward_key_release_now(&self, input: &Event) {
        let Event::Keyboard(KeyboardEvent::Key { state: 0, .. }) = input else {
            return;
        };
        let Some(handle) = self.outgoing.active() else {
            return;
        };
        if let Err(e) = self.conn.send_now(ProtoEvent::Input(*input), handle).await {
            log::debug!("could not send the key release to client {handle}: {e}");
        }
    }

    /// [`CaptureRequest::Enter`]: start a capture for `handle` without the
    /// pointer crossing its edge.
    async fn enter_client(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
    ) -> Result<(), CaptureError> {
        if self.outgoing.is_active(handle) {
            return Ok(());
        }
        if self.remote_peer.is_some() {
            log::info!("not moving to client {handle}: another PC drives this one");
            return Ok(());
        }
        if self.get_type(handle) != Some(CaptureType::Default) {
            log::info!("not moving to client {handle}: no outgoing capture for it");
            return Ok(());
        }
        if !self.conn.is_connected(handle) {
            // Same rule as a barrier crossing: no grab without a transport.
            self.conn.ensure_connected(handle);
            log::info!("not moving to client {handle} yet: not connected");
            return Ok(());
        }
        if self.outgoing.active().is_some() {
            self.release_capture(capture, None).await?;
        }
        if capture.begin(handle) {
            log::info!("moving to client {handle} (capture started by the backend)");
            return Ok(());
        }
        let Some(pos) = capture.position(handle) else {
            return Ok(());
        };
        log::info!("moving to client {handle}: walking the pointer into the {pos} edge");
        self.pushed_entry = Some((handle, Instant::now()));
        self.event_tx
            .send(ICaptureEvent::PushPointer(handle, pos))
            .ok()
            .unwrap_or_default();
        Ok(())
    }

    /// One captured event, in the order it is judged: local filters, the
    /// incoming capture, a new hand-off, speed, the activation residual,
    /// motion coalescing and finally the send. Each phase either passes the
    /// event on or consumes it (`Ok(None)`).
    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, mut event) = event;
        log::trace!("({handle}): {event:?}");
        let hook_stamp = take_hook_stamp(capture, &mut event);

        // The capture may have been destroyed between the backend queueing the
        // event and this task consuming it (see get_pos); ignore stale events
        // instead of panicking.
        let Some(capture_type) = self.get_type(handle) else {
            log::debug!("dropping {event:?} for unknown capture handle {handle}");
            return Ok(());
        };

        let Some(event) = self
            .filter_local_event(capture, handle, capture_type, event)
            .await?
        else {
            return Ok(());
        };

        self.report_take_back(handle, capture_type, &event);

        // enter only capture (for incoming connections)
        if capture_type == CaptureType::EnterOnly {
            return self.on_enter_only_event(capture, handle).await;
        }

        // activated a new client
        if event.is_begin()
            && !self.outgoing.is_active(handle)
            && !self.begin_handoff(capture, handle, &event).await?
        {
            return Ok(());
        }

        let event = self.scale_motion(handle, event);

        if self.residual_dropped(handle, &event) {
            return Ok(());
        }

        let Some(event) = self
            .coalesce_motion(capture, handle, event, hook_stamp)
            .await?
        else {
            return Ok(());
        };

        self.send_captured(capture, handle, event).await
    }

    /// The filters that act on the event before any hand-off logic: local
    /// activity, the begin of a pointer pushed back by a peer, the release
    /// bind, drag ends, the emergency escape, the switch hotkey, a pushed
    /// entry's motion, capabilities and injected lock keys.
    async fn filter_local_event(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
        capture_type: CaptureType,
        event: CaptureEvent,
    ) -> Result<Option<CaptureEvent>, CaptureError> {
        if matches!(event, CaptureEvent::LocalActivity) {
            self.on_local_activity(handle, capture_type);
            return Ok(None);
        }

        // While a peer drives this machine, a barrier begin on an outgoing
        // capture is the injected pointer being pushed back toward the peer.
        // Only the incoming (EnterOnly) capture may act on it: it sends the
        // `Leave` that releases the peer's grab. Starting the outgoing capture
        // here would reflect the injected motion back to the peer and loop.
        if is_suppressed_remote_begin(self.remote_peer.map(to_capture_pos), capture_type, &event) {
            log::debug!("ignoring outgoing capture begin while a peer drives this machine");
            // The capture backend may already have activated a capture for
            // this begin (Windows edge activation hides the pointer and sets
            // ACTIVE_CLIENT). Discarding the event without releasing would
            // leave the hidden pointer/ACTIVE_CLIENT latched when the peer's
            // Leave arrives: the next local inputs would then keep retrying
            // Enter against a stale handle. Undo the activation here; the
            // actual return hand-off is still driven by the emulation
            // EdgeReturn/Leave path.
            capture.release().await?;
            return Ok(None);
        }

        if capture_type == CaptureType::EnterOnly
            && event.is_begin()
            && self.remote_peer.is_some()
            && self.drag_across == lan_mouse_ipc::DragAcross::Hold
        {
            // A drag the peer drives here reached the edge back to it (the
            // backend sees the injected pointer, like Windows hooks): it
            // cannot continue over there, so it rests at the edge until the
            // button is let go, and the take-back waits for the next push.
            let held = capture.held_buttons().await.unwrap_or_default();
            if !held.is_empty() {
                log::debug!("holding a driven drag at the edge: buttons {held:?} are down");
                capture.release().await?;
                return Ok(None);
            }
        }

        if capture.keys_pressed(&self.release_bind.borrow()) {
            log::info!("releasing capture: release-bind pressed");
            self.emergency.reset();
            return self.release_capture(capture, None).await.map(|()| None);
        }
        if let CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
            button, state: 0, ..
        })) = &event
        {
            if self.drag_released.remove(button) {
                // the drag this release ends was already ended on this machine
                return Ok(None);
            }
            if self.outgoing.active().is_none() && capture_type == CaptureType::Default {
                // The button went up in the moment a capture was being given
                // back (a drag held at the edge): nobody is driven, so it
                // belongs to the app on this machine, which saw the press.
                self.event_tx
                    .send(ICaptureEvent::ReleaseLocalButtons(vec![*button]))
                    .ok()
                    .unwrap_or_default();
                return Ok(None);
            }
        }
        if let CaptureEvent::Input(input) = &event {
            if self.emergency.on_event(input, Instant::now()) {
                log::info!("releasing capture: Right Shift held for 3 s (emergency release)");
                // The peer saw Right Shift go down; the release that fired the
                // escape is already off the pressed-key list, so the release
                // below would not send it.
                self.forward_key_release_now(input).await;
                return self.release_capture(capture, None).await.map(|()| None);
            }
            match self.switch_hotkey.on_event(input) {
                crate::switch_hotkey::Verdict::Forward => {}
                crate::switch_hotkey::Verdict::Swallow => return Ok(None),
                crate::switch_hotkey::Verdict::Switch(target) => {
                    // "Next" fires on a modifier's release: hand it to the peer
                    // too, or it keeps that modifier held (a digit chord fires
                    // on the digit's press, which the peer never sees).
                    self.forward_key_release_now(input).await;
                    log::info!(
                        "switch hotkey: {target:?} (driving {:?})",
                        self.outgoing.active()
                    );
                    self.event_tx
                        .send(ICaptureEvent::Switch {
                            target,
                            from: self.outgoing.active(),
                        })
                        .ok()
                        .unwrap_or_default();
                    return Ok(None);
                }
            }
            if matches!(input, Event::Pointer(PointerEvent::Motion { .. }))
                && self
                    .drop_motion_until
                    .is_some_and(|until| Instant::now() < until)
            {
                return Ok(None);
            }
        }

        if !self.outgoing_event_allowed(handle, &event) {
            log::debug!(
                "dropping {event:?} for client {handle}: capability not granted for the outgoing direction"
            );
            return Ok(None);
        }

        if is_suppressed_lock_key(&event, self.lock_keys_suppressed_until, Instant::now()) {
            log::debug!("not forwarding {event:?}: it is the lock key injected for lock sync");
            return Ok(None);
        }
        Ok(Some(event))
    }

    /// Surface the begin as a local take-back request only when it can be
    /// one. While a remote peer drives this machine, the injected pointer is
    /// parked on the shared edge and every barrier re-activation reports an
    /// incoming-capture begin; those must not turn into a `Leave` per
    /// activation (the signature of the reported `along=None` storm).
    fn report_take_back(
        &mut self,
        handle: CaptureHandle,
        capture_type: CaptureType,
        event: &CaptureEvent,
    ) {
        if event.is_begin() && self.should_report_enter_only_begin(capture_type) {
            let along = match event {
                CaptureEvent::BeginAt(along) => Some(*along),
                _ => None,
            };
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle, along))
                .ok()
                .unwrap_or_default();
        }
    }

    /// An event of the incoming (EnterOnly) capture: it only matters for
    /// releasing that capture when no outgoing client sits at its position.
    async fn on_enter_only_event(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
    ) -> Result<(), CaptureError> {
        // if there is no active outgoing connection at the current capture,
        // we release the capture
        let Some(pos) = self.get_pos(handle) else {
            return Ok(());
        };
        if !self.is_default_capture_at(pos) {
            log::info!("releasing capture: no active client at this position");
            capture.release().await?;
        }
        // we dont care about events from incoming handles except for releasing the capture
        Ok(())
    }

    /// A begin on a client this PC is not driving yet: start the hand-off.
    /// `Ok(false)` when it cannot start (a drag held back, or the peer is not
    /// connected) and the begin must go no further.
    async fn begin_handoff(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
        event: &CaptureEvent,
    ) -> Result<bool, CaptureError> {
        if !self.drag_allows_crossing(capture, handle).await? {
            return Ok(false);
        }
        // The peer is unreachable (e.g. the user clicked Connect while the
        // other machine is off). The backend has already grabbed/locked
        // the local pointer for this begin, but without a transport the
        // `Enter` cannot be delivered; taking the capture would hold the
        // pointer at the edge until the retry timeout and fight the
        // compositor on release. Give the backend back immediately and
        // retry only on a fresh crossing once connected.
        if !self.conn.is_connected(handle) {
            log::info!(
                "releasing capture before grabbing: client {handle} has no established connection"
            );
            self.outgoing.abort();
            self.disconnected_since = None;
            capture.release().await?;
            return Ok(false);
        }
        let handoff_began = Instant::now();
        let peer_acks = self.conn.peer_supports_enter_ack(handle);
        // A receiver of this build decides returns by position alone, so
        // only the physical activation residual needs filtering here, by
        // its shape: no timed window at all.
        let guarded_receiver = self
            .conn
            .peer_supports(handle, lan_mouse_proto::capabilities::ENTRY_GUARDED);
        self.release_repeats.clear();
        self.outgoing.begin(
            handle,
            event.begin_along(),
            handoff_began,
            peer_acks,
            guarded_receiver,
        );
        // A capture started by our own pointer push: the push keeps
        // going for a moment, and that motion is not the user's.
        if self
            .pushed_entry
            .take()
            .is_some_and(|(pushed, at)| pushed == handle && at.elapsed() < PUSHED_ENTRY_WINDOW)
        {
            self.drop_motion_until = Some(handoff_began + PUSHED_MOTION_DROP);
        }
        self.handoff_begin_at = Some(handoff_began);
        self.flush_handoff_window();
        input_capture::take_input_queue_delay_ms();
        self.handoff_window = Some(ControllerWindow {
            client: handle,
            peer: self.conn.peer_addr(handle).map(|addr| addr.to_string()),
            serial: None,
            began: handoff_began,
            ack_us: None,
            capture: crate::handoff_stats::WindowStats::new(handoff_began),
            send: crate::handoff_stats::WindowStats::new(handoff_began),
            queue_us: Vec::new(),
        });
        if handoff_trace::enabled() {
            self.trace_window_until =
                Some(Instant::now() + handoff_trace::window(Duration::from_millis(500)));
            self.trace_last_motion = None;
        }
        handoff_trace::event(
            "controller",
            "capture.begin",
            None,
            Some(&format!("client {handle}")),
            &[
                ("pos", format!("{:?}", self.get_pos(handle))),
                ("along", format!("{:?}", self.outgoing.along())),
            ],
        );
        // The first motion of the hand-off must not wait for a batch
        // window inherited from the movement on the previous screen.
        self.coalescer.arm_leading_edge();
        // A peer that echoes the serial back gets its lost `Enter`
        // retransmitted and a duplicate dropped. A legacy peer (any
        // upstream release) never acknowledges: waiting for an `Ack` would
        // release the grab, re-grab at the barrier and fight the peer for
        // the pointer, freezing both machines.
        if !peer_acks {
            log::debug!("client {handle} is a legacy peer: fire-and-forget Enter");
        }
        self.event_tx
            .send(ICaptureEvent::ClientEntered(handle))
            .ok()
            .unwrap_or_default();
        Ok(true)
    }

    /// Trim the speed for this client: Wayland (layer-shell) reports raw
    /// deltas while Windows/macOS report accelerated ones, so each peer
    /// combination may need a different scale.
    fn scale_motion(&self, handle: CaptureHandle, event: CaptureEvent) -> CaptureEvent {
        match event {
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { time, dx, dy })) => {
                let scale = self.sensitivity.get(&handle).copied().unwrap_or(1.0);
                if scale == 1.0 {
                    event
                } else {
                    CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                        time,
                        dx: dx * scale,
                        dy: dy * scale,
                    }))
                }
            }
            other => other,
        }
    }

    /// The activation residual right after a crossing must not reach the
    /// peer (see [`ResidualGuard`]): true when this event is part of it.
    fn residual_dropped(&mut self, handle: CaptureHandle, event: &CaptureEvent) -> bool {
        if self.outgoing.guard().armed().is_none() {
            return false;
        }
        let outward_px = match event {
            CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, dy, .. })) => Some(
                self.get_pos(handle)
                    .map(|pos| handoff_outward_px(pos, *dx, *dy))
                    .unwrap_or(0.0),
            ),
            _ => None,
        };
        let Verdict::Drop(dropped) = self
            .outgoing
            .guard_mut()
            .on_event(Instant::now(), outward_px)
        else {
            return false;
        };
        if let CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, dy, .. })) = event {
            handoff_trace::event(
                "controller",
                "capture.reverse_motion_dropped",
                Some(self.outgoing.serial()),
                Some(&format!("client {handle}")),
                &[
                    ("dx", dx.to_string()),
                    ("dy", dy.to_string()),
                    ("remaining_px", dropped.remaining_px.to_string()),
                    ("inward_px", dropped.inward_px.to_string()),
                    ("elapsed_us", dropped.elapsed.as_micros().to_string()),
                    (
                        "guard_remaining_us",
                        dropped.guard_remaining.as_micros().to_string(),
                    ),
                    (
                        "window_remaining_us",
                        dropped.window_remaining.as_micros().to_string(),
                    ),
                ],
            );
        }
        true
    }

    /// Coalesce pointer motion while a client is active. Motion that
    /// arrives while we are still waiting for `Ack` is buffered and flushed
    /// on the normal cadence (a lost `Enter` is repaired ahead of it by
    /// `pair_enter_if_due`), so the handshake window does not drop the first
    /// movements. Any other event is passed on.
    async fn coalesce_motion(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
        event: CaptureEvent,
        hook_stamp: Option<u32>,
    ) -> Result<Option<CaptureEvent>, CaptureError> {
        if !self.coalescer.enabled() || !self.outgoing.is_active(handle) {
            return Ok(Some(event));
        }
        let CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { time, dx, dy })) = event
        else {
            return Ok(Some(event));
        };
        let now = Instant::now();
        if let Some(window) = &mut self.handoff_window {
            if window.capture.expired(now) {
                self.flush_handoff_window();
            } else {
                // libei stamps with its own clock (a source time
                // only); the Windows hook with this process's
                let src = hook_stamp.or((time != 0).then_some(time));
                window.capture.motion(now, None, dx.hypot(dy), src);
                if let Some(stamp) = hook_stamp {
                    let waited = input_capture::capture_clock_origin().elapsed().as_micros() as u32;
                    window.queue_us.push(u64::from(waited.wrapping_sub(stamp)));
                }
            }
        }
        if handoff_trace::enabled()
            && self
                .trace_window_until
                .is_some_and(|until| Instant::now() < until)
        {
            let now = Instant::now();
            if let Some(last) = self.trace_last_motion {
                let gap = now.saturating_duration_since(last);
                if gap > handoff_trace::INPUT_GAP_WARN {
                    handoff_trace::event(
                        "controller",
                        "controller.input_gap_exceeded",
                        Some(self.outgoing.serial()),
                        Some(&format!("client {handle}")),
                        &[("gap_us", gap.as_micros().to_string())],
                    );
                }
            }
            self.trace_last_motion = Some(now);
        }
        let due = self.coalescer.push(handle, time, dx, dy, Instant::now());
        if due && !self.flush_motion().await {
            log::warn!("releasing capture: failed to send coalesced motion");
            return self.release_capture(capture, None).await.map(|()| None);
        }
        Ok(None)
    }

    /// Send an event that got through every filter: the `Enter` of a new
    /// hand-off, or input for the client being driven.
    async fn send_captured(
        &mut self,
        capture: &mut InputCapture,
        handle: CaptureHandle,
        event: CaptureEvent,
    ) -> Result<(), CaptureError> {
        // Preserve ordering: never let a discrete event overtake pending
        // motion. `Begin` is excluded because it is the *start* of a new
        // session and any pending motion belongs to the old one.
        if self.outgoing.is_active(handle) && !event.is_begin() && !self.flush_handle(handle).await
        {
            return self.release_capture(capture, None).await;
        }

        let Some(pos) = self.get_pos(handle) else {
            return Ok(());
        };
        let opposite_pos = to_proto_pos(pos.opposite());
        let is_begin = event.is_begin();

        // Old behaviour rewrote every input event into a duplicate `Enter`
        // until the peer acknowledged the hand-off, silently dropping clicks,
        // wheel ticks and key presses that happened within the first round
        // trip (or longer, when `Enter`/`Ack` was lost). The receiver accepts
        // input as soon as the first `Enter` arrived and deduplicates repeated
        // serials, so pair the event with a repair `Enter` and forward it.
        if !is_begin {
            self.pair_enter_if_due(handle).await;
        }

        let event = match event {
            // consumed by `filter_local_event`
            CaptureEvent::LocalActivity => return Ok(()),
            CaptureEvent::Begin | CaptureEvent::BeginAt(_) => {
                let event = self.enter_event(handle, opposite_pos);
                handoff_trace::event(
                    "controller",
                    "capture.enter_queued",
                    Some(self.outgoing.serial()),
                    Some(&format!("client {handle}")),
                    &[(
                        "elapsed_us",
                        self.handoff_begin_at
                            .map(|begin| begin.elapsed().as_micros())
                            .unwrap_or_default()
                            .to_string(),
                    )],
                );
                event
            }
            CaptureEvent::Input(e) => ProtoEvent::Input(e),
        };

        // Scroll/axis events are high-frequency streams like pointer motion:
        // waiting on a reconnect for each wheel tick would stall the capture
        // select loop and replay a burst later. Send them non-blockingly and
        // let `disconnected_since` handle prolonged outages.
        if matches!(
            event,
            ProtoEvent::Input(Event::Pointer(
                PointerEvent::Axis { .. }
                    | PointerEvent::AxisDiscrete120 { .. }
                    | PointerEvent::Motion { .. }
            ))
        ) {
            self.send_unreliable(handle, event).await;
            return Ok(());
        }

        // Discrete events (Enter, Button, Keyboard) wait for at most a short
        // bounded budget (`DISCRETE_SEND_BUDGET`) per event so a transient
        // socket glitch does not freeze the capture loop for the full 400ms
        // grace window. If the link stays down past `self.grace`, the capture
        // is released cleanly.
        let budget = self.grace.min(DISCRETE_SEND_BUDGET);
        // A release lost on the Wi-Fi leaves the peer's button/key latched;
        // retransmit it once. Peers that deduplicate retransmissions (the same
        // builds that acknowledge `Enter`) drop the duplicate, so the second
        // datagram has no side effect; older peers would inject it twice.
        let dedupes = self.conn.peer_supports_enter_ack(handle);
        let redundant_release = is_release_event(&event) && dedupes;
        if let (ProtoEvent::Input(input), true) = (&event, dedupes) {
            self.release_repeats.note(input, Instant::now());
        }
        match self.conn.send_with_grace(event, handle, budget).await {
            Ok(()) => {
                if is_begin {
                    handoff_trace::event(
                        "controller",
                        "capture.enter_sent",
                        Some(self.outgoing.serial()),
                        Some(&format!("client {handle}")),
                        &[(
                            "elapsed_us",
                            self.handoff_begin_at
                                .map(|begin| begin.elapsed().as_micros())
                                .unwrap_or_default()
                                .to_string(),
                        )],
                    );
                }
                self.disconnected_since = None;
                // A single lost `Enter` stalls the hand-off until the retry
                // timer. Sending a second copy on the same path mirrors the
                // redundant `Leave(0)` and makes the common case survive an
                // isolated packet loss; the receiver re-acks instead of
                // re-applying it.
                if is_begin && self.outgoing.before_ack() {
                    let repair = self.enter_event(handle, opposite_pos);
                    let _ = self.conn.send_now(repair, handle).await;
                }
                if redundant_release {
                    let _ = self.conn.send_now(event, handle).await;
                }
            }
            Err(e) => {
                let now = Instant::now();
                let since = *self.disconnected_since.get_or_insert(now);
                self.conn.ensure_connected(handle);
                if self.grace.is_zero() || now.saturating_duration_since(since) >= self.grace {
                    const DUR: Duration = Duration::from_millis(500);
                    debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
                    // Funnel through release_capture so the leave_hook
                    // fires and active_client is cleared (without this the
                    // active_client field would stay stale until the next
                    // Begin from a different handle).
                    self.release_capture(capture, None).await?;
                } else {
                    log::debug!(
                        "discrete send to client {handle} deferred ({e}); within grace window"
                    );
                }
            }
        }
        Ok(())
    }

    /// Pair a retransmission of the still-unacknowledged `Enter` with the next
    /// input packet, if the throttle allows it.
    ///
    /// The adaptive retry timer only fires every 25-100 ms. A click or the
    /// first movement after a crossing usually happens sooner, and when the
    /// original `Enter` was lost the receiver cannot apply that input until a
    /// retransmission arrives. Sending the repair right before the input keeps
    /// the worst case down to [`ENTER_PAIR_THROTTLE`] without a retransmission
    /// flood: the receiver deduplicates the serial and only re-acks it.
    async fn pair_enter_if_due(&mut self, handle: CaptureHandle) {
        let now = Instant::now();
        if !self.outgoing.pair_due(handle, now, ENTER_PAIR_THROTTLE) {
            return;
        }
        let Some(pos) = self.get_pos(handle) else {
            return;
        };
        self.outgoing.paired(now);
        let event = self.enter_event(handle, to_proto_pos(pos.opposite()));
        let _ = self.conn.send_now(event, handle).await;
    }

    /// Send and clear the pending motion of a single handle.
    /// Returns `false` if the send failed hard (the caller should release).
    async fn flush_handle(&mut self, handle: CaptureHandle) -> bool {
        let Some(motion) = self.coalescer.take(handle) else {
            return true;
        };
        self.send_motion(handle, motion).await
    }

    /// Send and clear every pending motion (timer tick and release paths).
    /// Returns `false` if any send failed hard.
    async fn flush_motion(&mut self) -> bool {
        let mut ok = true;
        for (handle, motion) in self.coalescer.take_all() {
            // Repair a lost hand-off packet ahead of the first movement so the
            // receiver opens the session before the motion arrives.
            self.pair_enter_if_due(handle).await;
            ok &= self.send_motion(handle, motion).await;
        }
        ok
    }

    /// Drain pending motion without waiting for a (re)connection.
    async fn flush_motion_now(&mut self) {
        for (handle, motion) in self.coalescer.take_all() {
            let event = ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
                time: motion.time,
                dx: motion.dx,
                dy: motion.dy,
            }));
            if let Err(e) = self.conn.send_now(event, handle).await {
                log::warn!("failed to flush motion to client {handle}: {e}");
            }
        }
    }

    /// Write the summary of the outgoing hand-off window, if one is open.
    fn flush_handoff_window(&mut self) {
        let Some(window) = self.handoff_window.take() else {
            return;
        };
        let mut fields = serde_json::json!({
            "client": window.client,
            "peer": window.peer,
            "serial": window.serial,
            "enter_ack_us": window.ack_us,
        });
        fields["capture"] = window.capture.summary();
        fields["send"] = window.send.summary();
        if !window.queue_us.is_empty() {
            fields["os_queue_max_ms"] =
                serde_json::json!(input_capture::take_input_queue_delay_ms());
            let mut queue = window.queue_us;
            let (p50, _, p99, max) = crate::conn_log::percentiles_us(&mut queue);
            fields["hook_to_service_us"] = serde_json::json!({"p50": p50, "p99": p99, "max": max});
        }
        crate::conn_log::record("handoff.controller", fields);
    }

    async fn send_motion(
        &mut self,
        handle: CaptureHandle,
        motion: crate::coalesce::Motion,
    ) -> bool {
        let event = ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: motion.time,
            dx: motion.dx,
            dy: motion.dy,
        }));
        let first_after_begin = self.handoff_begin_at.take();
        let send_started = Instant::now();
        let sent = self.send_unreliable(handle, event).await;
        if let Some(window) = &mut self.handoff_window {
            if window.client == handle && !window.send.expired(send_started) {
                window.send.event(
                    send_started,
                    Some(send_started.elapsed().as_micros() as u64),
                );
            }
        }
        if let Some(begin) = first_after_begin {
            let elapsed = begin.elapsed();
            log::debug!(
                "handoff: Begin -> first motion sent in {} us",
                elapsed.as_micros()
            );
            handoff_trace::event(
                "controller",
                "capture.first_motion_sent",
                Some(self.outgoing.serial()),
                Some(&format!("client {handle}")),
                &[
                    ("elapsed_us", elapsed.as_micros().to_string()),
                    ("dx", motion.dx.to_string()),
                    ("dy", motion.dy.to_string()),
                ],
            );
        }
        sent
    }

    async fn send_unreliable(&mut self, handle: CaptureHandle, event: ProtoEvent) -> bool {
        // Never wait for a (re)connection here: a motion/scroll event that is
        // a few hundred milliseconds old is useless, and blocking the capture
        // loop on it queued up hundreds of events that then arrived in one
        // jump. The capture is released after `grace` instead.
        match self.conn.send_now(event, handle).await {
            Ok(()) => {
                self.disconnected_since = None;
                true
            }
            Err(e) => {
                log::debug!("dropping high-rate input for client {handle}: {e}");
                if self.disconnected_since.is_none() {
                    self.disconnected_since = Some(Instant::now());
                }
                self.conn.ensure_connected(handle);
                true
            }
        }
    }

    /// Retransmit the current `Enter` until it is acknowledged, and release
    /// the capture if the peer never answers.
    async fn retransmit_enter(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let retry_interval = adaptive_enter_retry_interval(
            self.outgoing
                .active()
                .and_then(|h| self.conn.peer_rtt_ms(h)),
        );
        match self.outgoing.tick(Instant::now(), retry_interval) {
            EnterTick::Idle => return Ok(()),
            EnterTick::GiveUp => {
                if let Some(handle) = self.outgoing.active() {
                    log::warn!("client {handle} did not acknowledge Enter, releasing capture");
                }
                return self.release_capture(capture, None).await;
            }
            EnterTick::Retransmit => {}
        }
        let Some(handle) = self.outgoing.active() else {
            return Ok(());
        };
        let Some(pos) = self.get_pos(handle) else {
            // The capture was destroyed underneath us: nothing left to retry.
            return Ok(());
        };
        let pos = to_proto_pos(pos.opposite());
        let event = self.enter_event(handle, pos);
        let budget = self.grace.min(DISCRETE_SEND_BUDGET);
        if let Err(e) = self.conn.send_with_grace(event, handle, budget).await {
            log::debug!("failed to retransmit Enter to client {handle}: {e}");
        }
        Ok(())
    }

    /// Send the releases that are due again (see [`crate::release_repeat`]).
    async fn repeat_releases(&mut self) {
        let due = self.release_repeats.take_due(Instant::now());
        let Some(handle) = self.outgoing.active() else {
            self.release_repeats.clear();
            return;
        };
        for event in due {
            if let Err(e) = self.conn.send_now(ProtoEvent::Input(event), handle).await {
                log::debug!("could not repeat a release to client {handle}: {e}");
            }
        }
    }

    async fn release_capture(
        &mut self,
        capture: &mut InputCapture,
        return_along: Option<f32>,
    ) -> Result<(), CaptureError> {
        self.flush_handoff_window();
        // a half-typed hotkey or push must not carry over to the next capture
        self.switch_hotkey.reset();
        self.emergency.reset();
        self.drop_motion_until = None;
        // Give the local pointer back first: the cursor reappears here the
        // moment the return is decided, and the network teardown below
        // (pending motion, key-ups, `Leave`) never delays it. The held keys
        // are taken before, because releasing clears the capture's set.
        let held_keys = capture.take_pressed_keys();
        let active_pos = self
            .outgoing
            .active()
            .and_then(|handle| self.get_pos(handle));
        let released = if let (Some(pos), Some(along)) = (active_pos, return_along) {
            capture.release_at(pos, along).await
        } else {
            capture.release().await
        };
        // Deliver pending motion before the synthesized key-up events and
        // `Leave` so the peer never observes an out-of-order button/key.
        // Teardown uses the non-blocking send path: releasing a connection
        // to a dead peer must not keep the input grabbed for the full
        // connection grace. Failure is expected here and must not recurse
        // into another release.
        self.flush_motion_now().await;
        self.disconnected_since = None;
        self.release_repeats.clear();
        let ended = self.outgoing.end();

        // If we have an active client, notify them we're leaving
        if let Some(handle) = ended {
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook. Sent before the network
            // teardown below so we never race against the peer
            // disappearing.
            self.event_tx
                .send(ICaptureEvent::ClientLeft(handle))
                .ok()
                .unwrap_or_default();
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
            for key in held_keys {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = self.conn.send_now(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.conn.send_now(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self.conn.send_now(ProtoEvent::Leave(0), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            } else {
                // Send a second `Leave(0)` datagram so a single lost UDP packet
                // on release does not leave the peer's remote-control state
                // latched until its watchdog fires.
                let _ = self.conn.send_now(ProtoEvent::Leave(0), handle).await;
            }
        }
        released
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Whether `event` is a lock key captured while a locally injected lock key
/// must not be forwarded (lock sync). Forwarding it would toggle the peer back
/// and the two machines would keep flipping the lock.
fn is_suppressed_lock_key(event: &CaptureEvent, until: Option<Instant>, now: Instant) -> bool {
    let CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, .. })) = event else {
        return false;
    };
    (*key == crate::lock_sync::KEY_CAPSLOCK || *key == crate::lock_sync::KEY_NUMLOCK)
        && until.is_some_and(|until| now < until)
}

/// The Windows backend stamps motion with the time its hook got it
/// (diagnostics only): take the stamp for the hand-off log and send the
/// motion without it, as before.
fn take_hook_stamp(capture: &InputCapture, event: &mut CaptureEvent) -> Option<u32> {
    if !stamps_with_service_clock(capture.backend()) {
        return None;
    }
    let CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { time, .. })) = event else {
        return None;
    };
    let stamp = (*time != 0).then_some(*time);
    *time = 0;
    stamp
}

/// Whether a capture event must be ignored because a remote peer is driving
/// this machine.
///
/// Only the incoming [`CaptureType::EnterOnly`] capture may react to a begin in
/// that state: it sends the `Leave` that ends the hand-off. A begin on an
/// outgoing capture comes from the peer's injected motion and would loop the
/// input back if it started a capture.
fn is_suppressed_remote_begin(
    remote_peer: Option<Position>,
    capture_type: CaptureType,
    event: &CaptureEvent,
) -> bool {
    remote_peer.is_some() && capture_type == CaptureType::Default && event.is_begin()
}

/// Whether a `Leave` received while we hold the capture must release it.
///
/// `Leave(serial)` with a non-zero serial is an explicit return hand-off
/// request (retried until acknowledged). `Leave(0)` is the plain release
/// confirmation from peers that advertise
/// [`lan_mouse_proto::capabilities::SERIALIZED_LEAVE`]; older peers, including
/// builds that already acknowledge `Enter`, still use `Leave(0)` as the
/// request, so for them it releases. Without this distinction a confirmation
/// arriving right after a new capture started cancelled that capture and
/// bounced control between the machines at the shared edge.
fn leave_releases_capture(serial: u32, peer_supports_serialized_leave: bool) -> bool {
    serial != 0 || !peer_supports_serialized_leave
}

/// Whether `event` is a key or pointer-button release.
///
/// A lost release leaves the peer with the key/button latched until the next
/// event or the watchdog fires, so these are the only discrete events that are
/// transmitted twice (see the call site). Duplicate releases are harmless on a
/// deduplicating peer: keys are already filtered by the input-emulation
/// pressed-key set, and mouse buttons are filtered the same way.
fn is_release_event(event: &ProtoEvent) -> bool {
    matches!(
        event,
        ProtoEvent::Input(Event::Pointer(PointerEvent::Button { state: 0, .. }))
            | ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key { state: 0, .. }))
    )
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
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
mod enter_state_tests {
    use super::*;

    #[test]
    fn adaptive_retry_interval_clamps_to_bounds() {
        assert_eq!(adaptive_enter_retry_interval(None), ENTER_RETRY_DEFAULT);
        assert_eq!(adaptive_enter_retry_interval(Some(2)), ENTER_RETRY_MIN);
        assert_eq!(
            adaptive_enter_retry_interval(Some(20)),
            Duration::from_millis(40)
        );
        assert_eq!(adaptive_enter_retry_interval(Some(80)), ENTER_RETRY_MAX);
    }

    #[test]
    fn releases_are_recognised_for_redundant_transmission() {
        let button_release = ProtoEvent::Input(Event::Pointer(PointerEvent::Button {
            time: 0,
            button: input_event::BTN_LEFT,
            state: 0,
        }));
        let button_press = ProtoEvent::Input(Event::Pointer(PointerEvent::Button {
            time: 0,
            button: input_event::BTN_LEFT,
            state: 1,
        }));
        let key_release = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: 30,
            state: 0,
        }));
        let key_press = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key: 30,
            state: 1,
        }));
        let motion = ProtoEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: 1.0,
            dy: 0.0,
        }));

        assert!(is_release_event(&button_release));
        assert!(is_release_event(&key_release));
        assert!(!is_release_event(&button_press));
        assert!(!is_release_event(&key_press));
        assert!(!is_release_event(&motion));
        assert!(!is_release_event(&ProtoEvent::Leave(0)));
    }

    #[test]
    fn leave_release_requests_are_distinguished_from_confirmations() {
        assert!(
            leave_releases_capture(7, true),
            "a non-zero serial is an explicit return request and must release"
        );
        assert!(
            !leave_releases_capture(0, true),
            "Leave(0) from a serialized-leave peer is only a confirmation and must not cancel the new capture"
        );
        assert!(
            leave_releases_capture(0, false),
            "legacy peers use Leave(0) as the actual release request"
        );
        assert!(
            leave_releases_capture(7, false),
            "an unexpected serial from a legacy peer must not regress"
        );
    }

    #[test]
    fn a_remote_peer_only_allows_the_incoming_capture_to_begin() {
        let begin = CaptureEvent::Begin;
        let motion = CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: 1.0,
            dy: 0.0,
        }));

        // No remote peer: everything behaves as before.
        assert!(!is_suppressed_remote_begin(
            None,
            CaptureType::Default,
            &begin
        ));
        // Remote peer driving us: the outgoing capture must not start.
        assert!(is_suppressed_remote_begin(
            Some(Position::Left),
            CaptureType::Default,
            &begin
        ));
        // The incoming capture still forwards the hand-off.
        assert!(!is_suppressed_remote_begin(
            Some(Position::Left),
            CaptureType::EnterOnly,
            &begin
        ));
        // Input events after a begin are not affected.
        assert!(!is_suppressed_remote_begin(
            Some(Position::Left),
            CaptureType::Default,
            &motion
        ));
    }
}

#[cfg(test)]
mod capture_handle_tests {
    use super::*;
    use crate::client::ClientManager;
    use crate::handoff::outgoing::Session;
    use crate::handoff::outgoing::{ACTIVATION_BURST_MAX_DELTAS, HANDOFF_RESIDUAL_MAX_PX};

    fn certificate() -> webrtc_dtls::crypto::Certificate {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join("lan-mouse-tests");
        std::fs::create_dir_all(&dir).expect("test dir");
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("capture-cert-{}-{unique}.pem", std::process::id()));
        let _ = std::fs::remove_file(&path);
        crate::crypto::generate_key_and_cert(&path).expect("generate certificate")
    }

    fn capture_task(captures: Vec<(CaptureHandle, Position, CaptureType)>) -> CaptureTask {
        // Default tests use the deterministic fake connection; the real
        // LanMouseConnection is only needed when the test exercises peer
        // capability negotiation.
        capture_task_with_connection(captures, Box::new(FakeConnection::new()))
    }

    fn capture_task_with_manager(
        captures: Vec<(CaptureHandle, Position, CaptureType)>,
        manager: ClientManager,
    ) -> CaptureTask {
        capture_task_with_connection(
            captures,
            Box::new(LanMouseConnection::new(certificate(), manager, 1000)),
        )
    }

    fn capture_task_with_connection(
        captures: Vec<(CaptureHandle, Position, CaptureType)>,
        conn: Box<dyn CaptureConnection>,
    ) -> CaptureTask {
        capture_task_with_events(captures, conn).0
    }

    /// Like [`Self::capture_task`] but keeps the event receiver, so tests can
    /// observe which `ICaptureEvent`s the task surfaces.
    fn capture_task_with_events(
        captures: Vec<(CaptureHandle, Position, CaptureType)>,
        conn: Box<dyn CaptureConnection>,
    ) -> (CaptureTask, Receiver<ICaptureEvent>) {
        let (mut task, event_rx) = CaptureTask::for_test(conn);
        task.captures = captures;
        (task, event_rx)
    }

    #[test]
    fn enter_event_uses_enter_at_only_when_the_peer_advertises_it() {
        use crate::config::ConfigClient;
        use lan_mouse_proto::{CAPABILITIES, Position as ProtoPosition};

        let config = |active: bool| ConfigClient {
            ips: std::collections::HashSet::new(),
            hostname: None,
            port: 4242,
            pos: lan_mouse_ipc::Position::Left,
            active,
            enter_hook: None,
            leave_hook: None,
            sensitivity: 100,
            fingerprint: None,
            edge_mapping: Default::default(),
            placement_changed_at: None,
        };

        let modern = ClientManager::default();
        let modern_handle = modern.add_with_config(config(true));
        modern.set_peer_hello(modern_handle, Some(*b"fork0000"), 1, CAPABILITIES, None);
        let mut task = capture_task_with_manager(vec![], modern);
        task.outgoing
            .set_for_test(Session::AwaitingAck(7), Some(0.25), Instant::now());
        match task.enter_event(modern_handle, ProtoPosition::Right) {
            ProtoEvent::EnterAt { pos, along, .. } => {
                assert_eq!(pos as u8, ProtoPosition::Right as u8);
                assert_eq!(along, 0.25);
            }
            other => panic!("modern peer must get EnterAt, got {other:?}"),
        }

        let legacy = ClientManager::default();
        let legacy_handle = legacy.add_with_config(config(true));
        legacy.set_peer_hello(legacy_handle, Some(*b"legacy00"), 0, 0, None);
        let mut task = capture_task_with_manager(vec![], legacy);
        task.outgoing
            .set_for_test(Session::AwaitingAck(7), Some(0.25), Instant::now());
        assert!(matches!(
            task.enter_event(legacy_handle, ProtoPosition::Right),
            ProtoEvent::Enter { .. }
        ));
    }

    #[test]
    fn a_literal_edge_map_converts_the_entry_coordinate() {
        use crate::config::ConfigClient;
        use lan_mouse_ipc::{DisplayRect, EdgeMapping};
        use lan_mouse_proto::{CAPABILITIES, Position as ProtoPosition};

        let manager = ClientManager::default();
        let handle = manager.add_with_config(ConfigClient {
            ips: std::collections::HashSet::new(),
            hostname: None,
            port: 4242,
            pos: lan_mouse_ipc::Position::Right,
            active: true,
            enter_hook: None,
            leave_hook: None,
            sensitivity: 100,
            fingerprint: None,
            edge_mapping: Default::default(),
            placement_changed_at: None,
        });
        manager.set_peer_hello(handle, Some(*b"fork0000"), 1, CAPABILITIES, None);
        let mut task = capture_task_with_manager(vec![], manager);
        let rect = |width, height| DisplayRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        // 1440 px tall here, a 1080 px tall peer whose top is 200 px lower.
        let map = crate::edge_map::LiteralEdge::new(
            EdgeMapping::Literal { offset: 200 },
            lan_mouse_ipc::Position::Right,
            &[rect(2560, 1440)],
            &[rect(1920, 1080)],
        );
        task.set_edge_map(handle, map);
        task.outgoing.set_for_test(
            Session::AwaitingAck(7),
            Some(740.0 / 1440.0),
            Instant::now(),
        );
        match task.enter_event(handle, ProtoPosition::Left) {
            ProtoEvent::EnterAt { along, .. } => assert!((along - 0.5).abs() < 1e-4, "{along}"),
            other => panic!("expected EnterAt, got {other:?}"),
        }
        // Back to proportional: the fraction goes out unchanged.
        task.set_edge_map(handle, None);
        match task.enter_event(handle, ProtoPosition::Left) {
            ProtoEvent::EnterAt { along, .. } => assert_eq!(along, 740.0 / 1440.0),
            other => panic!("expected EnterAt, got {other:?}"),
        }
    }

    /// The retry timer may be 25-100 ms away, so the first input after a lost
    /// `Enter` repairs the hand-off itself, at most once per throttle window.
    #[tokio::test(flavor = "current_thread")]
    async fn a_lost_enter_is_paired_at_most_once_per_throttle_window() {
        let mut task = capture_task(vec![(7, Position::Left, CaptureType::Default)]);
        task.outgoing
            .set_for_test(Session::AwaitingAck(7), None, Instant::now());

        task.pair_enter_if_due(7).await;
        let first = task
            .outgoing
            .last_pair()
            .expect("first pair is due immediately");
        task.pair_enter_if_due(7).await;
        assert_eq!(
            task.outgoing.last_pair(),
            Some(first),
            "a second call inside the throttle window must not send another Enter"
        );

        // Simulate the throttle window elapsing instead of sleeping.
        task.outgoing.set_last_pair_for_test(Some(
            Instant::now() - ENTER_PAIR_THROTTLE - Duration::from_millis(1),
        ));
        task.pair_enter_if_due(7).await;
        assert!(
            task.outgoing.last_pair().is_some_and(|last| last > first),
            "the next input after the throttle window gets a fresh repair Enter"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pairing_is_inert_after_the_ack_and_for_other_handles() {
        let mut task = capture_task(vec![(7, Position::Left, CaptureType::Default)]);
        // driving, with an `Enter` serial still in flight
        task.outgoing
            .set_for_test(Session::AwaitingAck(7), None, Instant::now());
        let serial = task.outgoing.serial();
        task.outgoing
            .set_for_test(Session::Driving(7), None, Instant::now());
        assert_eq!(task.outgoing.awaiting_ack(), Some(serial));
        task.pair_enter_if_due(7).await;
        assert!(
            task.outgoing.last_pair().is_none(),
            "an acknowledged hand-off must not be retransmitted"
        );

        task.outgoing
            .set_for_test(Session::AwaitingAck(7), None, Instant::now());
        task.pair_enter_if_due(8).await;
        assert!(
            task.outgoing.last_pair().is_none(),
            "only the active client's hand-off is repaired"
        );
    }

    #[test]
    fn lookups_of_a_destroyed_capture_return_none() {
        let task = capture_task(vec![(7, Position::Left, CaptureType::Default)]);
        assert_eq!(task.get_pos(7), Some(Position::Left));
        assert_eq!(task.get_type(7), Some(CaptureType::Default));
        assert_eq!(task.get_pos(8), None);
        assert_eq!(task.get_type(8), None);
    }

    /// Regression: an event queued for a capture that was destroyed in the
    /// meantime used to panic with "no such capture" and take the service down.
    /// Two captures can share a screen edge (Default + incoming EnterOnly), and
    /// InputCapture fans a backend event out to both ids, so a Destroy can
    /// overtake the queued copy.
    #[tokio::test(flavor = "current_thread")]
    async fn an_event_for_a_destroyed_capture_is_ignored() {
        let mut task = capture_task(vec![(7, Position::Left, CaptureType::Default)]);
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        capture.create(7, Position::Left).await.expect("create");
        task.remove_capture(7);
        task.handle_capture_event(&mut capture, (7, CaptureEvent::Begin))
            .await
            .expect("a stale event must not fail or panic");
        capture.terminate().await.expect("terminate");
    }

    #[derive(Clone)]
    struct FakeConnection {
        sent: Rc<RefCell<Vec<ProtoEvent>>>,
        supports_ack: bool,
        supports_serialized_leave: bool,
        supports_edge_coordinate: bool,
        connected: bool,
        /// optional protocol features the fake peer advertises
        caps: u32,
    }

    impl FakeConnection {
        fn new() -> Self {
            Self {
                sent: Rc::new(RefCell::new(Vec::new())),
                supports_ack: true,
                supports_serialized_leave: true,
                supports_edge_coordinate: true,
                connected: true,
                caps: 0,
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl CaptureConnection for FakeConnection {
        fn peer_supports_enter_ack(&self, _handle: CaptureHandle) -> bool {
            self.supports_ack
        }

        fn peer_supports_serialized_leave(&self, _handle: CaptureHandle) -> bool {
            self.supports_serialized_leave
        }

        fn peer_supports_edge_coordinate(&self, _handle: CaptureHandle) -> bool {
            self.supports_edge_coordinate
        }

        fn peer_supports(&self, _handle: CaptureHandle, cap: u32) -> bool {
            self.caps & cap != 0
        }

        fn peer_rtt_ms(&self, _handle: CaptureHandle) -> Option<u32> {
            Some(2)
        }

        fn is_connected(&self, _handle: CaptureHandle) -> bool {
            self.connected
        }

        fn ensure_connected(&self, _handle: CaptureHandle) {}

        async fn send_with_grace(
            &self,
            event: ProtoEvent,
            _handle: CaptureHandle,
            _grace: Duration,
        ) -> Result<(), LanMouseConnectionError> {
            if !self.connected {
                return Err(LanMouseConnectionError::NotConnected);
            }
            self.sent.borrow_mut().push(event);
            Ok(())
        }

        async fn send_now(
            &self,
            event: ProtoEvent,
            _handle: CaptureHandle,
        ) -> Result<(), LanMouseConnectionError> {
            if !self.connected {
                return Err(LanMouseConnectionError::NotConnected);
            }
            self.sent.borrow_mut().push(event);
            Ok(())
        }

        async fn recv(&mut self) -> (CaptureHandle, ProtoEvent) {
            std::future::pending::<()>().await;
            unreachable!()
        }

        async fn disconnect(&self, _handle: CaptureHandle) {}

        async fn drop_transport(&self, _handle: CaptureHandle) {}
    }

    #[tokio::test(flavor = "current_thread")]
    async fn begin_at_is_forwarded_as_enter_at_with_the_crossing_coordinate() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");

        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.25)))
            .await
            .expect("begin");
        {
            let sent = sent.borrow();
            match sent.first() {
                Some(ProtoEvent::EnterAt { pos, along, .. }) => {
                    assert_eq!(*pos as u8, lan_mouse_proto::Position::Right as u8);
                    assert_eq!(*along, 0.25);
                }
                other => panic!("expected EnterAt, got {other:?}"),
            }
        }

        task.handle_capture_event(
            &mut capture,
            (
                7,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
                    time: 0,
                    dx: -2.0,
                    dy: 0.0,
                })),
            ),
        )
        .await
        .expect("motion");
        {
            let sent = sent.borrow();
            assert!(
                sent.iter()
                    .any(|event| matches!(event, ProtoEvent::Input(_))),
                "forward motion must be forwarded after EnterAt: {sent:?}"
            );
        }

        capture.terminate().await.expect("terminate");
    }

    /// The crossing motion must reach the peer at once. A timed settle window
    /// here was felt as the cursor briefly sticking at the shared edge, and it
    /// also made the user pull back (reverse motion) to retry.
    #[tokio::test(flavor = "current_thread")]
    async fn the_first_forward_motion_after_a_handoff_is_forwarded_immediately() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        // Keep the guard window wide so the assertion does not race test
        // scheduling; the real 200 ms value is pinned in a separate test.
        task.outgoing
            .guard_mut()
            .hold_until(Instant::now() + Duration::from_secs(60));

        send_pointer(&mut task, &mut capture, -2.0, 0.0).await;

        assert_eq!(
            sent_motions(&sent),
            vec![(-2.0, 0.0)],
            "the first forward motion must be forwarded without any settle window"
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.remaining_px),
            Some(HANDOFF_RESIDUAL_MAX_PX),
            "a forward delta must not disarm the reverse guard: an old receiver \
             returns on the backswing that arrives after the crossing motion"
        );
        capture.terminate().await.expect("terminate");
    }

    /// Crossing an edge produces a burst of reverse deltas (compositor warp and
    /// backswing) before the motion that continues the crossing. Forwarding
    /// them makes the receiver hand control straight back, so the whole leading
    /// burst is suppressed.
    #[tokio::test(flavor = "current_thread")]
    async fn the_leading_reverse_burst_after_a_handoff_is_suppressed() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        task.outgoing
            .guard_mut()
            .hold_until(Instant::now() + Duration::from_secs(60));

        // Back into the source screen: on the receiver these point out of its
        // entry edge and trigger an immediate LeaveAt.
        for dx in [2.0, 5.0, 7.0] {
            send_pointer(&mut task, &mut capture, dx, 0.0).await;
        }
        assert!(
            sent_motions(&sent).is_empty(),
            "the residual reverse burst must not be forwarded: {:?}",
            sent.borrow()
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.remaining_px),
            Some(HANDOFF_RESIDUAL_MAX_PX - 14.0),
            "the suppressed distance must be tracked"
        );

        // The actual crossing motion is forwarded.
        send_pointer(&mut task, &mut capture, -2.0, 0.0).await;
        assert_eq!(
            sent_motions(&sent),
            vec![(-2.0, 0.0)],
            "forward motion after the residual burst must be forwarded"
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.remaining_px),
            Some(HANDOFF_RESIDUAL_MAX_PX - 14.0),
            "forward motion neither consumes the reverse budget nor disarms the guard"
        );
        capture.terminate().await.expect("terminate");
    }

    /// Simulate the bounded position-aware hand-off filter expiring without
    /// sleeping: the pointer never moved clearly inward.
    fn expire_handoff_filter(task: &mut CaptureTask) {
        let expired = Instant::now() - Duration::from_millis(1);
        task.outgoing.guard_mut().hold_until(expired);
        task.outgoing.guard_mut().hold_until(expired);
    }

    /// The touchpad backswing keeps producing reverse deltas *after* the
    /// crossing motion. Old receivers hand control back on those residuals, so
    /// the guard must stay armed after the first forward delta: the tracked
    /// pointer is still inside the entry band while the backswing arrives.
    #[tokio::test(flavor = "current_thread")]
    async fn reverse_residual_after_the_first_forward_is_suppressed_until_the_handoff_settles() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        let pinned = Instant::now() + Duration::from_secs(60);
        task.outgoing.guard_mut().hold_until(pinned);

        // The crossing motion is forwarded at once.
        send_pointer(&mut task, &mut capture, -3.0, 0.0).await;
        // The post-forward backswing residuals are dropped.
        send_pointer(&mut task, &mut capture, 4.0, 0.0).await;
        send_pointer(&mut task, &mut capture, 6.0, 0.0).await;

        assert_eq!(
            sent_motions(&sent),
            vec![(-3.0, 0.0)],
            "reverse residuals after the first forward delta must stay suppressed"
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.remaining_px),
            Some(HANDOFF_RESIDUAL_MAX_PX - 10.0),
            "the post-forward residual distance must be tracked"
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.window_until),
            Some(pinned),
            "dropped deltas must not extend the fixed hand-off window"
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.leading_until),
            Some(pinned),
            "dropped deltas must not extend the position-aware bound either"
        );

        // Once the bounded filter is over the same reverse motion is forwarded
        // (the deliberate hand-back is delayed, never lost).
        expire_handoff_filter(&mut task);
        send_pointer(&mut task, &mut capture, 5.0, 0.0).await;
        assert_eq!(sent_motions(&sent), vec![(-3.0, 0.0), (5.0, 0.0)]);
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.remaining_px)
                .is_none()
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.window_until)
                .is_none()
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.inward_px)
                .is_none()
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.leading_until)
                .is_none()
        );
        capture.terminate().await.expect("terminate");
    }

    /// No timed settle: the guard is direction-aware. Forward deltas are
    /// forwarded immediately even while reverse residuals are being dropped.
    #[tokio::test(flavor = "current_thread")]
    async fn forward_motion_is_never_delayed_or_dropped_by_the_reverse_guard() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        task.outgoing
            .guard_mut()
            .hold_until(Instant::now() + Duration::from_secs(60));

        send_pointer(&mut task, &mut capture, 4.0, 0.0).await;
        send_pointer(&mut task, &mut capture, -2.0, 0.0).await;
        send_pointer(&mut task, &mut capture, -3.0, 0.0).await;
        send_pointer(&mut task, &mut capture, 5.0, 0.0).await;

        assert_eq!(
            sent_motions(&sent),
            vec![(-2.0, 0.0), (-3.0, 0.0)],
            "forward deltas must be forwarded immediately, reverse deltas dropped"
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.remaining_px),
            Some(HANDOFF_RESIDUAL_MAX_PX - 9.0)
        );
        capture.terminate().await.expect("terminate");
    }

    /// A single observed activation warp can exceed the old 32 px accumulation
    /// bound by itself (serial 3: -63.272 px). Forwarding it whole was
    /// interpreted by the old receiver as a deliberate hand-back and fired
    /// `LeaveAt`, keeping the source cursor visible at the border.
    #[tokio::test(flavor = "current_thread")]
    async fn a_single_large_reverse_warp_inside_the_window_is_suppressed() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        task.outgoing
            .guard_mut()
            .hold_until(Instant::now() + Duration::from_secs(60));

        send_pointer(&mut task, &mut capture, 63.272, 0.0).await;
        assert!(
            sent_motions(&sent).is_empty(),
            "a single large activation warp must be suppressed inside the window"
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.remaining_px),
            Some(0.0),
            "the trace distance saturates at 0 but the window keeps the guard armed"
        );

        // Forward motion crosses immediately, and reverse motion after it is
        // still inside the same fixed window.
        send_pointer(&mut task, &mut capture, -3.025, 0.0).await;
        send_pointer(&mut task, &mut capture, 17.961, 0.0).await;
        assert_eq!(
            sent_motions(&sent),
            vec![(-3.025, 0.0)],
            "forward motion is immediate; the post-forward residual is guarded"
        );
        capture.terminate().await.expect("terminate");
    }

    /// A capture started by our own pointer walk ("go to" on a desktop that
    /// only captures at its barrier): the walk is still pushing for a few
    /// events, and that motion must not reach the peer as the user's.
    #[tokio::test(flavor = "current_thread")]
    async fn the_pointer_walk_after_a_pushed_entry_is_not_forwarded() {
        for pushed in [false, true] {
            let fake = FakeConnection::new();
            let sent = fake.sent.clone();
            let mut task = capture_task_with_connection(
                vec![(7, Position::Left, CaptureType::Default)],
                Box::new(fake),
            );
            let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
                .await
                .expect("dummy capture");
            if pushed {
                task.pushed_entry = Some((7, Instant::now()));
            }
            task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
                .await
                .expect("begin");
            // the walk's next step, outward (towards the peer on the left)
            send_pointer(&mut task, &mut capture, -30.0, 0.0).await;
            if pushed {
                assert!(
                    sent_motions(&sent).is_empty(),
                    "the walk leaked into the peer"
                );
                assert!(
                    task.pushed_entry.is_none(),
                    "the entry consumed the push marker"
                );
            } else {
                assert_eq!(
                    sent_motions(&sent),
                    vec![(-30.0, 0.0)],
                    "a user's crossing is forwarded"
                );
            }
            capture.terminate().await.expect("terminate");
        }
    }

    /// AltGr + Right Shift + 2 while driving a peer: the peer gets the
    /// modifiers but never the "2" (neither down nor up), and the service is
    /// told to switch.
    #[tokio::test(flavor = "current_thread")]
    async fn the_digit_of_a_switch_hotkey_never_reaches_the_peer() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let (mut task, mut events) = capture_task_with_events(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        const KEY_2: u32 = 3;
        for (key, state) in [(100, 1), (54, 1), (KEY_2, 1), (KEY_2, 0), (54, 0), (100, 0)] {
            let event = CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key,
                state,
            }));
            task.handle_capture_event(&mut capture, (7, event))
                .await
                .expect("key");
        }
        let keys: Vec<u32> = sent
            .borrow()
            .iter()
            .filter_map(|event| match event {
                ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, .. })) => Some(*key),
                _ => None,
            })
            .collect();
        assert!(
            !keys.contains(&KEY_2),
            "the digit reached the peer: {keys:?}"
        );
        assert!(
            keys.contains(&100) && keys.contains(&54),
            "modifiers are forwarded: {keys:?}"
        );
        let mut switched = false;
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(20), events.recv()).await
        {
            if let ICaptureEvent::Switch { target, from } = event {
                assert_eq!(target, crate::switch_hotkey::SwitchTarget::Pc(2));
                assert_eq!(from, Some(7));
                switched = true;
            }
        }
        assert!(switched, "the service was not told to switch");
        capture.terminate().await.expect("terminate");
    }

    fn key_ups(sent: &Rc<RefCell<Vec<ProtoEvent>>>) -> Vec<u32> {
        sent.borrow()
            .iter()
            .filter_map(|event| match event {
                ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    key, state: 0, ..
                })) => Some(*key),
                _ => None,
            })
            .collect()
    }

    async fn type_keys(task: &mut CaptureTask, capture: &mut InputCapture, keys: &[(u32, u8)]) {
        for &(key, state) in keys {
            let event = CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                time: 0,
                key,
                state,
            }));
            task.handle_capture_event(capture, (7, event))
                .await
                .expect("key");
        }
    }

    /// AltGr + Right Shift fires on the release of the first of the two: the
    /// peer saw that key go down, so it must also see it go up, or it is
    /// left holding Shift (or AltGr) after the keyboard moved away.
    #[tokio::test(flavor = "current_thread")]
    async fn the_next_pc_hotkey_leaves_no_key_held_on_the_peer() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let (mut task, _events) = capture_task_with_events(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        type_keys(&mut task, &mut capture, &[(100, 1), (54, 1), (54, 0)]).await;
        assert!(
            key_ups(&sent).contains(&54),
            "Right Shift was never released on the peer"
        );
        capture.terminate().await.expect("terminate");
    }

    /// The emergency release fires on Right Shift's release; the peer must
    /// get that release before the keyboard comes home.
    #[tokio::test(flavor = "current_thread")]
    async fn the_emergency_release_leaves_no_shift_held_on_the_peer() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let (mut task, _events) = capture_task_with_events(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        type_keys(&mut task, &mut capture, &[(54, 1)]).await;
        // as if Right Shift had been held for the whole hold time
        task.emergency = crate::emergency_release::EmergencyRelease::held_since_for_test(
            Instant::now() - crate::emergency_release::HOLD,
        );
        type_keys(&mut task, &mut capture, &[(54, 0)]).await;
        assert_eq!(
            task.outgoing.active(),
            None,
            "the emergency release brought the keyboard home"
        );
        assert!(
            key_ups(&sent).contains(&54),
            "Right Shift was never released on the peer"
        );
        capture.terminate().await.expect("terminate");
    }

    /// A reverse burst larger than the old 32 px accumulation bound used to be
    /// forwarded whole as a "deliberate hand-back". The fixed window is now the
    /// only decision: no reverse delta leaks inside it, regardless of size.
    #[tokio::test(flavor = "current_thread")]
    async fn a_large_reverse_burst_inside_the_window_is_never_forwarded() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        task.outgoing
            .guard_mut()
            .hold_until(Instant::now() + Duration::from_secs(60));

        // Observed serial 2 shape: -17.96 residual + -16.94 warp (34.9 px),
        // expanded into per-event bursts around the old budget boundary.
        send_pointer(&mut task, &mut capture, 20.0, 0.0).await;
        send_pointer(&mut task, &mut capture, 16.0, 0.0).await;
        send_pointer(&mut task, &mut capture, 20.0, 0.0).await;
        assert!(
            sent_motions(&sent).is_empty(),
            "no part of a large reverse burst may leak inside the window: {:?}",
            sent.borrow()
        );
        assert_eq!(
            task.outgoing.guard_mut().armed().map(|a| a.remaining_px),
            Some(0.0),
            "a burst past the nominal bound saturates the trace distance"
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.window_until)
                .is_some(),
            "the guard is bounded by the window, not by accumulated distance"
        );

        // Delayed, not lost: once the bounded filter expires the reverse motion
        // passes (the pointer is still near the edge, so only the time bound
        // can end suppression; a held reverse gesture is never blocked longer).
        expire_handoff_filter(&mut task);
        send_pointer(&mut task, &mut capture, 20.0, 0.0).await;
        assert_eq!(
            sent_motions(&sent),
            vec![(20.0, 0.0)],
            "reverse motion after the bounded filter must be forwarded unchanged"
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.remaining_px)
                .is_none()
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.window_until)
                .is_none()
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.inward_px)
                .is_none()
        );
        capture.terminate().await.expect("terminate");
    }

    /// A genuine reverse return after the bounded guard must be forwarded
    /// untouched: an intentional hand-back must never need extra force.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reverse_return_after_the_guard_window_is_forwarded() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        task.outgoing
            .guard_mut()
            .hold_until(Instant::now() + Duration::from_secs(60));
        task.outgoing
            .guard_mut()
            .hold_until(Instant::now() + Duration::from_secs(60));

        send_pointer(&mut task, &mut capture, -3.0, 0.0).await;
        // A residual backswing right after the crossing is still guarded.
        send_pointer(&mut task, &mut capture, 5.0, 0.0).await;
        assert_eq!(sent_motions(&sent), vec![(-3.0, 0.0)]);

        // Simulate the bounded hand-off filter elapsing instead of sleeping.
        expire_handoff_filter(&mut task);
        send_pointer(&mut task, &mut capture, 5.0, 0.0).await;
        assert_eq!(
            sent_motions(&sent),
            vec![(-3.0, 0.0), (5.0, 0.0)],
            "a reverse delta after the bounded guard must be forwarded"
        );
        assert!(
            task.outgoing
                .guard_mut()
                .armed()
                .map(|a| a.remaining_px)
                .is_none()
        );
        capture.terminate().await.expect("terminate");
    }

    /// Build a capture task whose fake peer advertises `ENTRY_GUARDED`.
    async fn guarded_receiver_task() -> (CaptureTask, Rc<RefCell<Vec<ProtoEvent>>>, InputCapture) {
        let mut fake = FakeConnection::new();
        fake.caps = lan_mouse_proto::capabilities::ENTRY_GUARDED;
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        (task, sent, capture)
    }

    /// A receiver of this build (`ENTRY_GUARDED`) decides returns by position
    /// alone, so the source filters only the activation residual, by its
    /// shape: no timed window is armed, and a quick come-back after the
    /// crossing passes once the post-forward backswing slot is used.
    #[tokio::test(flavor = "current_thread")]
    async fn a_guarded_receiver_gets_the_shape_guard_without_any_window() {
        let (mut task, sent, mut capture) = guarded_receiver_task().await;
        let now = Instant::now();
        for until in [
            task.outgoing.guard_mut().armed().map(|a| a.window_until),
            task.outgoing.guard_mut().armed().map(|a| a.leading_until),
        ] {
            assert!(
                until.is_none_or(|until| until <= now),
                "no timed window may be armed for a guarded receiver"
            );
        }
        assert_eq!(
            task.outgoing.guard_mut().armed().and_then(|a| a.shape),
            Some(crate::handoff::outgoing::ResidualShape::default())
        );

        // GNOME shape: activation burst, forward, post-forward backswing.
        send_pointer(&mut task, &mut capture, 2.0, 0.0).await;
        send_pointer(&mut task, &mut capture, 5.0, 0.0).await;
        send_pointer(&mut task, &mut capture, -3.0, 0.0).await;
        send_pointer(&mut task, &mut capture, 17.0, 0.0).await;
        assert_eq!(sent_motions(&sent), vec![(-3.0, 0.0)]);

        // The very next reverse delta is the user's: forwarded at once.
        send_pointer(&mut task, &mut capture, 5.0, 0.0).await;
        assert_eq!(
            sent_motions(&sent),
            vec![(-3.0, 0.0), (5.0, 0.0)],
            "a quick return must not be swallowed"
        );
        capture.terminate().await.expect("terminate");
    }

    /// The deliberate-return scene of the corpus: one forward delta, then a
    /// return. Only the backswing-sized first reverse delta is dropped, the
    /// rest of the gesture goes through - nothing waits for a clock.
    #[tokio::test(flavor = "current_thread")]
    async fn a_guarded_receiver_loses_at_most_one_delta_of_a_quick_return() {
        let (mut task, sent, mut capture) = guarded_receiver_task().await;
        send_pointer(&mut task, &mut capture, -3.0, 0.0).await;
        for _ in 0..3 {
            send_pointer(&mut task, &mut capture, 9.0, 0.0).await;
        }
        assert_eq!(
            sent_motions(&sent),
            vec![(-3.0, 0.0), (9.0, 0.0), (9.0, 0.0)]
        );
        capture.terminate().await.expect("terminate");
    }

    /// A return straight away, with no forward delta at all, is bounded by
    /// the activation-burst count instead of being dropped forever.
    #[tokio::test(flavor = "current_thread")]
    async fn a_guarded_receiver_bounds_the_activation_burst_by_count() {
        let (mut task, sent, mut capture) = guarded_receiver_task().await;
        for _ in 0..(ACTIVATION_BURST_MAX_DELTAS + 2) {
            send_pointer(&mut task, &mut capture, 4.0, 0.0).await;
        }
        assert_eq!(sent_motions(&sent), vec![(4.0, 0.0), (4.0, 0.0)]);
        capture.terminate().await.expect("terminate");
    }

    // -----------------------------------------------------------------
    // Old-receiver compatibility (Windows still on release 0.2.18)
    // -----------------------------------------------------------------

    /// Effective reverse margin of the old Windows receiver: it parks the
    /// cursor on the entry edge (1 px inside) and hands control back once the
    /// tracked pointer is pushed 2 px past it, i.e. ~3 px of outward motion.
    /// The model below anchors at the edge itself, which is the strict version
    /// of that behaviour.
    const OLD_RECEIVER_RETURN_MARGIN_PX: f64 = 3.0;

    /// Behavioural model of the release 0.2.18 receiver's return detector: it
    /// tracks the raw position on the hand-off axis and requests the hand-back
    /// once that position is more than the return margin past the entry edge.
    #[derive(Default)]
    struct OldReceiverModel {
        /// Distance out of the entry edge; negative means inside the screen.
        outward_px: f64,
        /// 1 once the receiver has asked for control back (it stops tracking).
        returns: u32,
    }

    impl OldReceiverModel {
        fn apply(&mut self, pos: Position, dx: f64, dy: f64) {
            self.outward_px += handoff_outward_px(pos, dx, dy);
            if self.returns == 0 && self.outward_px > OLD_RECEIVER_RETURN_MARGIN_PX {
                self.returns = 1;
            }
        }
    }

    /// Compatibility contract with the old Windows receiver: the raw delta
    /// sequences from the hand-off trace (activation warp/backswing, forward
    /// deltas, post-forward backswing residual) must not make the old receiver
    /// hand control back. This includes the serial 2 burst (34.9 px reverse)
    /// and the serial 3 single 63 px warp that used to leak whole past the
    /// 32 px accumulation bound. The first forward delta must still move the
    /// old receiver cursor inward immediately, and a deliberate return after
    /// the window must still be delivered.
    ///
    /// Deltas are source-side (`Position::Left`): reverse is positive `dx`,
    /// forward negative, mirroring the trace magnitudes.
    #[tokio::test(flavor = "current_thread")]
    async fn the_reverse_guard_keeps_an_old_receiver_from_handing_control_back() {
        let scenes: [(&str, &[f64]); 3] = [
            (
                "serial1 post-forward backswing",
                &[5.0, 7.0, -2.0, 4.0, 5.0],
            ),
            ("serial2 full backswing", &[17.961, -12.390, 16.938]),
            ("serial3 single 63 px warp", &[63.272, -3.025]),
        ];

        for (label, raw) in scenes {
            let fake = FakeConnection::new();
            let sent = fake.sent.clone();
            let mut task = capture_task_with_connection(
                vec![(7, Position::Left, CaptureType::Default)],
                Box::new(fake),
            );
            let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
                .await
                .expect("dummy capture");
            task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
                .await
                .expect("begin");
            task.outgoing
                .guard_mut()
                .hold_until(Instant::now() + Duration::from_secs(60));
            task.outgoing
                .guard_mut()
                .hold_until(Instant::now() + Duration::from_secs(60));

            let mut receiver = OldReceiverModel::default();
            let mut replayed = 0usize;
            let mut expected_inward = 0.0;
            for &dx in raw {
                send_pointer(&mut task, &mut capture, dx, 0.0).await;
                expected_inward += dx.min(0.0);
                let forwarded = sent_motions(&sent);
                for (fdx, fdy) in &forwarded[replayed..] {
                    receiver.apply(Position::Left, *fdx, *fdy);
                }
                replayed = forwarded.len();
            }

            assert!(
                sent_motions(&sent).iter().all(|(dx, _)| *dx <= 0.0),
                "{label}: no reverse delta may reach the old receiver inside the guard: {:?}",
                sent_motions(&sent)
            );
            assert_eq!(
                receiver.returns, 0,
                "{label}: the old receiver must never hand control back inside the guard"
            );
            assert!(
                (receiver.outward_px - expected_inward).abs() < 1e-9,
                "{label}: only forward motion may move the old receiver cursor, outward={}",
                receiver.outward_px
            );

            // Model sensitivity: the same raw deltas without the guard do hand
            // control back, so the assertions above are meaningful.
            let mut unguarded = OldReceiverModel::default();
            for &dx in raw {
                unguarded.apply(Position::Left, dx, 0.0);
            }
            assert!(
                unguarded.returns > 0,
                "{label}: the old receiver must return without the source-side reverse guard"
            );

            // Delayed, not lost: an intentional hand-back after the bounded
            // filter is forwarded and reaches the old receiver.
            expire_handoff_filter(&mut task);
            send_pointer(&mut task, &mut capture, 20.0, 0.0).await;
            let forwarded = sent_motions(&sent);
            for (fdx, fdy) in &forwarded[replayed..] {
                receiver.apply(Position::Left, *fdx, *fdy);
            }
            assert_eq!(
                receiver.returns, 1,
                "{label}: a reverse push after the bounded filter must reach the old receiver"
            );
            capture.terminate().await.expect("terminate");
        }
    }

    /// A late activation warp that arrives after the fixed telemetry window
    /// while the receiver cursor is still next to the entry edge must still be
    /// suppressed: the source tracks the forwarded displacement, so a pointer
    /// that never moved clearly inward is still in the activation residual
    /// phase (ranked cause #1 of the bidirectional analysis).
    #[tokio::test(flavor = "current_thread")]
    async fn a_late_reverse_residual_is_suppressed_while_the_pointer_is_near_the_edge() {
        // Source-side sign conventions: Position::Left => forward is -dx,
        // Position::Right => forward is +dx (see `handoff_outward_px`).
        for (pos, fwd_sign) in [(Position::Left, -1.0_f64), (Position::Right, 1.0)] {
            let fake = FakeConnection::new();
            let sent = fake.sent.clone();
            let mut task =
                capture_task_with_connection(vec![(7, pos, CaptureType::Default)], Box::new(fake));
            let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
                .await
                .expect("dummy capture");
            task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
                .await
                .expect("begin");

            // A small crossing motion: still inside the entry band.
            send_pointer(&mut task, &mut capture, fwd_sign * 3.0, 0.0).await;
            // The fixed telemetry window expires (simulated), but the pointer
            // has not moved clearly inward; a late ~17 px activation warp
            // arrives.
            task.outgoing
                .guard_mut()
                .end_window(Instant::now() - Duration::from_millis(1));
            send_pointer(&mut task, &mut capture, -fwd_sign * 17.0, 0.0).await;

            assert_eq!(
                sent_motions(&sent),
                vec![(fwd_sign * 3.0, 0.0)],
                "{pos:?}: a late reverse warp next to the edge must not be forwarded"
            );
            assert_eq!(
                task.outgoing.guard_mut().armed().map(|a| a.inward_px),
                Some(3.0),
                "{pos:?}: the tracked inward displacement must be integrated from forwarded deltas"
            );
            assert!(
                task.outgoing
                    .guard_mut()
                    .armed()
                    .map(|a| a.leading_until)
                    .is_some(),
                "{pos:?}: the position-aware filter must still be armed"
            );
            capture.terminate().await.expect("terminate");
        }
    }

    /// No extra force: once the tracked pointer moved clearly inward, reverse
    /// motion is user intent and must be forwarded immediately, even before
    /// the bounded filter expired (position decides, time only bounds).
    #[tokio::test(flavor = "current_thread")]
    async fn a_reverse_gesture_after_clearly_moving_inward_is_forwarded_immediately() {
        for (pos, fwd_sign) in [(Position::Left, -1.0_f64), (Position::Right, 1.0)] {
            let fake = FakeConnection::new();
            let sent = fake.sent.clone();
            let mut task =
                capture_task_with_connection(vec![(7, pos, CaptureType::Default)], Box::new(fake));
            let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
                .await
                .expect("dummy capture");
            task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
                .await
                .expect("begin");

            for _ in 0..5 {
                send_pointer(&mut task, &mut capture, fwd_sign * 12.0, 0.0).await;
            }
            assert_eq!(
                sent_motions(&sent).len(),
                5,
                "{pos:?}: every forward delta must be forwarded immediately"
            );
            assert!(
                task.outgoing
                    .guard_mut()
                    .armed()
                    .map(|a| a.inward_px)
                    .is_none(),
                "{pos:?}: 60 px inward is clearly inside; the residual filter must disarm"
            );

            let reverse = -fwd_sign * 10.0;
            send_pointer(&mut task, &mut capture, reverse, 0.0).await;
            assert_eq!(
                sent_motions(&sent).last().copied(),
                Some((reverse, 0.0)),
                "{pos:?}: a deliberate reverse after moving inward must be forwarded"
            );
            capture.terminate().await.expect("terminate");
        }
    }

    /// The post-forward backswing (serial 2 scene: -17.961 residual, +12.390
    /// crossing, -16.938 backswing) must stay suppressed: 12.39 px inward is
    /// still inside the entry band, so the backswing would still reach the
    /// receiver parked next to its entry edge.
    #[tokio::test(flavor = "current_thread")]
    async fn the_leading_forward_motion_keeps_the_residual_filter_alive() {
        let fake = FakeConnection::new();
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");

        send_pointer(&mut task, &mut capture, 17.961, 0.0).await; // residual
        send_pointer(&mut task, &mut capture, -12.390, 0.0).await; // crossing
        send_pointer(&mut task, &mut capture, 16.938, 0.0).await; // backswing

        assert_eq!(
            sent_motions(&sent),
            vec![(-12.390, 0.0)],
            "the crossing motion is forwarded; both reverse residuals are suppressed"
        );
        let inward = task
            .outgoing
            .guard_mut()
            .armed()
            .map(|a| a.inward_px)
            .expect("filter still armed");
        assert!(
            (inward - 12.390).abs() < 1e-9,
            "the forwarded crossing motion must be integrated, got {inward}"
        );
        capture.terminate().await.expect("terminate");
    }

    // -----------------------------------------------------------------
    // Receiver-side incoming-capture take-back gate (the along=None storm)
    // -----------------------------------------------------------------

    /// Next `ICaptureEvent` surfaced by the task, or `None` if none arrives.
    async fn next_capture_event(rx: &mut Receiver<ICaptureEvent>) -> Option<ICaptureEvent> {
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .ok()
            .flatten()
    }

    /// Assert that no `ICaptureEvent` is surfaced within a short window.
    async fn no_capture_event(rx: &mut Receiver<ICaptureEvent>) -> bool {
        tokio::time::timeout(Duration::from_millis(20), rx.recv())
            .await
            .is_err()
    }

    /// While a remote peer drives this machine, a `Begin` on the incoming
    /// (`EnterOnly`) capture during the entry dwell is settling jitter: it must
    /// not surface `ICaptureEvent::CaptureBegin` (the service turns that into
    /// `request_handoff(addr, None)` - the `along=None` storm).
    #[tokio::test(flavor = "current_thread")]
    async fn an_incoming_begin_during_the_remote_entry_dwell_is_not_a_take_back() {
        let (mut task, mut events) = capture_task_with_events(
            vec![(7, Position::Right, CaptureType::EnterOnly)],
            Box::new(FakeConnection::new()),
        );
        task.update_remote_peer(Some(lan_mouse_ipc::Position::Right));
        assert!(
            task.remote_peer_since.is_some(),
            "the dwell must be anchored when the peer starts driving"
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        capture.create(7, Position::Right).await.expect("create");

        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");

        assert!(
            no_capture_event(&mut events).await,
            "a begin during the remote-entry dwell must not request a take-back"
        );
        assert!(
            !task.enter_only_take_back_sent,
            "a suppressed jitter begin must not consume the session's request"
        );
        capture.terminate().await.expect("terminate");
    }

    /// A deliberate local take-back after the dwell is still surfaced - exactly
    /// once per remote-driving session; the service retries the request.
    #[tokio::test(flavor = "current_thread")]
    async fn a_deliberate_take_back_after_the_dwell_is_reported_once() {
        let (mut task, mut events) = capture_task_with_events(
            vec![(7, Position::Right, CaptureType::EnterOnly)],
            Box::new(FakeConnection::new()),
        );
        task.update_remote_peer(Some(lan_mouse_ipc::Position::Right));
        task.remote_peer_since =
            Some(Instant::now() - REMOTE_ENTRY_DWELL - Duration::from_millis(1));
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        capture.create(7, Position::Right).await.expect("create");

        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        assert!(
            matches!(
                next_capture_event(&mut events).await,
                Some(ICaptureEvent::CaptureBegin(7, Some(along))) if along == 0.5
            ),
            "a deliberate take-back after the dwell must be reported with its crossing coordinate"
        );
        assert!(task.enter_only_take_back_sent);

        // Further begins in the same driving session are injected-pointer
        // jitter: the service already retries the request.
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        assert!(
            no_capture_event(&mut events).await,
            "one take-back request per remote-driving session is enough"
        );
        capture.terminate().await.expect("terminate");
    }

    /// R-27: a backend that reports a plain `Begin` (no crossing coordinate)
    /// still produces a take-back, without inventing a coordinate.
    #[tokio::test(flavor = "current_thread")]
    async fn a_take_back_without_a_crossing_coordinate_carries_none() {
        let (mut task, mut events) = capture_task_with_events(
            vec![(7, Position::Right, CaptureType::EnterOnly)],
            Box::new(FakeConnection::new()),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        capture.create(7, Position::Right).await.expect("create");

        task.update_remote_peer(Some(lan_mouse_ipc::Position::Right));
        task.remote_peer_since =
            Some(Instant::now() - REMOTE_ENTRY_DWELL - Duration::from_millis(1));
        task.handle_capture_event(&mut capture, (7, CaptureEvent::Begin))
            .await
            .expect("begin");
        assert!(matches!(
            next_capture_event(&mut events).await,
            Some(ICaptureEvent::CaptureBegin(7, None))
        ));
        capture.terminate().await.expect("terminate");
    }

    /// A new remote-driving session (the peer stopped and re-entered) re-arms
    /// the take-back gate, so a later deliberate local take-back works again.
    #[tokio::test(flavor = "current_thread")]
    async fn the_take_back_gate_rearms_for_a_new_remote_session() {
        let (mut task, mut events) = capture_task_with_events(
            vec![(7, Position::Right, CaptureType::EnterOnly)],
            Box::new(FakeConnection::new()),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        capture.create(7, Position::Right).await.expect("create");

        task.update_remote_peer(Some(lan_mouse_ipc::Position::Right));
        task.remote_peer_since =
            Some(Instant::now() - REMOTE_ENTRY_DWELL - Duration::from_millis(1));
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        assert!(matches!(
            next_capture_event(&mut events).await,
            Some(ICaptureEvent::CaptureBegin(7, _))
        ));

        task.update_remote_peer(None);
        assert!(!task.enter_only_take_back_sent, "the gate must reset");
        task.update_remote_peer(Some(lan_mouse_ipc::Position::Right));
        task.remote_peer_since =
            Some(Instant::now() - REMOTE_ENTRY_DWELL - Duration::from_millis(1));
        assert!(
            !task.enter_only_take_back_sent,
            "a new session starts unarmed"
        );
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        assert!(
            matches!(
                next_capture_event(&mut events).await,
                Some(ICaptureEvent::CaptureBegin(7, _))
            ),
            "the new session's take-back must be reported"
        );
        capture.terminate().await.expect("terminate");
    }

    /// Send one pointer motion for handle 7; the delta sign conventions are the
    /// source-side ones (`Position::Left` = peer on the left, forward = -dx).
    async fn send_pointer(task: &mut CaptureTask, capture: &mut InputCapture, dx: f64, dy: f64) {
        task.handle_capture_event(
            capture,
            (
                7,
                CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { time: 0, dx, dy })),
            ),
        )
        .await
        .expect("pointer motion");
    }

    /// Pointer motions actually forwarded to the peer, in send order.
    fn sent_motions(sent: &Rc<RefCell<Vec<ProtoEvent>>>) -> Vec<(f64, f64)> {
        sent.borrow()
            .iter()
            .filter_map(|event| match event {
                ProtoEvent::Input(Event::Pointer(PointerEvent::Motion { dx, dy, .. })) => {
                    Some((*dx, *dy))
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn legacy_peer_gets_plain_enter() {
        let fake = FakeConnection {
            supports_edge_coordinate: false,
            ..FakeConnection::new()
        };
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Left, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");
        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("begin");
        assert!(
            matches!(
                sent.borrow().first(),
                Some(ProtoEvent::Enter { serial: 1, .. })
            ),
            "legacy peer must get Enter: {:?}",
            sent.borrow()
        );
        capture.terminate().await.expect("terminate");
    }

    /// Regression: clicking Connect while the peer is unreachable installs
    /// capture barriers for the active client. Reaching the edge used to arm
    /// the grab and send `Enter` into a dead link, leaving the local pointer
    /// locked at the edge until the retry timeout (and fighting the compositor
    /// on release). A begin without an established transport must give the
    /// backend back immediately, before taking the grab.
    #[tokio::test(flavor = "current_thread")]
    async fn a_begin_without_a_connection_does_not_leave_the_pointer_grabbed() {
        let fake = FakeConnection {
            connected: false,
            ..FakeConnection::new()
        };
        let sent = fake.sent.clone();
        let mut task = capture_task_with_connection(
            vec![(7, Position::Top, CaptureType::Default)],
            Box::new(fake),
        );
        let mut capture = InputCapture::new(Some(input_capture::Backend::Dummy))
            .await
            .expect("dummy capture");

        task.handle_capture_event(&mut capture, (7, CaptureEvent::BeginAt(0.5)))
            .await
            .expect("a disconnected begin must release, not fail");

        assert!(
            task.outgoing.active().is_none(),
            "the capture must not stay armed for an unreachable peer"
        );
        assert!(
            matches!(task.outgoing.session(), Session::Idle),
            "state must be reset, not left as Sending/Waiting for a dead peer"
        );
        assert!(
            sent.borrow().is_empty(),
            "no Enter may be sent into a link that is not connected"
        );
        assert_eq!(task.outgoing.awaiting_ack(), None);

        capture.terminate().await.expect("terminate");
    }
}

#[cfg(test)]
mod lock_key_tests {
    use super::*;

    fn key(key: u32, state: u8) -> CaptureEvent {
        CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key,
            state,
        }))
    }

    /// The lock key injected for lock sync may be seen by the capture (Windows
    /// forwards injected keys while capturing); forwarding it would toggle the
    /// peer back. Only lock keys, and only inside the window, are dropped.
    #[test]
    fn only_lock_keys_inside_the_window_are_suppressed() {
        let now = Instant::now();
        let until = Some(now + Duration::from_millis(500));
        for lock in [
            crate::lock_sync::KEY_CAPSLOCK,
            crate::lock_sync::KEY_NUMLOCK,
        ] {
            assert!(is_suppressed_lock_key(&key(lock, 1), until, now));
            assert!(is_suppressed_lock_key(&key(lock, 0), until, now));
            assert!(
                !is_suppressed_lock_key(&key(lock, 1), until, now + Duration::from_secs(1)),
                "a user's lock key after the window is forwarded"
            );
            assert!(!is_suppressed_lock_key(&key(lock, 1), None, now));
        }
        // KEY_A and pointer input are never affected.
        assert!(!is_suppressed_lock_key(&key(30, 1), until, now));
        let motion = CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: 1.0,
            dy: 0.0,
        }));
        assert!(!is_suppressed_lock_key(&motion, until, now));
    }
}

/// How long after an `Enter` answered with a pointer push the capture that
/// begins counts as started by that push.
const PUSHED_ENTRY_WINDOW: Duration = Duration::from_secs(2);
/// How long motion is dropped after a pushed entry began: the push is still
/// in flight for a few events (it stops when the service hears the entry).
const PUSHED_MOTION_DROP: Duration = Duration::from_millis(150);

/// Mixed-build hand-off verification harnesses. They drive the private
/// `CaptureTask` directly, so they live under this module instead of
/// compiling a copy of it into an integration test.
#[cfg(test)]
mod qa_bidirectional;
#[cfg(test)]
mod qa_old_receiver_verify;
