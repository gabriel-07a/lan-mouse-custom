//! Latency measurement for a peer link.
//!
//! Three independent measurements answer "where does the delay come from":
//!
//! - [`ProbeTracker`]: round-trip time of individual probe datagrams
//!   (`LatencyProbe`/`LatencyReply`), giving percentiles and loss for the
//!   network path itself;
//! - a send [`CadenceMeter`]: the interval between consecutive motion
//!   datagrams leaving this machine while the pointer is moving;
//! - a receive [`CadenceMeter`]: the interval between consecutive motion
//!   events arriving from the peer.
//!
//! A send cadence that is already irregular points at the sender (timers,
//! scheduling); a regular send cadence with an irregular receive cadence on the
//! other machine points at the network.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Samples kept per measurement. At four probes per second this is one minute
/// of round-trip history; for motion cadence it is the last few seconds of
/// movement.
const WINDOW_SAMPLES: usize = 240;

/// A gap longer than this between two motion events is a pause of the hand,
/// not a delayed packet, and is not a cadence sample.
const MOVING_GAP_MAX: Duration = Duration::from_millis(100);

/// How long a probe may stay unanswered before it counts as lost.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// How often a probe is sent on an established link.
pub(crate) const PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// How often the event loop is sampled for scheduling delay.
const LOOP_LAG_TICK: Duration = Duration::from_millis(10);

/// A wake-up later than this is reported: it is the latency budget of one
/// motion event, so anything above it is a visible stutter.
const LOOP_LAG_WARN: Duration = Duration::from_millis(10);

/// A late wake-up this long is written to the connection log.
const LOOP_STALL_LOG: Duration = Duration::from_millis(50);
/// ... at most this many per reporting interval.
const LOOP_STALLS_LOGGED_PER_REPORT: u32 = 30;

/// At most one report per this interval, so a busy period cannot flood the log.
const LOOP_LAG_REPORT_EVERY: Duration = Duration::from_secs(10);

/// While a peer is connected, an extra probe goes out this often between the
/// measured ones. Its answer comes back too, so both PCs' Wi-Fi radios keep
/// traffic flowing and never sit in a power-save doze when motion starts
/// (a doze adds up to a beacon interval, ~100 ms, to the first packets).
/// About 40 small datagrams a second each way, ~3 KB/s.
pub(crate) const KEEP_AWAKE_INTERVAL: Duration = Duration::from_millis(25);

/// Sequence numbers of the extra probes have this bit set and are never
/// registered, so their answers do not enter the statistics.
pub(crate) const KEEP_AWAKE_SEQ: u32 = 1 << 31;

static KEEP_AWAKE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Turn the keep-awake traffic on or off (setting `keep_wifi_awake`).
pub(crate) fn set_keep_awake(on: bool) {
    KEEP_AWAKE.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn keep_awake() -> bool {
    KEEP_AWAKE.load(std::sync::atomic::Ordering::Relaxed)
}

/// A probe round trip this slow is written to the connection log
/// (`rtt.spike`): above ~10 ms the cursor on the other PC feels behind.
pub(crate) const RTT_SPIKE: Duration = Duration::from_millis(15);

/// Lets at most [`SpikeLimiter::PER_WINDOW`] spikes per window through, so a
/// bad Wi-Fi minute (4 probes per second) cannot flood the log.
#[derive(Debug, Default)]
pub(crate) struct SpikeLimiter {
    window_start: Option<Instant>,
    count: u32,
}

impl SpikeLimiter {
    const WINDOW: Duration = Duration::from_secs(10);
    const PER_WINDOW: u32 = 20;

    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        match self.window_start {
            Some(start) if now.saturating_duration_since(start) < Self::WINDOW => {}
            _ => {
                self.window_start = Some(now);
                self.count = 0;
            }
        }
        self.count += 1;
        self.count <= Self::PER_WINDOW
    }
}

/// Late wake-ups of the event loop over one reporting interval.
#[derive(Debug, Default)]
pub(crate) struct LoopLag {
    late: u32,
    worst: Duration,
}

impl LoopLag {
    /// Record one wake-up that was `lag` behind schedule.
    pub(crate) fn record(&mut self, lag: Duration) {
        if lag >= LOOP_LAG_WARN {
            self.late += 1;
            self.worst = self.worst.max(lag);
        }
    }

    /// Take the `(late wake-ups, worst delay)` of the interval, if any.
    pub(crate) fn take(&mut self) -> Option<(u32, Duration)> {
        let report = (self.late > 0).then_some((self.late, self.worst));
        *self = Self::default();
        report
    }
}

