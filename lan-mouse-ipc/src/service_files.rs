//! Small files the service leaves next to its IPC endpoint for the frontends.
//!
//! The IPC channel only works once the service is up, so two facts have to
//! travel another way:
//!
//! - **why the service could not start.** A daemon that died during startup
//!   (port reserved by Windows after a reboot, broken config, crash) used to
//!   leave the GUI on "Connecting…" forever with no reason anywhere. The daemon
//!   now writes the reason to [`START_FAILURE_FILE`] and removes it once it is
//!   up; a frontend that cannot connect shows it.
//! - **where the Windows service listens.** Windows reserves random port
//!   ranges at boot (Hyper-V, WSL, Docker: `netsh int ipv4 show
//!   excludedportrange protocol=tcp`). When the fixed loopback port
//!   [`DEFAULT_IPC_PORT`] falls inside one, binding it fails with "access
//!   denied" and the service used to exit. It now listens on a free loopback
//!   port instead and writes that port to [`IPC_PORT_FILE`]; the frontends try
//!   the fixed port first and then the one in the file.

use std::{
    fs, io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
};

/// The loopback port the Windows service listens on when it can.
pub const DEFAULT_IPC_PORT: u16 = 5252;

/// Why the last service start failed; absent while a service is up.
pub const START_FAILURE_FILE: &str = "service-start-error.txt";

/// The loopback port the Windows service fell back to; absent when it listens
/// on [`DEFAULT_IPC_PORT`].
pub const IPC_PORT_FILE: &str = "ipc-port";

/// Longest reason kept: enough for an error chain, never a log dump.
const MAX_REASON_LEN: usize = 2000;

/// Per-user directory for these files.
///
/// Unix: the directory of the IPC socket (`$XDG_RUNTIME_DIR`), falling back to
/// `$XDG_STATE_HOME/lan-mouse` (or `~/.local/state/lan-mouse`) when there is no
/// runtime directory - which is exactly a start failure worth recording.
/// Windows: `%LOCALAPPDATA%\lan-mouse`, the config directory.
pub fn service_files_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        if let Some(dir) = crate::default_socket_path()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            return Some(dir);
        }
        let state = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state"))
            })?;
        Some(state.join("lan-mouse"))
    }
    #[cfg(not(unix))]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".config"))
            })?;
        Some(base.join("lan-mouse"))
    }
}

/// Record why the service could not start (or stopped with an error).
pub fn record_start_failure(reason: &str) {
    if let Some(dir) = service_files_dir() {
        if let Err(e) = record_start_failure_in(&dir, reason) {
            log::warn!("could not record the service start failure: {e}");
        }
    }
}

/// The service is up: forget an earlier start failure.
pub fn clear_start_failure() {
    if let Some(dir) = service_files_dir() {
        clear_start_failure_in(&dir);
    }
}

/// Why the last service start failed, if it did.
pub fn start_failure() -> Option<String> {
    start_failure_in(&service_files_dir()?)
}

pub fn record_start_failure_in(dir: &Path, reason: &str) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut reason = reason.trim().to_string();
    if reason.len() > MAX_REASON_LEN {
        let mut end = MAX_REASON_LEN;
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        reason.truncate(end);
    }
    fs::write(dir.join(START_FAILURE_FILE), reason)
}

pub fn clear_start_failure_in(dir: &Path) {
    remove_if_present(&dir.join(START_FAILURE_FILE));
}

pub fn start_failure_in(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(START_FAILURE_FILE)).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn remove_if_present(path: &Path) {
    if let Err(e) = fs::remove_file(path) {
        if e.kind() != io::ErrorKind::NotFound {
            log::warn!("could not remove {path:?}: {e}");
        }
    }
}

pub(crate) fn read_ipc_port_in(dir: &Path) -> Option<u16> {
    fs::read_to_string(dir.join(IPC_PORT_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|port| *port != 0)
}

fn write_ipc_port_in(dir: &Path, port: u16) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join(IPC_PORT_FILE), port.to_string())
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
}

/// Where a frontend looks for the service, in order: the fixed port, then the
/// fallback port the service recorded (if any).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn ipc_candidates_in(dir: Option<&Path>) -> Vec<SocketAddr> {
    let mut addrs = vec![loopback(DEFAULT_IPC_PORT)];
    if let Some(port) = dir.and_then(read_ipc_port_in) {
        if port != DEFAULT_IPC_PORT {
            addrs.push(loopback(port));
        }
    }
    addrs
}

