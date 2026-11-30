//! Timing of the first seconds after a hand-off, summarised for the
//! connection log ([`crate::conn_log`]).
//!
//! A lag felt "right after the cursor enters" lives in this window. Each side
//! measures what it can see: the receiver the arrival of the peer's input
//! (and how long injecting it takes), the controller the OS capture events
//! and the packets it sends. Lined up by the `Enter` serial and the
//! timestamps, the two summaries tell a stalled sender from a slow network:
//! a gap in both is a hand that paused, a gap only at the receiver is the
//! transport.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long after the hand-off events are measured.
pub(crate) const WINDOW: Duration = Duration::from_secs(3);
/// A gap this long is felt as a stutter.
const SLOW_GAP: Duration = Duration::from_millis(50);
/// Worst gaps listed with their time (the rest are only counted).
const WORST_KEPT: usize = 8;

#[derive(Debug, Clone)]
pub(crate) struct WindowStats {
    started: Instant,
    last: Option<Instant>,
    events: u32,
    gaps_us: Vec<u64>,
    work_us: Vec<u64>,
    /// (ms since the start, gap in ms), worst first
    worst: Vec<(u64, u64)>,
}

impl WindowStats {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started: now,
            last: None,
            events: 0,
            gaps_us: Vec::new(),
            work_us: Vec::new(),
            worst: Vec::new(),
        }
    }

    /// Whether the window is over at `now`.
    pub(crate) fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= WINDOW
    }

    /// One event at `now`; `work_us` is the time spent handling it, when
    /// measured (injection on the receiver).
    pub(crate) fn event(&mut self, now: Instant, work_us: Option<u64>) {
        if let Some(last) = self.last {
            let gap = now.saturating_duration_since(last);
            let gap_us = gap.as_micros() as u64;
            self.gaps_us.push(gap_us);
            let at_ms = last.saturating_duration_since(self.started).as_millis() as u64;
            self.worst.push((at_ms, gap_us / 1000));
            self.worst.sort_by_key(|w| std::cmp::Reverse(w.1));
            self.worst.truncate(WORST_KEPT);
        }
        if let Some(work) = work_us {
            self.work_us.push(work);
        }
        self.last = Some(now);
        self.events += 1;
    }

    /// Whether a gap felt as a stutter happened.
    pub(crate) fn slow(&self) -> bool {
        self.gaps_us
            .iter()
            .any(|&gap| gap >= SLOW_GAP.as_micros() as u64)
    }

    /// The summary fields for the connection log.
    pub(crate) fn summary(&self) -> Value {
        let mut gaps = self.gaps_us.clone();
        let (p50, p90, p99, max) = crate::conn_log::percentiles_us(&mut gaps);
        let over = |ms: u64| self.gaps_us.iter().filter(|&&g| g >= ms * 1000).count();
        let mut work = self.work_us.clone();
        let (_, _, work_p99, work_max) = crate::conn_log::percentiles_us(&mut work);
        json!({
            "events": self.events,
            "gap_p50_us": p50,
            "gap_p90_us": p90,
            "gap_p99_us": p99,
            "gap_max_us": max,
            "gaps_over_30ms": over(30),
            "gaps_over_100ms": over(100),
            "worst_gaps_ms": self.worst.iter().map(|&(at, gap)| json!({"at": at, "gap": gap})).collect::<Vec<_>>(),
            "work_p99_us": work_p99,
            "work_max_us": work_max,
            "slow": self.slow(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steady_stream_is_not_slow() {
        let t0 = Instant::now();
        let mut stats = WindowStats::new(t0);
        for i in 0..300u64 {
            stats.event(t0 + Duration::from_millis(8 * i), Some(10));
        }
        let summary = stats.summary();
        assert_eq!(summary["events"], 300);
        assert_eq!(summary["gap_p50_us"], 8000);
        assert_eq!(summary["gap_max_us"], 8000);
        assert_eq!(summary["slow"], false);
        assert_eq!(summary["work_max_us"], 10);
    }

    #[test]
    fn a_stall_is_reported_with_when_it_happened() {
        let t0 = Instant::now();
        let mut stats = WindowStats::new(t0);
        let mut t = t0;
        for _ in 0..50 {
            stats.event(t, None);
            t += Duration::from_millis(8);
        }
        // 1.2 s in: nothing arrives for 180 ms
        t += Duration::from_millis(172);
        for _ in 0..50 {
            stats.event(t, None);
            t += Duration::from_millis(8);
        }
        let summary = stats.summary();
        assert_eq!(summary["slow"], true);
        assert_eq!(summary["gaps_over_100ms"], 1);
        assert_eq!(summary["worst_gaps_ms"][0]["gap"], 180);
        assert_eq!(summary["worst_gaps_ms"][0]["at"], 392);
        assert!(!stats.expired(t0 + Duration::from_secs(2)));
        assert!(stats.expired(t0 + WINDOW));
    }
}
