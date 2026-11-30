//! Connection log: what is needed to understand and improve a link, always
//! on, one JSON object per line.
//!
//! `$XDG_STATE_HOME/lan-mouse/connection.jsonl` (`%LOCALAPPDATA%\lan-mouse`
//! on Windows), next to the audit log. Records are small and infrequent (one
//! per hand-off, one link snapshot per peer every few seconds, lifecycle
//! events), so the log stays on without costing input latency; it rotates
//! at [`MAX_SIZE`] into `connection.jsonl.1` and `.2`.
//!
//! Every line has `ts` (RFC 3339 UTC, ms), `ts_us` (Unix µs) and `kind`;
//! the other fields depend on the kind:
//!
//! - `service.start`: version, commit, OS
//! - `handoff.receiver`: input from a peer during the first seconds after it
//!   entered this PC (arrival gaps, injection time, `slow`)
//! - `handoff.controller`: this PC's mouse driving a peer during the first
//!   seconds (OS capture gaps, send gaps, Enter→Ack)
//! - `link`: per-peer latency snapshot (RTT, loss, input cadence, Wi-Fi)
//! - `link.up` / `link.down`, `backend.restart`, `clock.jump` (a suspend)
//!
//! No input content (keys, text) is ever written: counts and timings only.
//! The log is meant to be shared: `lan-mouse cli diagnose` and the GUI put
//! its end in the diagnostic report, and "Collect logs" fetches the other
//! PC's over the encrypted link.

use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};

pub(crate) const MAX_SIZE: u64 = 4 * 1024 * 1024;
/// Rotated files kept (`.1`, `.2`).
const KEEP: u32 = 2;

static LOG: OnceLock<Mutex<Option<Writer>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Writer>> {
    LOG.get_or_init(|| Mutex::new(None))
}

/// Where the connection log lives by default.
pub(crate) fn default_path() -> PathBuf {
    crate::audit::AuditLog::default_path().with_file_name("connection.jsonl")
}

/// Start (or stop, with `None`) writing the connection log. Isolated services
/// (tests) pass `None`: the log is process-wide and must not end up in the
/// user's real state directory.
pub(crate) fn init(path: Option<PathBuf>) {
    let writer = path.map(Writer::new);
    *slot().lock().unwrap_or_else(|e| e.into_inner()) = writer;
}

/// The file being written, if the log is on.
pub(crate) fn path() -> Option<PathBuf> {
    slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|w| w.path.clone())
}

/// Append one record. `fields` must be a JSON object; `ts`, `ts_us` and
/// `kind` are added. Best effort: an I/O error is logged once per file.
pub(crate) fn record(kind: &str, fields: Value) {
    let mut guard = slot().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(writer) = guard.as_mut() {
        writer.write(kind, fields, SystemTime::now());
    }
}

/// The last `max_bytes` of the log (whole lines, the rotated file first
/// when the current one is short), for reports and for sending to a peer.
pub(crate) fn tail(max_bytes: u64) -> String {
    let Some(path) = path() else {
        return String::new();
    };
    tail_of(&path, max_bytes)
}

fn tail_of(path: &Path, max_bytes: u64) -> String {
    let mut parts = Vec::new();
    let mut budget = max_bytes;
    for file in std::iter::once(path.to_path_buf()).chain((1..=KEEP).map(|n| rotated(path, n))) {
        if budget == 0 {
            break;
        }
        let Ok(text) = read_tail(&file, budget) else {
            continue;
        };
        budget = budget.saturating_sub(text.len() as u64);
        parts.push(text);
    }
    parts.reverse();
    parts.concat()
}

fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file);
    let mut skipped = String::new();
    if start > 0 {
        // drop the partial first line
        reader.read_line(&mut skipped)?;
    }
    let mut text = String::new();
    std::io::Read::read_to_string(&mut reader, &mut text)?;
    Ok(text)
}

fn rotated(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// RFC 3339 UTC with milliseconds, without a date library.
pub(crate) fn rfc3339(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    let secs = since.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil from days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        since.subsec_millis()
    )
}

struct Writer {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    warned: bool,
}

