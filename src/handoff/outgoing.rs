//! The source side of a hand-off: this PC's mouse crossed into a peer.
//!
//! - [`Outgoing`]: which peer this PC drives and the phase of that session;
//!   the only owner of the pieces below.
//! - [`EnterState`]: the `Enter`/`Ack` exchange (serial, retransmission,
//!   give-up).
//! - [`ResidualGuard`]: which pointer deltas right after the crossing are
//!   activation residual and must not reach the peer.
//!
//! Steps 1 and 2a of the plan in `docs/design/handoff-state-machine.md`: the
//! capture task asks and tells [`Outgoing`], and carries out the I/O.

use std::time::{Duration, Instant};

use input_capture::CaptureHandle;

/// Nominal reverse-distance bound reported by the hand-off trace, in logical
/// px.
///
/// Crossing a barrier is not instantaneous: the capture backend delivers the
/// compositor's pointer warp (back into the source screen) and the touchpad's
/// backswing before the motion that continues the crossing. On the receiver
/// those deltas point out of its entry edge, so forwarding them makes it hand
/// control straight back (enter/leave ping-pong). The observed activation
/// warps are not small: single deltas of ~63 px and backswing bursts totaling
/// ~35-50 px exist. Suppression is therefore decided by position and time
/// (see [`ResidualGuard`]), not by this budget: it only seeds the
/// `remaining_px` field carried by `capture.reverse_motion_dropped` (it
/// saturates at 0 and never ends the guard).
pub(crate) const HANDOFF_RESIDUAL_MAX_PX: f64 = 32.0;
/// The old fixed window after `Begin`, now trace telemetry only.
///
/// The receiver is most sensitive to an outward push right after it entered:
/// a release 0.2.18 receiver parks the cursor on the entry edge and hands
/// control back as soon as the tracked pointer is pushed ~3 px past it. This
/// window used to decide the guard together with [`HANDOFF_POSITION_GUARD`];
/// both start at `Begin` and this one is shorter, so it never changed the
/// decision. The trace still reports how much of it is left
/// (`window_remaining_us`).
pub(crate) const HANDOFF_REVERSE_GUARD: Duration = Duration::from_millis(60);
/// Logical-px band next to the entry edge where reverse motion is still
/// activation residual, not a deliberate hand-back.
///
/// The source integrates only the deltas it actually forwarded, so this is the
/// best estimate of how far the receiver cursor has moved inside its screen.
/// While the tracked displacement is below this band the receiver cursor is
/// still parked next to its entry edge, where the residual (compositor warp /
/// touchpad backswing) is indistinguishable from a return push and immediately
/// hands control back - so reverse deltas stay suppressed. Once the pointer has
/// moved clearly inward the band is cleared for the rest of the hand-off and
/// reverse motion is user intent again.
///
/// The band is wider than the largest observed *leading forward* delta
/// (12.39 px) so the post-forward backswing is still suppressed, and small
/// enough that a user working on the remote screen clears it immediately.
pub(crate) const HANDOFF_ENTRY_BAND_PX: f64 = 16.0;
/// Upper bound of the position-aware guard, measured from `Begin`.
///
/// The bound is a safety escape, not the decision: it keeps a user who wants to
/// hand control back immediately from being blocked by a held near-edge reverse
/// gesture. Trace evidence (2026-11-26, the user's desk and the QA corpus in
/// `src/qa/handoff_old_receiver.rs`): every activation residual arrived within
/// 7 ms of `Begin` (single warps of 9-83 px at 0.2 ms; bursts up to 34.9 px by
/// 7 ms). What the old 250 ms bound dropped after that were deliberate returns
/// (13-38 deltas, 91-473 px swallowed over 100-250 ms: the cursor "stuck" at
/// the border). 80 ms covers every residual of the corpus, including the
/// synthetic old-receiver sequence with reverse deltas at 40-50 ms, while a
/// deliberate return waits at most 80 ms.
pub(crate) const HANDOFF_POSITION_GUARD: Duration = Duration::from_millis(80);
/// Most reverse deltas dropped as the activation burst before the first
/// forward delta (the burst is at most two deltas in every trace and in the
/// desk simulator's GNOME personality).
pub(crate) const ACTIVATION_BURST_MAX_DELTAS: u8 = 3;

