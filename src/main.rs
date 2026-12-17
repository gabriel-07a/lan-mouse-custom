// Hide the console window when the executable is started from Explorer or a
// shortcut. Debug builds keep it so `println!`/backtraces stay visible.
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use env_logger::Env;
use input_capture::InputCaptureError;
use input_emulation::InputEmulationError;
use lan_mouse::{
    capture_test,
    config::{self, Command, Config, ConfigError},
    doctor, emulation_test,
    service::{Service, ServiceError},
};
use lan_mouse_cli::CliError;

use lan_mouse_ipc::{IpcError, IpcListenerCreationError};
#[cfg(feature = "gpui")]
use std::process::Child;
#[cfg(feature = "gpui")]
use std::sync::{Arc, Mutex, mpsc};
use std::{future::Future, io, process};
use thiserror::Error;
use tokio::task::LocalSet;

#[derive(Debug, Error)]
enum LanMouseError {
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error(transparent)]
    IpcError(#[from] IpcError),
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Capture(#[from] InputCaptureError),
    #[error(transparent)]
    Emulation(#[from] InputEmulationError),
    #[error(transparent)]
    Cli(#[from] CliError),
    #[error(transparent)]
    Doctor(#[from] doctor::DoctorError),
}

fn main() {
    // The input backends rely on physical pixel coordinates and per-monitor
    // DPI queries. The GUI runs in a separate process, so daemon and CLI modes
    // never get DPI awareness from a toolkit; without this they would stay
    // DPI-unaware and could not tell the displays' scale apart.
    enable_per_monitor_dpi_awareness();

    // A GUI executable has no console; when the binary is invoked from a
    // terminal, reattach to the parent's console so `--help`/`cli` output is
    // still visible.
    attach_parent_console();

    // The daemon runs without a console: on Windows its stderr goes nowhere,
    // so it also logs to a file (see `lan_mouse::service_log`).
    let daemon = is_daemon_invocation(std::env::args().skip(1));

    // init logging
    let env = Env::default().filter_or("LAN_MOUSE_LOG_LEVEL", "info");
    let mut logger = env_logger::Builder::from_env(env);
    if daemon {
        logger.target(lan_mouse::service_log::target(
            lan_mouse::service_log::default_path(),
        ));
    }
    logger.init();

    // Its window learns why it died only from the file the daemon leaves
    // behind (see `lan_mouse_ipc::service_files`).
    if daemon {
        record_panics_as_start_failure();
    }

    if let Err(e) = run() {
        log::error!("{e}");
        if daemon {
            lan_mouse_ipc::service_files::record_start_failure(&e.to_string());
        }
        process::exit(1);
    }
}

/// `lan-mouse [options] daemon`: the service process.
fn is_daemon_invocation(mut args: impl Iterator<Item = String>) -> bool {
    args.any(|arg| arg == "daemon")
}

/// A panic ends the daemon; keep its message for the window to show.
fn record_panics_as_start_failure() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        lan_mouse::service_log::record_panic(&info.to_string());
        lan_mouse_ipc::service_files::record_start_failure(&format!(
            "the Lan Mouse service crashed: {info}"
        ));
        default(info);
    }));
}