impl Writer {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            file: None,
            size: 0,
            warned: false,
        }
    }

    fn open(&mut self) -> std::io::Result<&mut File> {
        if self.file.is_none() {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.size = file.metadata()?.len();
            self.file = Some(file);
        }
        Ok(self.file.as_mut().expect("just opened"))
    }

    fn rotate(&mut self) {
        self.file = None;
        for n in (1..KEEP).rev() {
            let _ = std::fs::rename(rotated(&self.path, n), rotated(&self.path, n + 1));
        }
        let _ = std::fs::rename(&self.path, rotated(&self.path, 1));
        self.size = 0;
    }

    fn write(&mut self, kind: &str, fields: Value, now: SystemTime) {
        let mut line = Map::new();
        line.insert("ts".into(), json!(rfc3339(now)));
        let us = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64);
        line.insert("ts_us".into(), json!(us));
        line.insert("kind".into(), json!(kind));
        if let Value::Object(fields) = fields {
            line.extend(fields);
        }
        let mut text = Value::Object(line).to_string();
        text.push('\n');
        if self.size + text.len() as u64 > MAX_SIZE {
            self.rotate();
        }
        let result = self.open().and_then(|file| file.write_all(text.as_bytes()));
        match result {
            Ok(()) => self.size += text.len() as u64,
            Err(e) => {
                self.file = None;
                if !self.warned {
                    self.warned = true;
                    log::warn!(
                        "cannot write the connection log {}: {e}",
                        self.path.display()
                    );
                }
            }
        }
    }
}

/// Percentiles of a set of durations, in µs: (p50, p90, p99, max).
pub(crate) fn percentiles_us(samples: &mut [u64]) -> (u64, u64, u64, u64) {
    if samples.is_empty() {
        return (0, 0, 0, 0);
    }
    samples.sort_unstable();
    let at = |p: f64| samples[((samples.len() - 1) as f64 * p).round() as usize];
    (at(0.5), at(0.9), at(0.99), samples[samples.len() - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lan-mouse-conn-log-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("connection.jsonl")
    }

    #[test]
    fn timestamps_are_rfc3339_utc() {
        let t = UNIX_EPOCH + Duration::from_millis(1_795_999_559_123);
        assert_eq!(rfc3339(t), "2026-11-30T00:45:59.123Z");
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn records_are_json_lines_with_the_common_fields() {
        let path = temp("lines");
        let mut writer = Writer::new(path.clone());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        writer.write("link", json!({"peer": "B", "rtt_p99_us": 4100}), now);
        writer.write("link.down", json!({"peer": "B"}), now);
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["kind"], "link");
        assert_eq!(lines[0]["rtt_p99_us"], 4100);
        assert_eq!(lines[0]["ts_us"], 1_800_000_000_000_000u64);
        assert!(lines[1]["ts"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn the_log_rotates_and_the_tail_spans_the_rotated_file() {
        let path = temp("rotate");
        let mut writer = Writer::new(path.clone());
        let now = SystemTime::now();
        let filler = "x".repeat(1000);
        let mut n = 0;
        while !rotated(&path, 1).exists() {
            writer.write("filler", json!({"n": n, "pad": filler}), now);
            n += 1;
        }
        writer.write("last", json!({"n": n}), now);
        assert!(std::fs::metadata(&path).unwrap().len() < MAX_SIZE);
        let tail = tail_of(&path, 10_000);
        let lines: Vec<Value> = tail
            .lines()
            .map(|l| serde_json::from_str(l).expect("whole lines only"))
            .collect();
        assert_eq!(lines.last().unwrap()["kind"], "last");
        assert!(lines.len() > 2, "the tail reaches into the rotated file");
        let ns: Vec<_> = lines.iter().map(|l| l["n"].as_u64().unwrap()).collect();
        assert!(ns.windows(2).all(|w| w[1] == w[0] + 1), "in order: {ns:?}");
    }

    #[test]
    fn percentiles_of_gaps() {
        let mut gaps: Vec<u64> = (1..=100).collect();
        assert_eq!(percentiles_us(&mut gaps), (51, 90, 99, 100));
        assert_eq!(percentiles_us(&mut []), (0, 0, 0, 0));
    }
}