/// Who this PC's mouse drives, and how far that hand-off has come.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Session {
    /// The mouse is on this PC.
    #[default]
    Idle,
    /// `Enter` sent to a peer that acknowledges; input is buffered and the
    /// `Enter` retransmitted until its `Ack`.
    AwaitingAck(CaptureHandle),
    /// Input flows to the peer (acknowledged, or a legacy peer that never
    /// acknowledges).
    Driving(CaptureHandle),
}

impl Session {
    pub(crate) fn handle(self) -> Option<CaptureHandle> {
        match self {
            Session::Idle => None,
            Session::AwaitingAck(handle) | Session::Driving(handle) => Some(handle),
        }
    }
}

/// The source side of the hand-off, owned by the capture task. Every change
/// to who is driven goes through [`Outgoing::begin`], [`Outgoing::ack`],
/// [`Outgoing::abort`] or [`Outgoing::end`], so the session, the `Enter`
/// exchange and the residual guard always change together.
#[derive(Debug, Default)]
pub(crate) struct Outgoing {
    session: Session,
    enter: EnterState,
    /// Normalised crossing coordinate along the entry edge (`BeginAt`);
    /// reused by retransmitted and repair `EnterAt` events.
    along: Option<f32>,
    /// Last time an unacknowledged `Enter` was paired with input.
    last_pair: Option<Instant>,
    guard: ResidualGuard,
}

impl Outgoing {
    #[cfg(test)]
    pub(crate) fn session(&self) -> Session {
        self.session
    }

    /// The peer this PC's mouse drives, acknowledged or not.
    pub(crate) fn active(&self) -> Option<CaptureHandle> {
        self.session.handle()
    }

    pub(crate) fn is_active(&self, handle: CaptureHandle) -> bool {
        self.active() == Some(handle)
    }

    /// Not yet driving (idle counts too): a repair `Enter` may still help.
    pub(crate) fn before_ack(&self) -> bool {
        !matches!(self.session, Session::Driving(_))
    }

    pub(crate) fn serial(&self) -> u32 {
        self.enter.serial()
    }

    pub(crate) fn awaiting_ack(&self) -> Option<u32> {
        self.enter.awaiting_ack()
    }

    pub(crate) fn along(&self) -> Option<f32> {
        self.along
    }

    pub(crate) fn guard(&self) -> &ResidualGuard {
        &self.guard
    }

    pub(crate) fn guard_mut(&mut self) -> &mut ResidualGuard {
        &mut self.guard
    }

    /// The mouse crossed into `handle` at `now`. A peer that acknowledges
    /// gets a fresh `Enter` serial and is driven once it acks; a legacy peer
    /// is driven at once (fire-and-forget `Enter`). A receiver with
    /// `ENTRY_GUARDED` gets the shape-based residual guard.
    pub(crate) fn begin(
        &mut self,
        handle: CaptureHandle,
        along: Option<f32>,
        now: Instant,
        peer_acks: bool,
        entry_guarded: bool,
    ) {
        self.along = along;
        self.guard.arm(now, entry_guarded);
        if peer_acks {
            self.enter.begin(now, ENTER_TIMEOUT);
            self.last_pair = None;
            self.session = Session::AwaitingAck(handle);
        } else {
            self.enter.reset();
            self.session = Session::Driving(handle);
        }
    }

    /// The peer acknowledged `serial`: driving from now on. `false` for a
    /// stale or unexpected serial.
    pub(crate) fn ack(&mut self, serial: u32) -> bool {
        if !self.enter.ack(serial) {
            return false;
        }
        if let Session::AwaitingAck(handle) = self.session {
            self.session = Session::Driving(handle);
        }
        true
    }

    /// A crossing that could not be taken (no connection): nothing is driven.
    /// The residual guard is left as it was.
    pub(crate) fn abort(&mut self) {
        self.session = Session::Idle;
        self.enter.reset();
    }

    /// The hand-off is over (released, returned, given up): the mouse is on
    /// this PC again and a later hand-off starts from a clean estimate.
    /// Returns the peer that was driven.
    pub(crate) fn end(&mut self) -> Option<CaptureHandle> {
        let ended = self.active();
        self.session = Session::Idle;
        self.enter.reset();
        self.guard.clear();
        ended
    }

