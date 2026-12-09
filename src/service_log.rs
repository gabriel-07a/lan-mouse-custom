//! Service log: everything the daemon logs, kept in a file the user (and the
//! diagnostic report) can find.
//!
//! On Windows the daemon has no console and its stderr goes nowhere, so
//! without this file nothing it logged survived. It lives next to the audit
//! log as `service.log` (`%LOCALAPPDATA%\lan-mouse` on Windows,
//! `$XDG_STATE_HOME/lan-mouse` on Linux) and rotates at [`MAX_SIZE`] into
//! `service.log.1` and `.2`. stderr still gets every line, so the systemd
//! journal is unchanged.
//!
//! The diagnostic report carries its end, so "Collect logs" brings the
//! Windows PC's log to the other PC over the encrypted link.

use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};

use crate::rotating_log::RotatingLog;

const MAX_SIZE: u64 = 2 * 1024 * 1024;
/// Rotated files kept (`.1`, `.2`).
const KEEP: u32 = 2;

static PATH: OnceLock<PathBuf> = OnceLock::new();

/// Where the service log lives by default.
pub fn default_path() -> PathBuf {
    crate::audit::AuditLog::default_path().with_file_name("service.log")
}

/// The logger target of a service writing its log to `path`: every record
/// goes to stderr and to the file. Called once, before the logger starts.
pub fn target(path: PathBuf) -> env_logger::Target {
    let _ = PATH.set(path.clone());
    env_logger::Target::Pipe(Box::new(Tee {
        file: RotatingLog::new(path, MAX_SIZE, KEEP),
        warned: false,
    }))
}

/// The file being written, if this process is a service that keeps one.
pub(crate) fn path() -> Option<&'static Path> {
    PATH.get().map(PathBuf::as_path)
}

/// The last `max_bytes` of the log (whole lines, across rotations).
pub(crate) fn tail(max_bytes: u64) -> String {
    path().map_or_else(String::new, |path| {
        crate::rotating_log::tail(path, KEEP, max_bytes)
    })
}

/// Append a panic to the log. A panic does not go through the logger, and
/// the logger may be what panicked: this opens the file on its own.
pub fn record_panic(message: &str) {
    if let Some(path) = path() {
        append_panic(path, message);
    }
}

fn append_panic(path: &Path, message: &str) {
    let line = format!(
        "[{} PANIC] {}\n",
        crate::conn_log::rfc3339(std::time::SystemTime::now()),
        message.replace('\n', " | ")
    );
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()));
}

/// stderr and the file. env_logger hands over one whole record per write.
struct Tee {
    file: RotatingLog,
    warned: bool,
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // no console (a Windows GUI-subsystem process): nothing to do
        let _ = io::stderr().write_all(buf);
        if let Err(e) = self.file.append(buf) {
            if !self.warned {
                // not `log::warn!`: this is the logger's own sink
                self.warned = true;
                eprintln!(
                    "lan-mouse: cannot write the service log {}: {e}",
                    self.file.path().display()
                );
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_record_reaches_the_file_in_order() {
        let env = lan_mouse_test_support::env::TestEnv::new("service-log-tee");
        let path = env.root().join("state/lan-mouse/service.log");
        let mut tee = Tee {
            file: RotatingLog::new(path.clone(), MAX_SIZE, KEEP),
            warned: false,
        };
        tee.write_all(b"[INFO lan_mouse::service] started\n")
            .unwrap();
        tee.write_all(b"[WARN lan_mouse::connect] recv error\n")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[INFO lan_mouse::service] started\n[WARN lan_mouse::connect] recv error\n"
        );
    }

    #[test]
    fn a_panic_is_one_line_after_what_was_logged() {
        let env = lan_mouse_test_support::env::TestEnv::new("service-log-panic");
        let path = env.root().join("service.log");
        std::fs::write(&path, "[INFO lan_mouse::service] started\n").unwrap();
        append_panic(
            &path,
            "panicked at src/service.rs:1:1:\nindex out of bounds",
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert!(lines[1].contains(" PANIC] panicked at src/service.rs:1:1: | index out of bounds"));
    }
}