fn run() -> Result<(), LanMouseError> {
    let config = config::Config::new()?;
    match config.command() {
        Some(command) => match command {
            Command::TestEmulation(args) => run_async(emulation_test::run(config, args))?,
            Command::TestCapture(args) => run_async(capture_test::run(config, args))?,
            Command::Cli(cli_args) => run_async(lan_mouse_cli::run(cli_args))?,
            Command::Doctor(args) => run_async(doctor::run(config, args))?,
            Command::Daemon => {
                // if daemon is specified we run the service
                match run_async(run_service(config)) {
                    Err(LanMouseError::Service(ServiceError::IpcListen(
                        IpcListenerCreationError::AlreadyRunning,
                    ))) => log::info!("service already running!"),
                    r => r?,
                }
            }
        },
        None => {
            //  otherwise start the service as a child process and
            //  run a frontend
            #[cfg(feature = "gpui")]
            {
                let service = if lan_mouse_ipc::is_service_running() {
                    log::info!("daemon already running, connecting to existing instance");
                    None
                } else {
                    Some(start_service()?)
                };
                // While the window is open there is always a service: one that
                // fails (a port reserved after a reboot, a crash) or that was
                // still shutting down when Lan Mouse was reopened is replaced
                // instead of leaving the window on "Connecting…". On Quit the
                // supervisor stops first and the daemon in the slot is stopped
                // below, so a quit stays a quit.
                let service = Arc::new(Mutex::new(service));
                let (stop_supervisor, stop_rx) = mpsc::channel::<()>();
                let supervisor = {
                    let service = service.clone();
                    std::thread::spawn(move || {
                        lan_mouse::supervisor::supervise(
                            &service,
                            &stop_rx,
                            start_service,
                            lan_mouse_ipc::is_service_running,
                            lan_mouse::supervisor::Policy::default(),
                        )
                    })
                };
                let res = run_gpui_frontend();
                drop(stop_supervisor);
                let _ = supervisor.join();
                let mut service = service.lock().unwrap_or_else(|e| e.into_inner());
                match &res {
                    Ok(FrontendExit::KeepService) => {
                        // The window was closed, not the application: leave the
                        // daemon (and the LAN connection) running. The child is
                        // deliberately not waited for, so it keeps running after
                        // this process exits and the next launch reuses it.
                        log::info!("frontend window closed; keeping the Lan Mouse service running");
                    }
                    _ => {
                        // Explicit quit, launch failure or a killed frontend:
                        // the daemon this process started must be stopped and
                        // reaped before this process exits. Cleanup is
                        // infallible and bounded: a stuck daemon must never
                        // hang the window close.
                        if matches!(res, Ok(FrontendExit::Quit)) {
                            // A quit stops the service whoever started it
                            // (systemd, a logon task, an earlier launch whose
                            // window was only closed), not just our child.
                            lan_mouse_ipc::shutdown_service_and_wait(SERVICE_SHUTDOWN_GRACE);
                        }
                        shutdown_service(service.as_mut());
                    }
                }
                res.map(|_| ())?;
            }
            #[cfg(not(feature = "gpui"))]
            {
                // Headless build: run the daemon directly. With `gpui`
                // enabled the frontend path above owns the lifecycle;
                // falling through to this arm after the GUI exits would leave
                // the process running as a daemon forever.
                match run_async(run_service(config)) {
                    Err(LanMouseError::Service(ServiceError::IpcListen(
                        IpcListenerCreationError::AlreadyRunning,
                    ))) => log::info!("service already running!"),
                    r => r?,
                }
            }
        }
    }

    Ok(())
}

/// Why the frontend process exited, as decided by its exit code.
#[cfg(feature = "gpui")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrontendExit {
    /// Explicit quit: the service was asked to shut down and the daemon this
    /// process started must be stopped.
    Quit,
    /// The user closed the window: keep the service (and the LAN connection)
    /// running; the next launch reuses it.
    KeepService,
}

/// Map the frontend exit code to what the launcher must do with the daemon.
///
/// Only the explicit-quit code stops the service. Every other outcome —
/// including a zero/unknown code, a signal, or a crash while the window is
/// minimized — keeps the daemon and the LAN connection alive. This used to be
/// the opposite for unexpected codes: minimizing the Windows frontend ended
/// the frontend process, the launcher then killed its daemon child, and the
/// peer connection dropped.
#[cfg(feature = "gpui")]
fn classify_frontend_exit(code: Option<i32>) -> FrontendExit {
    match code {
        Some(lan_mouse_ipc::FRONTEND_EXIT_QUIT) => FrontendExit::Quit,
        Some(lan_mouse_ipc::FRONTEND_EXIT_KEEP_SERVICE) => FrontendExit::KeepService,
        Some(other) => {
            log::warn!(
                "frontend exited with unexpected code {other}; keeping the service and connection running"
            );
            FrontendExit::KeepService
        }
        None => {
            log::warn!(
                "frontend terminated without an exit code; keeping the service and connection running"
            );
            FrontendExit::KeepService
        }
    }
}

#[cfg(feature = "gpui")]
fn run_gpui_frontend() -> Result<FrontendExit, LanMouseError> {
    let frontend = gpui_frontend_path()?;
    log::info!("launching GPUI frontend: {frontend:?}");
    let status = std::process::Command::new(&frontend)
        .env(
            "LAN_MOUSE_LOCAL_COMMIT",
            String::from_utf8_lossy(&config::local_commit()).to_string(),
        )
        .status()?;
    Ok(classify_frontend_exit(status.code()))
}