    /// Retransmission timer of the unacknowledged `Enter`.
    pub(crate) fn tick(&mut self, now: Instant, retry_interval: Duration) -> EnterTick {
        self.enter.tick(now, retry_interval)
    }

    /// Whether input for `handle` should carry a repair copy of the still
    /// unacknowledged `Enter` (at most one per `throttle`).
    pub(crate) fn pair_due(&self, handle: CaptureHandle, now: Instant, throttle: Duration) -> bool {
        self.session == Session::AwaitingAck(handle)
            && self.enter.awaiting_ack().is_some()
            && self
                .last_pair
                .is_none_or(|last| now.saturating_duration_since(last) >= throttle)
    }

    pub(crate) fn paired(&mut self, now: Instant) {
        self.last_pair = Some(now);
    }

    #[cfg(test)]
    pub(crate) fn last_pair(&self) -> Option<Instant> {
        self.last_pair
    }

    /// Tests: put the session in a given state without a capture backend.
    #[cfg(test)]
    pub(crate) fn set_for_test(&mut self, session: Session, along: Option<f32>, now: Instant) {
        self.session = session;
        self.along = along;
        if matches!(session, Session::AwaitingAck(_)) {
            self.enter.begin(now, ENTER_TIMEOUT);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_last_pair_for_test(&mut self, at: Option<Instant>) {
        self.last_pair = at;
    }
}

/// Give up on a peer that never acknowledges `Enter` and release the grab.
pub(crate) const ENTER_TIMEOUT: Duration = Duration::from_secs(2);

/// Handoff state for the `Enter`/`Ack` exchange.
///
/// The capturing side picks a new serial for every capture session and
/// retransmits `Enter` until the peer echoes the serial back in `Ack`.
#[derive(Debug, Default)]
pub(crate) struct EnterState {
    serial: u32,
    awaiting_ack: Option<u32>,
    deadline: Option<Instant>,
    last_sent: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnterTick {
    /// No `Enter` in flight, or the retry interval has not elapsed yet.
    Idle,
    /// An `Enter` is in flight and due for retransmission.
    Retransmit,
    /// The peer never acknowledged in time.
    GiveUp,
}

impl EnterState {
    /// Start a new capture session with a fresh serial.
    pub(crate) fn begin(&mut self, now: Instant, timeout: Duration) {
        self.serial = self.serial.wrapping_add(1);
        self.awaiting_ack = Some(self.serial);
        self.deadline = Some(now + timeout);
        self.last_sent = Some(now);
    }

    pub(crate) fn serial(&self) -> u32 {
        self.serial
    }

    pub(crate) fn awaiting_ack(&self) -> Option<u32> {
        self.awaiting_ack
    }

    /// Mark the session as acknowledged if `serial` is the one in flight.
    pub(crate) fn ack(&mut self, serial: u32) -> bool {
        if self.awaiting_ack == Some(serial) {
            self.awaiting_ack = None;
            self.deadline = None;
            self.last_sent = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn tick(&mut self, now: Instant, retry_interval: Duration) -> EnterTick {
        if self.awaiting_ack.is_none() {
            return EnterTick::Idle;
        }
        match self.deadline {
            Some(deadline) if now >= deadline => EnterTick::GiveUp,
            _ => {
                let due = self
                    .last_sent
                    .is_none_or(|last| now.saturating_duration_since(last) >= retry_interval);
                if due {
                    self.last_sent = Some(now);
                    EnterTick::Retransmit
                } else {
                    EnterTick::Idle
                }
            }
        }
    }

    pub(crate) fn reset(&mut self) {
        self.awaiting_ack = None;
        self.deadline = None;
        self.last_sent = None;
    }
}

/// The activation residual recognised by its shape instead of a clock, used
/// when the receiver advertises `ENTRY_GUARDED` (it decides returns by
/// position alone, with no settling time of its own).
///
/// Every observed residual has the same structure: a reverse burst produced
/// by the activation itself, before any forward motion (compositor warp), and
/// a single reverse backswing right after the first forward delta (touchpad /
/// pointer recoil). Counting *events* makes the guard independent of the
/// mouse report rate - at 125 Hz the backswing arrives 8 ms after the forward
/// delta, at 1000 Hz after 1 ms - and nothing waits on time: a deliberate
/// quick return loses at most that one backswing-sized delta.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResidualShape {
    /// A forward delta has been forwarded since `Begin`.
    forwarded: bool,
    /// Reverse deltas dropped as the activation burst.
    burst_dropped: u8,
    /// The post-forward backswing was dropped.
    backswing_dropped: bool,
}

impl ResidualShape {
    /// Whether the next reverse delta still fits the residual shape.
    fn drops_reverse(&self) -> bool {
        if self.forwarded {
            !self.backswing_dropped
        } else {
            self.burst_dropped < ACTIVATION_BURST_MAX_DELTAS
        }
    }

    fn on_dropped_reverse(&mut self) {
        if self.forwarded {
            self.backswing_dropped = true;
        } else {
            self.burst_dropped += 1;
        }
    }

    fn on_forward(&mut self) {
        self.forwarded = true;
    }

    /// The whole residual shape has passed: reverse motion is user intent.
    fn settled(&self) -> bool {
        !self.drops_reverse()
    }
}

/// Filters the activation residual right after this PC's mouse crossed into
/// a peer.
///
/// Right after `Begin` the capture backend delivers the compositor's pointer
/// warp and the touchpad's backswing, both pointing back into the source
/// screen. On the receiver they are an outward push at its entry edge and
/// hand control straight back (the enter/leave ping-pong).
///
/// The decision is position-aware: the guard integrates the deltas actually
/// forwarded into [`Armed::inward_px`], the estimated inward displacement of
/// the receiver cursor from its entry edge. While that is below
/// [`HANDOFF_ENTRY_BAND_PX`] and the guard is still running, reverse deltas
/// are dropped; once the pointer has clearly moved inside, reverse motion is
/// the user's deliberate hand-back and passes at once. The guard runs until
/// [`HANDOFF_POSITION_GUARD`] (a receiver of an older build) or until the
/// [`ResidualShape`] has passed (a receiver with `ENTRY_GUARDED`), so a held
/// reverse gesture is delayed, never lost. Forward deltas are never delayed
/// or dropped: they carry the receiver cursor inward.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ResidualGuard {
    armed: Option<Armed>,
}

/// A running [`ResidualGuard`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Armed {
    /// Tracked inward displacement of the receiver cursor, logical px.
    pub(crate) inward_px: f64,
    /// Ends the time-bounded guard of a receiver without `ENTRY_GUARDED`.
    pub(crate) leading_until: Instant,
    /// The shape-based guard of a receiver with `ENTRY_GUARDED`, which has no
    /// time bound.
    pub(crate) shape: Option<ResidualShape>,
    /// When the hand-off began.
    pub(crate) began: Instant,
    /// Telemetry: [`HANDOFF_RESIDUAL_MAX_PX`] minus what was dropped,
    /// saturating at 0.
    pub(crate) remaining_px: f64,
    /// Telemetry: the end of the old fixed window ([`HANDOFF_REVERSE_GUARD`]).
    pub(crate) window_until: Instant,
}

/// What to do with one capture event while a hand-off is settling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Verdict {
    Forward,
    /// A reverse delta dropped as activation residual; the fields are for
    /// the trace.
    Drop(DroppedReverse),
}

/// Trace data of a dropped reverse delta.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DroppedReverse {
    pub(crate) remaining_px: f64,
    pub(crate) inward_px: f64,
    pub(crate) elapsed: Duration,
    pub(crate) guard_remaining: Duration,
    pub(crate) window_remaining: Duration,
}

