//! An append-only log file that rotates by size into `<name>.1`, `<name>.2`,
//! …, and reads back its end across the rotated files. Shared by the
//! connection log ([`crate::conn_log`]) and the service log
//! ([`crate::service_log`]).
//!
//! It never logs by itself: the service log is the logger's own sink, so a
//! `log::warn!` here would re-enter it. Errors go back to the caller.

use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub(crate) struct RotatingLog {
    path: PathBuf,
    max_size: u64,
    keep: u32,
    file: Option<File>,
    size: u64,
}

impl RotatingLog {
    /// `path` grows to about `max_size` bytes, then becomes `path.1`; `keep`
    /// rotated files are kept.
    pub(crate) fn new(path: PathBuf, max_size: u64, keep: u32) -> Self {
        Self {
            path,
            max_size,
            keep,
            file: None,
            size: 0,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Append `bytes` (whole lines), rotating first if they would not fit.
    /// After an error the file is reopened on the next call.
    pub(crate) fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.file.is_some() && self.size + bytes.len() as u64 > self.max_size {
            self.rotate();
        }
        let result = self.open().and_then(|file| file.write_all(bytes));
        match result {
            Ok(()) => self.size += bytes.len() as u64,
            Err(_) => self.file = None,
        }
        result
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
            // a file left over a previous run may already be full
            if self.size > self.max_size {
                self.rotate();
                return self.open();
            }
        }
        Ok(self.file.as_mut().expect("just opened"))
    }

    fn rotate(&mut self) {
        self.file = None;
        for n in (1..self.keep).rev() {
            let _ = std::fs::rename(rotated(&self.path, n), rotated(&self.path, n + 1));
        }
        let _ = std::fs::rename(&self.path, rotated(&self.path, 1));
        self.size = 0;
    }
}

/// `path.n`
pub(crate) fn rotated(path: &Path, n: u32) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// The last `max_bytes` of the log at `path` (whole lines, the rotated files
/// first when the current one is short).
pub(crate) fn tail(path: &Path, keep: u32, max_bytes: u64) -> String {
    let mut parts = Vec::new();
    let mut budget = max_bytes;
    for file in std::iter::once(path.to_path_buf()).chain((1..=keep).map(|n| rotated(path, n))) {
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
    let mut skipped = Vec::new();
    if start > 0 {
        // drop the partial first line
        reader.read_until(b'\n', &mut skipped)?;
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes)?;
    // a log line may carry any bytes a backend handed to the logger
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    use lan_mouse_test_support::env::TestEnv;

    /// The log path in a fresh directory, removed when the env drops.
    fn temp(label: &str) -> (TestEnv, PathBuf) {
        let env = TestEnv::new(label);
        let path = env.root().join("logs/x.log");
        (env, path)
    }

    #[test]
    fn a_file_rotates_by_size_and_keeps_only_the_newest() {
        let (_env, path) = temp("rotating-log-rotate");
        let mut log = RotatingLog::new(path.clone(), 100, 2);
        for n in 0..50 {
            log.append(format!("line {n:04}\n").as_bytes()).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= 100);
        assert!(rotated(&path, 1).exists() && rotated(&path, 2).exists());
        assert!(!rotated(&path, 3).exists(), "only two rotated files");
        let tail = tail(&path, 2, 10_000);
        assert!(tail.ends_with("line 0049\n"), "{tail}");
        let lines: Vec<&str> = tail.lines().collect();
        assert!(lines.len() > 10, "the tail spans the rotated files");
        assert!(
            lines.windows(2).all(|w| w[0] < w[1]),
            "oldest first: {lines:?}"
        );
    }

    #[test]
    fn a_full_file_from_a_previous_run_is_rotated_on_open() {
        let (_env, path) = temp("rotating-log-reopen");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x".repeat(500) + "\n").unwrap();
        let mut log = RotatingLog::new(path.clone(), 100, 1);
        log.append(b"fresh\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh\n");
        assert!(rotated(&path, 1).exists());
    }

    #[test]
    fn the_tail_keeps_whole_lines_and_survives_invalid_utf8() {
        let (_env, path) = temp("rotating-log-tail");
        let mut log = RotatingLog::new(path.clone(), 1 << 20, 1);
        log.append(b"first line\nsecond \xff line\nthird\n")
            .unwrap();
        assert_eq!(tail(&path, 1, 14), "third\n");
        assert!(tail(&path, 1, 1000).contains("second \u{fffd} line"));
    }
}