#[cfg(feature = "gpui")]
fn gpui_frontend_path() -> Result<std::path::PathBuf, std::io::Error> {
    if let Some(path) = std::env::var_os("LAN_MOUSE_GPUI") {
        let path = std::path::PathBuf::from(path);
        if path.exists() {
            return Ok(path);
        }
    }
    let current = std::env::current_exe()?;
    let name = if cfg!(windows) {
        "lan-mouse-gpui.exe"
    } else {
        "lan-mouse-gpui"
    };
    let path = current.with_file_name(name);
    if path.exists() {
        Ok(path)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "GPUI frontend binary not found at {path:?}; build lan-mouse-gpui or set LAN_MOUSE_GPUI"
            ),
        ))
    }
}

fn run_async<F, E>(f: F) -> Result<(), LanMouseError>
where
    F: Future<Output = Result<(), E>>,
    LanMouseError: From<E>,
{
    // create single threaded tokio runtime
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;

    // run async event loop
    let local = LocalSet::new();
    let result = runtime.block_on(local.run_until(f));
    // Local tasks still pending (the logind sleep watcher) are dropped with
    // the set: inside the runtime, because a drop may spawn (a zbus signal
    // stream spawns its D-Bus unsubscribe) and spawning outside one panics.
    {
        let _context = runtime.enter();
        drop(local);
    }
    Ok(result?)
}

#[cfg(feature = "gpui")]
fn start_service() -> Result<Child, io::Error> {
    let mut command = process::Command::new(std::env::current_exe()?);
    command.args(std::env::args().skip(1)).arg("daemon");
    // The daemon must never flash a console window on Windows.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command.spawn()
}

/// Sets the process DPI awareness to per-monitor v2 on Windows.
///
/// `lan-mouse --daemon` and the CLI commands never open a window, so no
/// toolkit sets it for them. `GetDpiForMonitor` reports the real scale only for a
/// per-monitor aware process, and the input backends need it to convert
/// between physical pixels and the logical motion carried on the wire.
fn enable_per_monitor_dpi_awareness() {
    #[cfg(windows)]
    {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
        };
        // Fails with ERROR_ACCESS_DENIED when the process is already aware
        // (manifest, compatibility settings or a previous call); harmless.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }
}

/// Reattach to the parent console when started from a shell.
///
/// The release build is linked as a GUI subsystem executable, which has no
/// console of its own; without this, running `lan-mouse cli` from a terminal
/// would print nothing.
fn attach_parent_console() {
    #[cfg(windows)]
    {
        if std::env::args_os().len() > 1 {
            use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
            unsafe {
                // Fails when there is no parent console (Explorer, service,
                // redirected stdio); there is nothing to restore then.
                if AttachConsole(ATTACH_PARENT_PROCESS).is_ok() {
                    restore_console_std_handles();
                }
            }
        }
    }
}

/// Point the process standard handles at the console we just attached to.
///
/// `AttachConsole` attaches the Win32 console, but this GUI-subsystem process
/// can still have absent std handles, so writes through `std::io::stdout`
/// (and the CLI's `println!`) would be discarded. Reopening `CONOUT$` and
/// installing it with `SetStdHandle` makes `lan-mouse doctor --json` and
/// `lan-mouse cli` work when run from a terminal or a pipeline.
///
/// A handle that is already valid is left untouched: when the process was
/// started with its stdout/stderr redirected (`> file`, a pipe,
/// `-RedirectStandardOutput`), `AttachConsole` still succeeds because the
/// parent has a console, and overwriting those handles would throw the
/// redirection away (the file would stay empty and the output would go to the
/// console instead).
#[cfg(windows)]
fn restore_console_std_handles() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };

    unsafe fn handle_is_absent(handle: windows::core::Result<HANDLE>) -> bool {
        match handle {
            Ok(handle) => handle.is_invalid() || handle.0.is_null(),
            Err(_) => true,
        }
    }

    // The opened device files must stay alive for the whole process lifetime:
    // they become the std handles.
    let stdout_absent = unsafe { handle_is_absent(GetStdHandle(STD_OUTPUT_HANDLE)) };
    let stderr_absent = unsafe { handle_is_absent(GetStdHandle(STD_ERROR_HANDLE)) };
    if stdout_absent || stderr_absent {
        if let Ok(file) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
            let handle = HANDLE(file.as_raw_handle() as *mut _);
            std::mem::forget(file);
            unsafe {
                if stdout_absent {
                    let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
                }
                if stderr_absent {
                    let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
                }
            }
        }
    }
    if unsafe { handle_is_absent(GetStdHandle(STD_INPUT_HANDLE)) } {
        if let Ok(file) = std::fs::OpenOptions::new().read(true).open("CONIN$") {
            let handle = HANDLE(file.as_raw_handle() as *mut _);
            std::mem::forget(file);
            unsafe {
                let _ = SetStdHandle(STD_INPUT_HANDLE, handle);
            }
        }
    }
}