impl ResidualGuard {
    /// Start guarding a hand-off that began at `now`. A receiver with
    /// `ENTRY_GUARDED` gets the shape-based guard and no time bound.
    pub(crate) fn arm(&mut self, now: Instant, entry_guarded_receiver: bool) {
        let (window, leading) = if entry_guarded_receiver {
            (Duration::ZERO, Duration::ZERO)
        } else {
            (HANDOFF_REVERSE_GUARD, HANDOFF_POSITION_GUARD)
        };
        self.armed = Some(Armed {
            inward_px: 0.0,
            leading_until: now + leading,
            shape: entry_guarded_receiver.then(ResidualShape::default),
            began: now,
            remaining_px: HANDOFF_RESIDUAL_MAX_PX,
            window_until: now + window,
        });
    }

    /// The hand-off is over: a later one starts from a clean estimate.
    pub(crate) fn clear(&mut self) {
        self.armed = None;
    }

    pub(crate) fn armed(&self) -> Option<&Armed> {
        self.armed.as_ref()
    }

    /// Decide on one capture event of the active hand-off. `outward_px` is
    /// the motion component pointing out of the receiver's entry edge
    /// (positive: back into this screen, negative: inward) for a pointer
    /// motion, `None` for any other event. Any event may end a guard whose
    /// pointer is clearly inward or whose bound has passed.
    pub(crate) fn on_event(&mut self, now: Instant, outward_px: Option<f64>) -> Verdict {
        let Some(armed) = self.armed.as_mut() else {
            return Verdict::Forward;
        };
        let near_edge = armed.inward_px < HANDOFF_ENTRY_BAND_PX;
        let guarding = match armed.shape {
            Some(shape) => !shape.settled(),
            None => now < armed.leading_until,
        };
        if !(near_edge && guarding) {
            // settled: reverse motion passes from now on
            self.armed = None;
            return Verdict::Forward;
        }
        let Some(outward_px) = outward_px else {
            return Verdict::Forward;
        };
        if outward_px > 0.0 && armed.shape.is_none_or(|shape| shape.drops_reverse()) {
            if let Some(shape) = armed.shape.as_mut() {
                shape.on_dropped_reverse();
            }
            armed.remaining_px = (armed.remaining_px - outward_px).max(0.0);
            return Verdict::Drop(DroppedReverse {
                remaining_px: armed.remaining_px,
                inward_px: armed.inward_px,
                elapsed: now.saturating_duration_since(armed.began),
                guard_remaining: armed.leading_until.saturating_duration_since(now),
                window_remaining: armed.window_until.saturating_duration_since(now),
            });
        }
        if outward_px < 0.0 {
            if let Some(shape) = armed.shape.as_mut() {
                shape.on_forward();
            }
        }
        // lateral motion does not change the distance from the edge
        armed.inward_px += (-outward_px).max(0.0);
        Verdict::Forward
    }

