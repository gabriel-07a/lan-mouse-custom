//! Timing of the first seconds after a hand-off, summarised for the
//! connection log ([`crate::conn_log`]).
//!
//! A lag felt "right after the cursor enters" lives in this window. Each side
//! measures what it can see: the receiver the arrival of the peer's input
//! (and how long injecting it takes), the controller the OS capture events
//! and the packets it sends. Lined up by the `Enter` serial and the
//! timestamps, the two summaries tell a stalled sender from a slow network.
//!
//! Every worst gap carries what tells *why* nothing arrived:
//! - `src`: the gap between the timestamps the capturing OS put on the
//!   events. A small `src` under a large gap means the input existed and
//!   waited somewhere (a busy thread, a queue).
//! - `burst`: events that arrived right after the gap, under 2 ms apart. A
//!   queue that was held back empties in a burst; a hand that resumes does
//!   not.
//! - `before` / `jump`: the speed (px/ms) just before the gap and the size of
//!   the first motion after it. A hand that stops slows down first; a stall
//!   cuts a fast movement and the motion that was held comes in large.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long after the hand-off events are measured.
pub(crate) const WINDOW: Duration = Duration::from_secs(3);
/// A gap this long is felt as a stutter.
const SLOW_GAP: Duration = Duration::from_millis(50);
/// Worst gaps listed with their details (the rest are only counted).
const WORST_KEPT: usize = 8;
/// Events closer than this after a gap count as a burst.
const BURST_GAP: Duration = Duration::from_millis(2);
/// Samples kept per window (a 1000 Hz mouse for 3 s plus margin).
const MAX_SAMPLES: usize = 4096;

#[derive(Debug, Clone, Copy)]
struct Sample {
    /// arrival, µs since the window started
    at_us: u64,
    /// distance moved, px (0 when not a motion)
    dist: f64,
    /// timestamp the capturing OS put on the event, µs (wrapping)
    src_us: Option<u32>,
}

#[derive(Debug, Clone)]
pub(crate) struct WindowStats {
    started: Instant,
    samples: Vec<Sample>,
    work_us: Vec<u64>,
}