/// Watch how late the service's event loop wakes up.
///
/// Input, network, clipboard and IPC share one thread. Anything that holds it
/// (a large clipboard payload, synchronous file I/O) delays every motion event
/// behind it, and that delay is invisible in the network measurements. This
/// task only measures and logs; it never yields more than a timer tick.
pub(crate) async fn watch_loop_lag() {
    let mut lag = LoopLag::default();
    let mut last_report = Instant::now();
    let mut logged_stalls = 0u32;
    loop {
        let scheduled = Instant::now() + LOOP_LAG_TICK;
        tokio::time::sleep_until(scheduled.into()).await;
        let now = Instant::now();
        let late = now.saturating_duration_since(scheduled);
        lag.record(late);
        // A stall long enough to be felt goes into the connection log with
        // its time, to line it up with the hand-off that stuttered.
        if late >= LOOP_STALL_LOG && logged_stalls < LOOP_STALLS_LOGGED_PER_REPORT {
            logged_stalls += 1;
            crate::conn_log::record(
                "loop.stall",
                serde_json::json!({ "late_ms": late.as_millis() as u64 }),
            );
        }
        if now.saturating_duration_since(last_report) >= LOOP_LAG_REPORT_EVERY {
            last_report = now;
            logged_stalls = 0;
            if let Some((late, worst)) = lag.take() {
                log::warn!(
                    "event loop stalled {late} time(s) in the last {} s, worst {:.1} ms: \
                     input was delayed by other work on the service thread",
                    LOOP_LAG_REPORT_EVERY.as_secs(),
                    worst.as_secs_f64() * 1000.0
                );
            }
        }
    }
}

/// Fixed-size window of the most recent samples, in microseconds.
#[derive(Debug, Default)]
pub(crate) struct SampleWindow {
    samples: VecDeque<u32>,
}

impl SampleWindow {
    pub(crate) fn push(&mut self, micros: u32) {
        if self.samples.len() == WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(micros);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.samples.len()
    }

    /// Nearest-rank percentile (`p` in 0.0..=1.0) of the window, or `None`
    /// while it is empty.
    pub(crate) fn percentile(&self, p: f64) -> Option<u32> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<u32> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        let rank = (p.clamp(0.0, 1.0) * sorted.len() as f64).ceil() as usize;
        Some(sorted[rank.clamp(1, sorted.len()) - 1])
    }
}

fn micros(duration: Duration) -> u32 {
    duration.as_micros().min(u128::from(u32::MAX)) as u32
}

/// Interval between consecutive motion events while the pointer is moving.
#[derive(Debug, Default)]
pub(crate) struct CadenceMeter {
    last: Option<Instant>,
    window: SampleWindow,
}

impl CadenceMeter {
    /// Record one motion event observed at `now`.
    pub(crate) fn record(&mut self, now: Instant) {
        if let Some(last) = self.last {
            let gap = now.saturating_duration_since(last);
            if gap <= MOVING_GAP_MAX {
                self.window.push(micros(gap));
            }
        }
        self.last = Some(now);
    }

    pub(crate) fn window(&self) -> &SampleWindow {
        &self.window
    }
}

/// Round-trip probes of one transport.
#[derive(Debug, Default)]
pub(crate) struct ProbeTracker {
    next_seq: u32,
    /// probes sent and not yet answered or expired, oldest first
    outstanding: VecDeque<(u32, Instant)>,
    rtt: SampleWindow,
    /// outcome of the most recent probes (`true` = lost), same window size
    outcomes: VecDeque<bool>,
}

impl ProbeTracker {
    /// Register a new probe sent at `now` and return its sequence number.
    /// Probes that outlived [`PROBE_TIMEOUT`] are counted as lost here.
    pub(crate) fn begin(&mut self, now: Instant) -> u32 {
        self.expire(now);
        let seq = self.next_seq;
        // never collides with the unregistered keep-awake probes
        self.next_seq = self.next_seq.wrapping_add(1) & !KEEP_AWAKE_SEQ;
        self.outstanding.push_back((seq, now));
        seq
    }

    /// A reply for `seq` arrived at `now`. Returns the round-trip time, or
    /// `None` for an unknown, duplicate or already expired probe.
    pub(crate) fn complete(&mut self, seq: u32, now: Instant) -> Option<Duration> {
        self.expire(now);
        let index = self.outstanding.iter().position(|(s, _)| *s == seq)?;
        let (_, sent) = self.outstanding.remove(index)?;
        let rtt = now.saturating_duration_since(sent);
        self.rtt.push(micros(rtt));
        self.record_outcome(false);
        Some(rtt)
    }

    fn expire(&mut self, now: Instant) {
        while let Some((_, sent)) = self.outstanding.front() {
            if now.saturating_duration_since(*sent) < PROBE_TIMEOUT {
                break;
            }
            self.outstanding.pop_front();
            self.record_outcome(true);
        }
    }