    /// Tests: end the telemetry window only; the decision is unchanged.
    #[cfg(test)]
    pub(crate) fn end_window(&mut self, at: Instant) {
        if let Some(armed) = self.armed.as_mut() {
            armed.window_until = at;
        }
    }

    /// Tests: keep the time bound (and the telemetry window) open until
    /// `until` instead of racing the real 80 ms.
    #[cfg(test)]
    pub(crate) fn hold_until(&mut self, until: Instant) {
        if let Some(armed) = self.armed.as_mut() {
            armed.leading_until = until;
            armed.window_until = until;
        }
    }
}

#[cfg(test)]
mod enter_state_tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_millis(100);
    const RETRY: Duration = Duration::from_millis(35);

    #[test]
    fn begin_increments_the_serial() {
        let mut state = EnterState::default();
        let now = Instant::now();
        assert_eq!(state.serial(), 0);
        assert_eq!(state.tick(now, RETRY), EnterTick::Idle);

        state.begin(now, TIMEOUT);
        assert_eq!(state.serial(), 1);
        assert_eq!(state.awaiting_ack(), Some(1));
        assert_eq!(state.tick(now, RETRY), EnterTick::Idle);
        assert_eq!(state.tick(now + RETRY, RETRY), EnterTick::Retransmit);

        state.begin(now, TIMEOUT);
        assert_eq!(state.serial(), 2);
        assert_eq!(state.awaiting_ack(), Some(2));
    }

    #[test]
    fn serial_wraps_around() {
        let mut state = EnterState {
            serial: u32::MAX,
            ..Default::default()
        };
        state.begin(Instant::now(), TIMEOUT);
        assert_eq!(state.serial(), 0);
    }

    #[test]
    fn ack_matches_only_the_in_flight_serial() {
        let mut state = EnterState::default();
        let now = Instant::now();
        state.begin(now, TIMEOUT);

        assert!(!state.ack(0), "stale serial must be ignored");
        assert_eq!(state.awaiting_ack(), Some(1));
        assert!(state.ack(1));
        assert_eq!(state.awaiting_ack(), None);
        assert_eq!(state.tick(now + RETRY, RETRY), EnterTick::Idle);
    }

    #[test]
    fn tick_retransmits_after_interval_until_the_deadline_then_gives_up() {
        let mut state = EnterState::default();
        let now = Instant::now();
        state.begin(now, TIMEOUT);

        assert_eq!(
            state.tick(now + Duration::from_millis(10), RETRY),
            EnterTick::Idle
        );
        assert_eq!(
            state.tick(now + RETRY, RETRY),
            EnterTick::Retransmit,
            "due once retry interval elapsed"
        );
        assert_eq!(
            state.tick(now + RETRY + Duration::from_millis(10), RETRY),
            EnterTick::Idle,
            "not due again before another retry interval"
        );
        assert_eq!(
            state.tick(now + TIMEOUT, RETRY),
            EnterTick::GiveUp,
            "deadline is inclusive"
        );
        assert_eq!(state.tick(now + TIMEOUT * 2, RETRY), EnterTick::GiveUp);
    }

    #[test]
    fn reset_clears_the_pending_handoff() {
        let mut state = EnterState::default();
        let now = Instant::now();
        state.begin(now, TIMEOUT);
        state.reset();
        assert_eq!(state.awaiting_ack(), None);
        assert_eq!(state.tick(now + TIMEOUT * 2, RETRY), EnterTick::Idle);
        assert!(!state.ack(1), "a reset handoff cannot be acknowledged");
        assert_eq!(state.serial(), 1, "the serial is not reused");
    }

    #[test]
    fn a_new_session_after_reset_uses_the_next_serial() {
        let mut state = EnterState::default();
        let now = Instant::now();
        state.begin(now, TIMEOUT);
        state.reset();
        state.begin(now, TIMEOUT);
        assert_eq!(state.serial(), 2);
        assert_eq!(state.awaiting_ack(), Some(2));
    }
}