impl WindowStats {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started: now,
            samples: Vec::new(),
            work_us: Vec::new(),
        }
    }

    /// Whether the window is over at `now`.
    pub(crate) fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) >= WINDOW
    }

    /// One event at `now`; `work_us` is the time spent handling it, when
    /// measured (injection on the receiver).
    pub(crate) fn event(&mut self, now: Instant, work_us: Option<u64>) {
        self.motion(now, work_us, 0.0, None);
    }

    /// One motion event at `now` that moved `dist` px, stamped `src_us` by
    /// the capturing OS when known.
    pub(crate) fn motion(
        &mut self,
        now: Instant,
        work_us: Option<u64>,
        dist: f64,
        src_us: Option<u32>,
    ) {
        if self.samples.len() >= MAX_SAMPLES {
            return;
        }
        let at_us = now.saturating_duration_since(self.started).as_micros() as u64;
        self.samples.push(Sample {
            at_us,
            dist: if dist.is_finite() { dist } else { 0.0 },
            src_us,
        });
        if let Some(work) = work_us {
            self.work_us.push(work);
        }
    }

    fn gaps_us(&self) -> Vec<u64> {
        self.samples
            .windows(2)
            .map(|pair| pair[1].at_us.saturating_sub(pair[0].at_us))
            .collect()
    }

    /// Whether a gap felt as a stutter happened.
    pub(crate) fn slow(&self) -> bool {
        self.gaps_us()
            .iter()
            .any(|&gap| gap >= SLOW_GAP.as_micros() as u64)
    }

    /// Details of the gap before sample `i` (`i >= 1`).
    fn gap_detail(&self, i: usize) -> Value {
        let (prev, this) = (self.samples[i - 1], self.samples[i]);
        let gap_ms = this.at_us.saturating_sub(prev.at_us) / 1000;
        let src_ms = match (prev.src_us, this.src_us) {
            (Some(a), Some(b)) => Some(u64::from(b.wrapping_sub(a)) / 1000),
            _ => None,
        };
        let burst = self.samples[i..]
            .windows(2)
            .take_while(|pair| {
                pair[1].at_us.saturating_sub(pair[0].at_us) < BURST_GAP.as_micros() as u64
            })
            .count();
        // speed over the (up to) 3 motions before the gap
        let start = i.saturating_sub(4);
        let before = &self.samples[start..i];
        let before_speed = if before.len() >= 2 {
            let span_ms = (before[before.len() - 1].at_us - before[0].at_us) as f64 / 1000.0;
            let dist: f64 = before[1..].iter().map(|s| s.dist).sum();
            (span_ms > 0.0).then(|| (dist / span_ms * 100.0).round() / 100.0)
        } else {
            None
        };
        json!({
            "at": prev.at_us / 1000,
            "gap": gap_ms,
            "src": src_ms,
            "burst": burst,
            "before": before_speed,
            "jump": (this.dist * 10.0).round() / 10.0,
        })
    }

    /// The summary fields for the connection log.
    pub(crate) fn summary(&self) -> Value {
        let gaps = self.gaps_us();
        let mut sorted = gaps.clone();
        let (p50, p90, p99, max) = crate::conn_log::percentiles_us(&mut sorted);
        let over = |ms: u64| gaps.iter().filter(|&&g| g >= ms * 1000).count();
        let mut order: Vec<usize> = (0..gaps.len()).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(gaps[i]));
        let worst: Vec<Value> = order
            .iter()
            .take(WORST_KEPT)
            .map(|&i| self.gap_detail(i + 1))
            .collect();
        let mut src_gaps: Vec<u64> = self
            .samples
            .windows(2)
            .filter_map(|pair| match (pair[0].src_us, pair[1].src_us) {
                (Some(a), Some(b)) => Some(u64::from(b.wrapping_sub(a))),
                _ => None,
            })
            .collect();
        let (_, _, src_p99, src_max) = crate::conn_log::percentiles_us(&mut src_gaps);
        let mut work = self.work_us.clone();
        let (_, _, work_p99, work_max) = crate::conn_log::percentiles_us(&mut work);
        json!({
            "events": self.samples.len(),
            "gap_p50_us": p50,
            "gap_p90_us": p90,
            "gap_p99_us": p99,
            "gap_max_us": max,
            "gaps_over_30ms": over(30),
            "gaps_over_100ms": over(100),
            "src_gap_p99_us": (!src_gaps.is_empty()).then_some(src_p99),
            "src_gap_max_us": (!src_gaps.is_empty()).then_some(src_max),
            "worst_gaps_ms": worst,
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
        assert!(summary["src_gap_max_us"].is_null());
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
        // 0.4 s in: nothing arrives for 180 ms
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

    /// A held queue: the OS stamped the events every 8 ms, they arrived
    /// after 200 ms of nothing, all at once, in the middle of a fast move.
    #[test]
    fn a_held_queue_shows_regular_stamps_and_a_burst() {
        let t0 = Instant::now();
        let mut stats = WindowStats::new(t0);
        let mut src = 0u32;
        let mut t = t0;
        for _ in 0..20 {
            stats.motion(t, None, 12.0, Some(src));
            t += Duration::from_millis(8);
            src += 8000;
        }
        t += Duration::from_millis(192);
        for _ in 0..25 {
            stats.motion(t, None, 12.0, Some(src));
            t += Duration::from_micros(100);
            src += 8000;
        }
        let worst = &stats.summary()["worst_gaps_ms"][0];
        assert_eq!(worst["gap"], 200);
        assert_eq!(worst["src"], 8, "the input existed all along");
        assert_eq!(worst["burst"], 24);
        assert_eq!(worst["before"], 1.5, "12 px every 8 ms");
    }

    /// A hand that stops: it slows down, the stamps have the gap too, and
    /// it resumes without a burst.
    #[test]
    fn a_pause_shows_the_gap_in_the_stamps_and_no_burst() {
        let t0 = Instant::now();
        let mut stats = WindowStats::new(t0);
        let mut t = t0;
        let mut src = 0u32;
        for dist in [12.0, 8.0, 4.0, 2.0, 1.0] {
            stats.motion(t, None, dist, Some(src));
            t += Duration::from_millis(8);
            src += 8000;
        }
        t += Duration::from_millis(292);
        src += 292_000;
        for _ in 0..5 {
            stats.motion(t, None, 1.0, Some(src));
            t += Duration::from_millis(8);
            src += 8000;
        }
        let worst = &stats.summary()["worst_gaps_ms"][0];
        assert_eq!(worst["gap"], 300);
        assert_eq!(worst["src"], 300);
        assert_eq!(worst["burst"], 0);
        assert_eq!(worst["jump"], 1.0);
    }
}