async fn run_service(config: Config) -> Result<(), ServiceError> {
    let release_bind = config.release_bind();
    let config_path = config.config_path().to_owned();
    let mut service = Service::new(config).await?;
    // Up and listening: an earlier failed start is no longer the story.
    lan_mouse_ipc::service_files::clear_start_failure();
    log::info!("using config: {config_path:?}");
    log::info!("Press {release_bind:?} to release the mouse");
    service.run().await?;
    log::info!("service exited!");
    Ok(())
}

/// How long the frontend waits for the daemon to exit after SIGINT before
/// killing it.
#[cfg(feature = "gpui")]
const SERVICE_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// Stop the daemon child this process started (if any) without ever blocking
/// the frontend's exit.
///
/// A window close must not hang on a daemon that ignores SIGINT, and the child
/// must be reaped so it does not linger as an orphan (and so its pid cannot be
/// recycled while this process still holds it).
#[cfg(feature = "gpui")]
fn shutdown_service(service: Option<&mut Child>) {
    let Some(service) = service else { return };
    shutdown_service_with_grace(service, SERVICE_SHUTDOWN_GRACE);
}

#[cfg(all(unix, feature = "gpui"))]
fn shutdown_service_with_grace(service: &mut Child, grace: std::time::Duration) {
    use std::time::Instant;

    // The daemon may have exited on its own already (e.g. it failed to bind
    // because another instance owns the IPC socket, or the frontend failed to
    // launch). Never signal a pid we have not reaped yet: a dead child's pid
    // may already belong to an unrelated process.
    match service.try_wait() {
        Ok(Some(_)) | Err(_) => return,
        Ok(None) => {}
    }

    // SAFETY: kill(2) only takes a pid and a signal. The pid is our own child
    // and has not been reaped, so it cannot have been recycled.
    let pid = service.id() as libc::pid_t;
    unsafe {
        libc::kill(pid, libc::SIGINT);
    }

    let start = Instant::now();
    while start.elapsed() < grace {
        match service.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(e) => {
                log::warn!("could not check daemon state: {e}");
                break;
            }
        }
    }
    log::warn!("daemon did not exit within {grace:?}; killing it");
    stop_child(service);
}

#[cfg(all(not(unix), feature = "gpui"))]
fn shutdown_service_with_grace(service: &mut Child, _grace: std::time::Duration) {
    // A Windows console-less child cannot receive our Ctrl-C; terminate it.
    match service.try_wait() {
        Ok(Some(_)) | Err(_) => return,
        Ok(None) => {}
    }
    stop_child(service);
}

#[cfg(feature = "gpui")]
fn stop_child(service: &mut Child) {
    if let Err(e) = service.kill() {
        log::warn!("could not kill daemon: {e}");
    }
    if let Err(e) = service.wait() {
        log::warn!("could not reap daemon: {e}");
    }
}

#[cfg(test)]
mod daemon_args_tests {
    use super::is_daemon_invocation;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn only_the_daemon_records_its_start_failure() {
        assert!(is_daemon_invocation(args(&["daemon"])));
        assert!(is_daemon_invocation(args(&["--port", "4242", "daemon"])));
        assert!(!is_daemon_invocation(args(&[])), "the launcher");
        assert!(!is_daemon_invocation(args(&["cli", "list"])));
        assert!(!is_daemon_invocation(args(&["doctor", "--probe"])));
    }
}

#[cfg(all(test, feature = "gpui"))]
mod frontend_exit_tests {
    use super::*;

    #[test]
    fn a_closed_window_keeps_the_service_running() {
        assert_eq!(
            classify_frontend_exit(Some(lan_mouse_ipc::FRONTEND_EXIT_KEEP_SERVICE)),
            FrontendExit::KeepService,
            "the window-close exit code must leave the daemon alone"
        );
    }

    #[test]
    fn an_explicit_quit_stops_the_service() {
        assert_eq!(
            classify_frontend_exit(Some(lan_mouse_ipc::FRONTEND_EXIT_QUIT)),
            FrontendExit::Quit,
            "only the explicit-quit code may stop the daemon"
        );
    }