/// The guard alone, with injected time: no capture task, backend or runtime.
#[cfg(test)]
mod residual_guard_tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn dropped(verdict: Verdict) -> bool {
        matches!(verdict, Verdict::Drop(_))
    }

    #[test]
    fn an_unarmed_guard_forwards_everything() {
        let mut guard = ResidualGuard::default();
        assert_eq!(guard.on_event(Instant::now(), Some(50.0)), Verdict::Forward);
    }

    #[test]
    fn reverse_residual_near_the_edge_is_dropped_forward_motion_never_is() {
        let t0 = Instant::now();
        let mut guard = ResidualGuard::default();
        guard.arm(t0, false);
        for (ms, px) in [(0, 63.0), (1, 5.0), (2, 7.0)] {
            assert!(dropped(guard.on_event(t0 + MS * ms, Some(px))), "{px}");
        }
        assert_eq!(guard.armed().unwrap().remaining_px, 0.0, "saturates at 0");
        assert_eq!(guard.on_event(t0 + MS * 3, Some(-3.0)), Verdict::Forward);
        // the backswing after the first forward delta: still at the edge
        assert!(dropped(guard.on_event(t0 + MS * 4, Some(4.0))));
        assert_eq!(guard.armed().unwrap().inward_px, 3.0);
    }

    #[test]
    fn the_guard_ends_once_the_pointer_is_clearly_inward() {
        let t0 = Instant::now();
        let mut guard = ResidualGuard::default();
        guard.arm(t0, false);
        assert_eq!(
            guard.on_event(t0 + MS, Some(-HANDOFF_ENTRY_BAND_PX)),
            Verdict::Forward
        );
        // the next event of any kind sees it settled
        assert_eq!(guard.on_event(t0 + MS * 2, Some(5.0)), Verdict::Forward);
        assert!(guard.armed().is_none());
    }

    #[test]
    fn an_old_receiver_guard_is_bounded_in_time() {
        let t0 = Instant::now();
        let mut guard = ResidualGuard::default();
        guard.arm(t0, false);
        let last_ms = (HANDOFF_POSITION_GUARD - MS).as_millis() as u32;
        assert!(dropped(guard.on_event(t0 + MS * last_ms, Some(5.0))));
        assert_eq!(
            guard.on_event(t0 + HANDOFF_POSITION_GUARD, Some(5.0)),
            Verdict::Forward,
            "a held reverse gesture passes once the bound is over"
        );
        assert!(guard.armed().is_none());
    }

    #[test]
    fn dropped_deltas_do_not_extend_the_guard() {
        let t0 = Instant::now();
        let mut guard = ResidualGuard::default();
        guard.arm(t0, false);
        let before = *guard.armed().unwrap();
        for ms in 0..10 {
            guard.on_event(t0 + MS * ms, Some(2.0));
        }
        let after = guard.armed().unwrap();
        assert_eq!(after.leading_until, before.leading_until);
        assert_eq!(after.window_until, before.window_until);
    }

    #[test]
    fn a_guarded_receiver_drops_only_the_burst_and_one_backswing_whatever_the_time() {
        let t0 = Instant::now();
        let late = t0 + Duration::from_secs(5);
        let mut guard = ResidualGuard::default();
        guard.arm(t0, true);
        // the burst seen in every trace: two deltas
        for _ in 0..2 {
            assert!(dropped(guard.on_event(late, Some(3.0))));
        }
        assert_eq!(guard.on_event(late, Some(-2.0)), Verdict::Forward);
        assert!(dropped(guard.on_event(late, Some(3.0))), "the backswing");
        assert_eq!(
            guard.on_event(late, Some(3.0)),
            Verdict::Forward,
            "a second reverse delta is the user's return"
        );
        assert!(guard.armed().is_none());
    }

    #[test]
    fn a_guarded_receiver_settles_after_a_too_long_burst() {
        let t0 = Instant::now();
        let mut guard = ResidualGuard::default();
        guard.arm(t0, true);
        let verdicts: Vec<bool> = (0..ACTIVATION_BURST_MAX_DELTAS + 2)
            .map(|_| dropped(guard.on_event(t0, Some(3.0))))
            .collect();
        let dropped_count = verdicts.iter().filter(|d| **d).count();
        assert_eq!(dropped_count, usize::from(ACTIVATION_BURST_MAX_DELTAS));
        assert!(verdicts.iter().rev().take(2).all(|d| !d));
    }

    #[test]
    fn non_motion_events_pass_and_may_end_a_settled_guard() {
        let t0 = Instant::now();
        let mut guard = ResidualGuard::default();
        guard.arm(t0, false);
        assert_eq!(guard.on_event(t0 + MS, None), Verdict::Forward);
        assert!(guard.armed().is_some(), "still guarding");
        assert_eq!(
            guard.on_event(t0 + HANDOFF_POSITION_GUARD, None),
            Verdict::Forward
        );
        assert!(guard.armed().is_none(), "a key after the bound ends it");
    }

    #[test]
    fn the_drop_trace_reports_progress() {
        let t0 = Instant::now();
        let mut guard = ResidualGuard::default();
        guard.arm(t0, false);
        let Verdict::Drop(trace) = guard.on_event(t0 + MS * 10, Some(4.0)) else {
            panic!("dropped");
        };
        assert_eq!(trace.remaining_px, HANDOFF_RESIDUAL_MAX_PX - 4.0);
        assert_eq!(trace.elapsed, MS * 10);
        assert_eq!(trace.guard_remaining, HANDOFF_POSITION_GUARD - MS * 10);
        assert_eq!(trace.window_remaining, HANDOFF_REVERSE_GUARD - MS * 10);
    }

    #[test]
    fn the_reverse_guard_stays_short_and_small() {
        // Runtime checks (not const-eval) keep clippy quiet.
        assert_eq!(HANDOFF_REVERSE_GUARD.as_millis(), 60);
        // The activation burst is at most two deltas in every trace.
        assert!(
            (2..=4).contains(&ACTIVATION_BURST_MAX_DELTAS),
            "the activation burst bound must stay a few deltas"
        );
        let budget = HANDOFF_RESIDUAL_MAX_PX;
        assert!(
            budget.is_finite() && budget > 0.0 && budget <= 32.0,
            "the reported reverse residual must stay small: {budget} px"
        );
        let band = HANDOFF_ENTRY_BAND_PX;
        assert!(
            band.is_finite() && (8.0..=24.0).contains(&band),
            "the position-aware entry band must stay a few logical px: {band} px"
        );
        // Wider than the largest observed leading forward delta (12.39 px) so
        // the post-forward backswing is still suppressed.
        assert!(
            band > 12.39,
            "the band must cover the leading forward delta"
        );
        let position_guard = HANDOFF_POSITION_GUARD;
        assert!(
            position_guard > HANDOFF_REVERSE_GUARD && position_guard.as_millis() <= 300,
            "the bounded position guard must stay short: {position_guard:?}"
        );
    }
}