/// Outcome of [`bind_ipc_with_fallback`].
#[derive(Debug)]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) enum IpcBind<L> {
    Bound { listener: L, port: u16 },
    AlreadyRunning,
}

/// Bind the loopback IPC port, falling back to a free port when the fixed one
/// cannot be used for a reason other than another service holding it.
///
/// `bind`, `local_port` and `answers` are the socket operations, injected so
/// the decision can be tested on every OS with any failure.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn bind_ipc_with_fallback<L>(
    dir: Option<&Path>,
    bind: impl Fn(SocketAddr) -> io::Result<L>,
    local_port: impl Fn(&L) -> io::Result<u16>,
    answers: impl Fn(SocketAddr) -> bool,
) -> io::Result<IpcBind<L>> {
    let error = match bind(loopback(DEFAULT_IPC_PORT)) {
        Ok(listener) => {
            // A fallback port left by an earlier run must not be tried any
            // more: whatever listens there now is not this service.
            if let Some(dir) = dir {
                remove_if_present(&dir.join(IPC_PORT_FILE));
            }
            return Ok(IpcBind::Bound {
                listener,
                port: DEFAULT_IPC_PORT,
            });
        }
        // Another service holds the port: the single-instance check.
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(IpcBind::AlreadyRunning),
        Err(e) => e,
    };
    let Some(dir) = dir else {
        // Nowhere to tell the frontends about another port.
        return Err(error);
    };
    log::warn!(
        "cannot listen on 127.0.0.1:{DEFAULT_IPC_PORT} ({error}); \
         using a free loopback port instead (Windows may have reserved it)"
    );
    // The fixed port is unusable, so a running service lives on the fallback
    // port: probing it keeps a second launch from starting a second service.
    if let Some(port) = read_ipc_port_in(dir) {
        if answers(loopback(port)) {
            return Ok(IpcBind::AlreadyRunning);
        }
    }
    let listener = bind(loopback(0))?;
    let port = local_port(&listener)?;
    write_ipc_port_in(dir, port).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "127.0.0.1:{DEFAULT_IPC_PORT} is unavailable ({error}) and the \
                 fallback port could not be recorded in {dir:?}: {e}"
            ),
        )
    })?;
    log::info!("frontend IPC listening on 127.0.0.1:{port} (recorded in {IPC_PORT_FILE})");
    Ok(IpcBind::Bound { listener, port })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lan-mouse-service-files-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_start_failure_is_recorded_read_and_cleared() {
        let dir = temp_dir("failure");
        assert_eq!(start_failure_in(&dir), None, "nothing recorded yet");
        record_start_failure_in(&dir, "  failed to bind: access denied (os error 10013)\n")
            .expect("record");
        assert_eq!(
            start_failure_in(&dir).as_deref(),
            Some("failed to bind: access denied (os error 10013)")
        );
        clear_start_failure_in(&dir);
        assert_eq!(start_failure_in(&dir), None);
        clear_start_failure_in(&dir); // clearing twice is fine
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_huge_reason_is_cut_on_a_char_boundary() {
        let dir = temp_dir("huge");
        let reason = "é".repeat(MAX_REASON_LEN);
        record_start_failure_in(&dir, &reason).expect("record");
        let read = start_failure_in(&dir).expect("read");
        assert!(read.len() <= MAX_REASON_LEN);
        assert!(read.chars().all(|c| c == 'é'));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_fixed_port_is_used_and_a_stale_fallback_forgotten() {
        let dir = temp_dir("fixed");
        write_ipc_port_in(&dir, 50123).unwrap();
        let bound = bind_ipc_with_fallback(Some(&dir), |a| Ok(a.port()), |p| Ok(*p), |_| false)
            .expect("bind");
        assert!(matches!(
            bound,
            IpcBind::Bound {
                port: DEFAULT_IPC_PORT,
                ..
            }
        ));
        assert_eq!(read_ipc_port_in(&dir), None, "stale fallback port removed");
        assert_eq!(
            ipc_candidates_in(Some(&dir)),
            vec![loopback(DEFAULT_IPC_PORT)]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn another_service_on_the_fixed_port_means_already_running() {
        let dir = temp_dir("in-use");
        let result = bind_ipc_with_fallback(
            Some(&dir),
            |_| Err::<u16, _>(io::Error::from(io::ErrorKind::AddrInUse)),
            |p| Ok(*p),
            |_| false,
        )
        .expect("bind");
        assert!(matches!(result, IpcBind::AlreadyRunning));
        let _ = fs::remove_dir_all(&dir);
    }

    /// The reported bug: after a reboot Windows reserved a range covering the
    /// fixed port, binding it failed with "access denied" (os error 10013)
    /// and the service exited, leaving the GUI on "Connecting…" forever.
    #[test]
    fn a_reserved_fixed_port_falls_back_and_frontends_find_the_service() {
        let dir = temp_dir("reserved");
        let attempts = RefCell::new(Vec::new());
        let bound = bind_ipc_with_fallback(
            Some(&dir),
            |addr| {
                attempts.borrow_mut().push(addr);
                if addr.port() == DEFAULT_IPC_PORT {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    Ok(addr)
                }
            },
            |_| Ok(50555),
            |_| false,
        )
        .expect("the service must still come up");
        assert!(matches!(bound, IpcBind::Bound { port: 50555, .. }));
        assert_eq!(
            *attempts.borrow(),
            vec![loopback(DEFAULT_IPC_PORT), loopback(0)],
            "falls back to a free loopback port, never to another interface"
        );
        assert_eq!(
            ipc_candidates_in(Some(&dir)),
            vec![loopback(DEFAULT_IPC_PORT), loopback(50555)],
            "frontends try the fixed port, then the recorded one"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_start_finds_the_service_on_the_fallback_port() {
        let dir = temp_dir("second");
        write_ipc_port_in(&dir, 50777).unwrap();
        let probed = RefCell::new(Vec::new());
        let result = bind_ipc_with_fallback(
            Some(&dir),
            |addr| {
                if addr.port() == DEFAULT_IPC_PORT {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    panic!("must not bind a second fallback port")
                }
            },
            |p: &SocketAddr| Ok(p.port()),
            |addr| {
                probed.borrow_mut().push(addr);
                true
            },
        )
        .expect("bind");
        assert!(matches!(result, IpcBind::AlreadyRunning));
        assert_eq!(*probed.borrow(), vec![loopback(50777)]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dead_fallback_port_is_replaced() {
        let dir = temp_dir("dead");
        write_ipc_port_in(&dir, 50777).unwrap();
        let bound = bind_ipc_with_fallback(
            Some(&dir),
            |addr| {
                if addr.port() == DEFAULT_IPC_PORT {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    Ok(addr)
                }
            },
            |_| Ok(50888),
            |_| false,
        )
        .expect("bind");
        assert!(matches!(bound, IpcBind::Bound { port: 50888, .. }));
        assert_eq!(read_ipc_port_in(&dir), Some(50888));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_a_directory_the_original_error_is_returned() {
        let err = bind_ipc_with_fallback(
            None,
            |_| Err::<u16, _>(io::Error::from(io::ErrorKind::PermissionDenied)),
            |p| Ok(*p),
            |_| false,
        )
        .expect_err("nowhere to record a fallback port");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    /// Real sockets: the fallback is a loopback listener a frontend reaches.
    #[test]
    fn the_fallback_binds_a_real_loopback_port() {
        let dir = temp_dir("real");
        let bound = bind_ipc_with_fallback(
            Some(&dir),
            |addr| {
                if addr.port() == DEFAULT_IPC_PORT {
                    Err(io::Error::from(io::ErrorKind::PermissionDenied))
                } else {
                    std::net::TcpListener::bind(addr)
                }
            },
            |l| l.local_addr().map(|a| a.port()),
            |_| false,
        )
        .expect("bind");
        let IpcBind::Bound { listener, port } = bound else {
            panic!("expected a bound listener");
        };
        assert_ne!(port, 0);
        assert_eq!(listener.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
        let addr = *ipc_candidates_in(Some(&dir)).last().unwrap();
        std::net::TcpStream::connect(addr).expect("a frontend reaches the fallback port");
        let _ = fs::remove_dir_all(&dir);
    }
}