    #[test]
    fn a_minimized_or_killed_frontend_keeps_the_service_running() {
        for code in [None, Some(0), Some(1), Some(2)] {
            assert_eq!(
                classify_frontend_exit(code),
                FrontendExit::KeepService,
                "frontend exit {code:?} must not cut the LAN connection"
            );
        }
    }
}

#[cfg(all(test, unix, feature = "gpui"))]
mod shutdown_tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn spawn_sleep() -> Child {
        Command::new("sleep")
            .arg("60")
            .spawn()
            .expect("spawn sleep")
    }

    #[test]
    fn already_exited_child_is_reaped_without_signalling() {
        let mut child = Command::new("true").spawn().expect("spawn true");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(5));
        }
        shutdown_service(Some(&mut child));
        assert!(
            matches!(child.try_wait(), Ok(Some(_))),
            "the child must be reaped"
        );
    }

    #[test]
    fn cooperative_daemon_is_stopped_quickly() {
        let mut child = spawn_sleep();
        let start = Instant::now();
        shutdown_service(Some(&mut child));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "cooperative child took {:?}",
            start.elapsed()
        );
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }

    /// Linux: poll the `SigIgn` mask in `/proc/<pid>/status` (SIGINT is bit
    /// 1). Elsewhere there is no such file; fall back to a fixed wait.
    fn wait_until_sigint_ignored(pid: u32) {
        let status = format!("/proc/{pid}/status");
        let ignores_sigint = || {
            let text = std::fs::read_to_string(&status).ok()?;
            let mask = text.lines().find_map(|l| l.strip_prefix("SigIgn:"))?;
            let mask = u64::from_str_radix(mask.trim(), 16).ok()?;
            Some(mask & (1 << (libc::SIGINT - 1)) != 0)
        };
        if ignores_sigint().is_none() {
            std::thread::sleep(Duration::from_millis(200));
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while ignores_sigint() != Some(true) {
            assert!(Instant::now() < deadline, "the shell never ignored SIGINT");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn stubborn_daemon_is_killed_after_the_grace_period() {
        // SIGINT ignored: the bounded wait must give up and SIGKILL it.
        let mut child = Command::new("sh")
            .args(["-c", "trap '' INT; exec sleep 30"])
            .spawn()
            .expect("spawn sh");
        // Wait until the shell has installed the ignored-SIGINT disposition
        // before we signal it; otherwise the test races the exec and would
        // pass for the wrong reason.
        wait_until_sigint_ignored(child.id());
        let grace = Duration::from_millis(150);
        let start = Instant::now();
        shutdown_service_with_grace(&mut child, grace);
        assert!(
            start.elapsed() >= grace,
            "should have waited the grace period, took {:?}",
            start.elapsed()
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "took too long: {:?}",
            start.elapsed()
        );
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }
}

#[cfg(test)]
mod run_async_tests {
    use std::sync::atomic::{AtomicU8, Ordering};

    use super::run_async;

    /// 0: not dropped yet, 1: dropped inside the runtime, 2: outside it.
    static DROPPED: AtomicU8 = AtomicU8::new(0);

    /// What a zbus `SignalStream` does when dropped: spawn its unsubscribe,
    /// which panics outside a runtime. (tokio catches a panic while it drops
    /// a task, so the test checks the condition rather than the panic.)
    struct SpawnsOnDrop;

    impl Drop for SpawnsOnDrop {
        fn drop(&mut self) {
            let inside = tokio::runtime::Handle::try_current().is_ok();
            DROPPED.store(if inside { 1 } else { 2 }, Ordering::SeqCst);
            if inside {
                tokio::spawn(async {});
            }
        }
    }

    /// A local task still pending when the service returns (the logind
    /// sleep watcher) is dropped inside the runtime, so a drop that spawns
    /// does not panic. Every daemon stop on Linux panicked this way.
    #[test]
    fn a_pending_local_task_is_dropped_inside_the_runtime_at_exit() {
        let result = run_async(async {
            tokio::task::spawn_local(async {
                let _held = SpawnsOnDrop;
                std::future::pending::<()>().await;
            });
            tokio::task::yield_now().await;
            Ok::<(), std::io::Error>(())
        });
        assert!(result.is_ok());
        assert_eq!(
            DROPPED.load(Ordering::SeqCst),
            1,
            "the pending task must be dropped inside the runtime"
        );
    }
}