/// The session alone: who is driven, through begin, ack, abort and end.
#[cfg(test)]
mod outgoing_tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_peer_that_acknowledges_is_driven_only_after_its_ack() {
        let t0 = Instant::now();
        let mut out = Outgoing::default();
        assert_eq!(out.active(), None);
        out.begin(7, Some(0.5), t0, true, false);
        assert_eq!(out.session(), Session::AwaitingAck(7));
        assert!(out.before_ack());
        assert_eq!(out.along(), Some(0.5));
        assert!(out.guard().armed().is_some());
        let serial = out.awaiting_ack().expect("an Enter in flight");
        assert!(!out.ack(serial.wrapping_add(1)), "a stale serial");
        assert_eq!(out.session(), Session::AwaitingAck(7));
        assert!(out.ack(serial));
        assert_eq!(out.session(), Session::Driving(7));
        assert!(!out.before_ack());
        assert_eq!(out.awaiting_ack(), None);
    }

    #[test]
    fn a_legacy_peer_is_driven_at_once_without_an_enter_in_flight() {
        let mut out = Outgoing::default();
        out.begin(3, None, Instant::now(), false, false);
        assert_eq!(out.session(), Session::Driving(3));
        assert_eq!(out.awaiting_ack(), None);
        assert_eq!(out.tick(Instant::now() + MS * 5000, MS), EnterTick::Idle);
    }

    #[test]
    fn crossing_into_another_peer_replaces_the_session_with_a_new_serial() {
        let t0 = Instant::now();
        let mut out = Outgoing::default();
        out.begin(1, None, t0, true, false);
        let first = out.serial();
        out.begin(2, None, t0 + MS, true, false);
        assert_eq!(out.session(), Session::AwaitingAck(2));
        assert_eq!(out.serial(), first.wrapping_add(1));
        assert!(!out.ack(first), "the first peer's serial is stale now");
    }

    #[test]
    fn end_returns_the_driven_peer_and_clears_everything() {
        let t0 = Instant::now();
        let mut out = Outgoing::default();
        out.begin(7, None, t0, true, false);
        assert_eq!(out.end(), Some(7));
        assert_eq!(out.session(), Session::Idle);
        assert_eq!(out.awaiting_ack(), None);
        assert!(out.guard().armed().is_none());
        assert_eq!(out.end(), None, "ending twice ends nothing");
    }

    #[test]
    fn abort_drops_the_session_but_keeps_the_guard() {
        let mut out = Outgoing::default();
        out.begin(7, None, Instant::now(), true, false);
        out.abort();
        assert_eq!(out.active(), None);
        assert_eq!(out.awaiting_ack(), None);
        assert!(out.guard().armed().is_some());
    }

    #[test]
    fn the_enter_gives_up_after_the_timeout() {
        let t0 = Instant::now();
        let mut out = Outgoing::default();
        out.begin(7, None, t0, true, false);
        assert_eq!(out.tick(t0 + MS * 35, MS * 35), EnterTick::Retransmit);
        assert_eq!(out.tick(t0 + ENTER_TIMEOUT, MS * 35), EnterTick::GiveUp);
    }

    #[test]
    fn a_repair_enter_is_due_once_per_throttle_and_only_before_the_ack() {
        let t0 = Instant::now();
        let throttle = MS * 5;
        let mut out = Outgoing::default();
        out.begin(7, None, t0, true, false);
        assert!(out.pair_due(7, t0, throttle));
        assert!(!out.pair_due(8, t0, throttle), "only the driven peer");
        out.paired(t0);
        assert!(!out.pair_due(7, t0 + MS, throttle));
        assert!(out.pair_due(7, t0 + throttle, throttle));
        let serial = out.awaiting_ack().unwrap();
        out.ack(serial);
        assert!(!out.pair_due(7, t0 + throttle * 10, throttle));
    }
}