    fn record_outcome(&mut self, lost: bool) {
        if self.outcomes.len() == WINDOW_SAMPLES {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(lost);
    }

    pub(crate) fn rtt(&self) -> &SampleWindow {
        &self.rtt
    }

    /// Lost probes per thousand over the recent window, or `None` before any
    /// probe was resolved.
    pub(crate) fn loss_permille(&self) -> Option<u16> {
        if self.outcomes.is_empty() {
            return None;
        }
        let lost = self.outcomes.iter().filter(|lost| **lost).count();
        Some((lost * 1000 / self.outcomes.len()) as u16)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn loop_lag_reports_only_stalls_and_resets() {
        let mut lag = LoopLag::default();
        lag.record(Duration::from_millis(1));
        assert_eq!(lag.take(), None);
        lag.record(Duration::from_millis(12));
        lag.record(Duration::from_millis(40));
        lag.record(Duration::from_millis(3));
        assert_eq!(lag.take(), Some((2, Duration::from_millis(40))));
        assert_eq!(lag.take(), None);
    }

    #[test]
    fn keep_awake_probes_never_enter_the_statistics() {
        let base = Instant::now();
        let mut tracker = ProbeTracker::default();
        let seq = tracker.begin(base);
        assert_eq!(
            seq & KEEP_AWAKE_SEQ,
            0,
            "measured probes never carry the bit"
        );
        // the answer to an extra probe is ignored
        assert_eq!(tracker.complete(KEEP_AWAKE_SEQ | 7, at(base, 3)), None);
        assert_eq!(
            tracker.complete(seq, at(base, 4)),
            Some(Duration::from_millis(4))
        );
        assert_eq!(tracker.rtt().len(), 1);
        // the counter wraps without reaching the extra probes' range
        tracker.next_seq = KEEP_AWAKE_SEQ - 1;
        assert_eq!(tracker.begin(base) & KEEP_AWAKE_SEQ, 0);
        assert_eq!(tracker.begin(base), 0);
    }

    #[test]
    fn spikes_are_rate_limited_per_window() {
        let base = Instant::now();
        let mut limiter = SpikeLimiter::default();
        let allowed = (0..40)
            .filter(|i| limiter.allow(at(base, *i * 100)))
            .count();
        assert_eq!(allowed, 20, "20 in the first 10 s window");
        assert!(limiter.allow(at(base, 10_500)), "a new window starts over");
    }

    #[test]
    fn percentile_uses_nearest_rank() {
        let mut window = SampleWindow::default();
        assert_eq!(window.percentile(0.5), None);
        for value in 1..=100 {
            window.push(value);
        }
        assert_eq!(window.percentile(0.5), Some(50));
        assert_eq!(window.percentile(0.99), Some(99));
        assert_eq!(window.percentile(1.0), Some(100));
        assert_eq!(window.percentile(0.0), Some(1));
    }

    #[test]
    fn window_keeps_only_the_most_recent_samples() {
        let mut window = SampleWindow::default();
        for value in 0..(WINDOW_SAMPLES as u32 + 10) {
            window.push(value);
        }
        assert_eq!(window.len(), WINDOW_SAMPLES);
        assert_eq!(window.percentile(0.0), Some(10));
    }

    #[test]
    fn cadence_ignores_pauses_of_the_hand() {
        let base = Instant::now();
        let mut meter = CadenceMeter::default();
        meter.record(base);
        meter.record(at(base, 2));
        meter.record(at(base, 4));
        // The hand stopped for half a second: not a delayed packet.
        meter.record(at(base, 504));
        meter.record(at(base, 520));
        assert_eq!(meter.window().len(), 3);
        assert_eq!(meter.window().percentile(1.0), Some(16_000));
        assert_eq!(meter.window().percentile(0.0), Some(2_000));
    }

    #[test]
    fn probe_round_trip_is_measured_per_sequence_number() {
        let base = Instant::now();
        let mut probes = ProbeTracker::default();
        let first = probes.begin(base);
        let second = probes.begin(at(base, 250));
        // Replies may arrive out of order.
        assert_eq!(
            probes.complete(second, at(base, 253)),
            Some(Duration::from_millis(3))
        );
        assert_eq!(
            probes.complete(first, at(base, 260)),
            Some(Duration::from_millis(260))
        );
        // A duplicate reply is not a second sample.
        assert_eq!(probes.complete(first, at(base, 261)), None);
        assert_eq!(probes.rtt().len(), 2);
        assert_eq!(probes.loss_permille(), Some(0));
    }

    #[test]
    fn unanswered_probes_count_as_lost() {
        let base = Instant::now();
        let mut probes = ProbeTracker::default();
        assert_eq!(probes.loss_permille(), None);
        let lost = probes.begin(base);
        let answered = probes.begin(at(base, 1100));
        assert!(probes.complete(answered, at(base, 1104)).is_some());
        assert_eq!(probes.loss_permille(), Some(500));
        // A reply that arrives after the timeout stays lost.
        assert_eq!(probes.complete(lost, at(base, 1200)), None);
        assert_eq!(probes.rtt().len(), 1);
    }
}
