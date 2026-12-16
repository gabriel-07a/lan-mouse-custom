//! Notice that this machine suspends, so no link comes back by itself after
//! the lid opens, and that it shuts down, so the peer shows it disconnected
//! instead of dialing a PC that is off.
//!
//! A shutdown, reboot or logoff the OS announces (logind
//! `PrepareForShutdown` on Linux, `WM_ENDSESSION` on Windows) is handled like
//! an announced suspend: every peer is disconnected while the network is
//! still up. A plain service restart (update, `systemctl restart`) is not a
//! shutdown and still reconnects by itself.
//!
//! Two ways, on every OS:
//!
//! - **Announced** ([`SleepNotice::GoingToSleep`]): the OS says it is about
//!   to sleep (logind `PrepareForSleep` on Linux, `PBT_APMSUSPEND` on
//!   Windows). The network is still up, so the service disconnects every peer
//!   like the Disconnect button: the peer receives `AuthRevoke`, deactivates
//!   its own entry and does not redial either. Connect on either PC brings
//!   the link back.
//! - **Noticed on waking** ([`WakeDetector`]): with no announcement (another
//!   OS, logind missing, the notice lost) the clocks show the jump afterwards.
//!   The links are already dead and a revoke cannot reach the peer, so the
//!   service also refuses the peer's redials until the local user clicks
//!   Connect.

use std::{
    future,
    time::{Duration, Instant},
};

use tokio::sync::{mpsc, oneshot};

/// The system is about to sleep or shut down. The service answers with
/// [`Self::done`] once its links are closed; the OS waits for that (bounded).
pub(crate) struct GoingToSleep {
    done: oneshot::Sender<()>,
}

impl GoingToSleep {
    pub(crate) fn new() -> (Self, oneshot::Receiver<()>) {
        let (done, rx) = oneshot::channel();
        (Self { done }, rx)
    }

    pub(crate) fn done(self) {
        let _ = self.done.send(());
    }
}

pub(crate) enum SleepNotice {
    /// the OS announced the suspend
    GoingToSleep(GoingToSleep),
    /// the OS announced a shutdown, reboot or logoff
    ShuttingDown(GoingToSleep),
    /// the PC slept without an announcement. In production the service's own
    /// [`WakeDetector`] notices it; the desk simulator (unix tests only) sends
    /// this instead.
    #[cfg_attr(not(all(test, unix)), allow(dead_code))]
    WokeUnannounced,
}

pub(crate) type SleepEvents = mpsc::Receiver<SleepNotice>;

/// The next sleep notice; pending forever without a watcher (or once it
/// stopped).
pub(crate) async fn next(events: &mut Option<SleepEvents>) -> SleepNotice {
    if let Some(rx) = events {
        if let Some(event) = rx.recv().await {
            return event;
        }
        *events = None;
    }
    future::pending().await
}

/// Start watching the OS for announced suspends and shutdowns, where it can
/// tell.
pub(crate) fn watch() -> Option<SleepEvents> {
    #[cfg(target_os = "linux")]
    {
        let (tx, rx) = mpsc::channel(1);
        tokio::task::spawn_local(logind::run(tx));
        Some(rx)
    }
    #[cfg(windows)]
    {
        let (tx, rx) = mpsc::channel(1);
        let shutdown = windows_session::watch(tx.clone());
        (windows_power::register(tx) || shutdown).then_some(rx)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

/// How often [`WakeDetector::check`] runs.
pub(crate) const WAKE_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// A gap this much longer than the check interval is a sleep. A live event
/// loop never stalls this long; a short NTP correction stays below it.
const SLEPT_THRESHOLD: Duration = Duration::from_secs(15);

/// Notices afterwards that the PC slept, from two clocks read every
/// [`WAKE_CHECK_INTERVAL`]: the monotonic one (`Instant`; stops while
/// suspended on Linux and macOS, keeps counting on Windows) and one that
/// always counts the sleep (`CLOCK_BOOTTIME` on Linux, the wall clock
/// elsewhere). Either running far ahead of the interval means the process
/// was frozen.
#[derive(Default)]
pub(crate) struct WakeDetector {
    last: Option<(Instant, Duration)>,
}

impl WakeDetector {
    /// How long the PC slept since the previous check, if it did.
    pub(crate) fn check(&mut self) -> Option<Duration> {
        let now = (Instant::now(), with_sleep_clock());
        let slept = self.last.and_then(|(mono, with_sleep)| {
            slept_for(
                now.0.saturating_duration_since(mono),
                now.1.saturating_sub(with_sleep),
            )
        });
        self.last = Some(now);
        slept
    }
}

/// Time asleep between two checks, from the elapsed time on the monotonic
/// clock and on the clock that counts the sleep.
fn slept_for(monotonic: Duration, with_sleep: Duration) -> Option<Duration> {
    let gap = monotonic
        .max(with_sleep)
        .saturating_sub(WAKE_CHECK_INTERVAL);
    (gap > SLEPT_THRESHOLD).then_some(gap)
}

#[cfg(target_os = "linux")]
fn with_sleep_clock() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
        return wall_clock();
    }
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

#[cfg(not(target_os = "linux"))]
fn with_sleep_clock() -> Duration {
    wall_clock()
}

fn wall_clock() -> Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
mod logind {
    use std::time::Duration;

    use futures::StreamExt;
    use tokio::sync::mpsc;
    use zbus::zvariant::OwnedFd;

    use super::{GoingToSleep, SleepNotice};

    /// Longest the service may take to close its links.
    const SERVICE_DEADLINE: Duration = Duration::from_secs(2);
    /// The revokes are queued to the connection tasks: give them this long to
    /// reach the wire before the network goes down.
    const FLUSH: Duration = Duration::from_millis(400);

    pub(super) async fn run(tx: mpsc::Sender<SleepNotice>) {
        if let Err(e) = watch(&tx).await {
            log::warn!(
                "not watching logind for system sleep ({e}); a suspend is noticed on waking instead"
            );
        }
    }

    async fn watch(tx: &mpsc::Sender<SleepNotice>) -> zbus::Result<()> {
        let conn = zbus::Connection::system().await?;
        let manager = zbus::Proxy::new(
            &conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
        )
        .await?;
        let mut sleep_signals = manager.receive_signal("PrepareForSleep").await?;
        let mut shutdown_signals = manager.receive_signal("PrepareForShutdown").await?;
        let mut sleep_inhibitor = inhibit(&manager, Kind::Sleep).await;
        let mut shutdown_inhibitor = inhibit(&manager, Kind::Shutdown).await;
        log::info!(
            "watching for system sleep and shutdown: links close before either and stay closed"
        );
        loop {
            let (kind, message) = tokio::select! {
                message = sleep_signals.next() => (Kind::Sleep, message),
                message = shutdown_signals.next() => (Kind::Shutdown, message),
            };
            let Some(message) = message else { break };
            let starting: bool = message.body().deserialize()?;
            let inhibitor = match kind {
                Kind::Sleep => &mut sleep_inhibitor,
                Kind::Shutdown => &mut shutdown_inhibitor,
            };
            if !starting {
                match kind {
                    Kind::Sleep => log::info!(
                        "system woke up: peers stay disconnected until Connect is clicked"
                    ),
                    Kind::Shutdown => log::info!("system shutdown cancelled"),
                }
                *inhibitor = inhibit(&manager, kind).await;
                continue;
            }
            let (event, done) = GoingToSleep::new();
            let notice = match kind {
                Kind::Sleep => {
                    log::info!("system is going to sleep: disconnecting every peer");
                    SleepNotice::GoingToSleep(event)
                }
                Kind::Shutdown => {
                    log::info!("system is shutting down: disconnecting every peer");
                    SleepNotice::ShuttingDown(event)
                }
            };
            if tx.send(notice).await.is_err() {
                break;
            }
            let _ = tokio::time::timeout(SERVICE_DEADLINE, done).await;
            tokio::time::sleep(FLUSH).await;
            // let the sleep or shutdown proceed
            drop(inhibitor.take());
        }
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum Kind {
        Sleep,
        Shutdown,
    }

    /// A delay inhibitor: logind holds the sleep or shutdown (at most its
    /// `InhibitDelayMaxSec`) until the descriptor is closed.
    async fn inhibit(manager: &zbus::Proxy<'_>, kind: Kind) -> Option<OwnedFd> {
        let (what, why) = match kind {
            Kind::Sleep => ("sleep", "Disconnect peers before sleeping"),
            Kind::Shutdown => ("shutdown", "Disconnect peers before shutting down"),
        };
        match manager
            .call::<_, _, OwnedFd>("Inhibit", &(what, "Lan Mouse", why, "delay"))
            .await
        {
            Ok(fd) => Some(fd),
            Err(e) => {
                log::warn!("could not delay system {what} ({e}); a peer may miss the disconnect");
                None
            }
        }
    }
}

#[cfg(windows)]
mod windows_power {
    use std::{
        ffi::c_void,
        time::{Duration, Instant},
    };

    use tokio::sync::{mpsc, oneshot::error::TryRecvError};
    use windows::Win32::{
        Foundation::{ERROR_SUCCESS, HANDLE},
        System::Power::{
            DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
        },
        UI::WindowsAndMessaging::{DEVICE_NOTIFY_CALLBACK, PBT_APMRESUMEAUTOMATIC, PBT_APMSUSPEND},
    };

    use super::{GoingToSleep, SleepNotice};

    /// Windows gives a suspend notification about 2 s; the service and the
    /// revoke flush must fit in it.
    const SERVICE_DEADLINE: Duration = Duration::from_millis(1200);
    const FLUSH: Duration = Duration::from_millis(400);

    /// Subscribe to suspend/resume notifications (works without a window and
    /// from a service). The subscription lives as long as the process.
    pub(super) fn register(tx: mpsc::Sender<SleepNotice>) -> bool {
        // Leaked on purpose: Windows calls back with this context until exit.
        let context = Box::into_raw(Box::new(tx)) as *mut c_void;
        let params = Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
            Callback: Some(on_power_event),
            Context: context,
        }));
        let mut registration: *mut c_void = std::ptr::null_mut();
        // SAFETY: `params` and its context stay valid for the process
        // lifetime; `registration` is a valid out pointer.
        let result = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS as *mut c_void),
                &mut registration,
            )
        };
        if result == ERROR_SUCCESS {
            log::info!("watching for system sleep: links close before a suspend and stay closed");
            true
        } else {
            log::warn!(
                "could not subscribe to suspend notifications ({result:?}); a suspend is noticed on waking instead"
            );
            false
        }
    }

    /// The call Windows makes to the subscription.
    #[cfg(test)]
    pub(super) fn notify_for_test(tx: &mpsc::Sender<SleepNotice>, kind: u32) {
        // SAFETY: `tx` is what `register` passes as the context.
        unsafe { on_power_event(std::ptr::from_ref(tx).cast(), kind, std::ptr::null()) };
    }

    /// Runs on a system thread. Blocks (bounded) until the service closed
    /// its links, because Windows suspends as soon as this returns.
    unsafe extern "system" fn on_power_event(
        context: *const c_void,
        kind: u32,
        _setting: *const c_void,
    ) -> u32 {
        // SAFETY: the context is the leaked sender from `register`.
        let tx = unsafe { &*(context as *const mpsc::Sender<SleepNotice>) };
        match kind {
            PBT_APMSUSPEND => {
                log::info!("system is going to sleep: disconnecting every peer");
                let (event, mut done) = GoingToSleep::new();
                if tx.try_send(SleepNotice::GoingToSleep(event)).is_ok() {
                    let deadline = Instant::now() + SERVICE_DEADLINE;
                    while Instant::now() < deadline {
                        match done.try_recv() {
                            Err(TryRecvError::Empty) => {
                                std::thread::sleep(Duration::from_millis(10))
                            }
                            _ => break,
                        }
                    }
                    std::thread::sleep(FLUSH);
                }
            }
            PBT_APMRESUMEAUTOMATIC => {
                log::info!("system woke up: peers stay disconnected until Connect is clicked");
            }
            _ => {}
        }
        ERROR_SUCCESS.0
    }
}

/// Shutdown, reboot and logoff on Windows. The daemon has no window and no
/// console, so it would only learn about them when it is killed: a hidden
/// top-level window receives `WM_QUERYENDSESSION` / `WM_ENDSESSION` (a
/// message-only window does not).
#[cfg(windows)]
mod windows_session {
    use std::{
        sync::OnceLock,
        time::{Duration, Instant},
    };

    use tokio::sync::{mpsc, oneshot::error::TryRecvError};
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, WPARAM},
            UI::WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG,
                RegisterClassW, TranslateMessage, WINDOW_STYLE, WM_ENDSESSION, WM_QUERYENDSESSION,
                WNDCLASSW,
            },
        },
        core::w,
    };

    use super::{GoingToSleep, SleepNotice};

    /// Windows kills an application about 5 s after `WM_ENDSESSION`; the
    /// service and the revoke flush must fit well inside it.
    const SERVICE_DEADLINE: Duration = Duration::from_millis(2000);
    const FLUSH: Duration = Duration::from_millis(400);

    static TX: OnceLock<mpsc::Sender<SleepNotice>> = OnceLock::new();

    /// Start the window thread. Returns whether it could start.
    pub(super) fn watch(tx: mpsc::Sender<SleepNotice>) -> bool {
        if TX.set(tx).is_err() {
            return true;
        }
        let spawned = std::thread::Builder::new()
            .name("lan-mouse-session-watch".into())
            .spawn(run);
        if let Err(e) = spawned {
            log::warn!("could not watch for system shutdown ({e}); a peer keeps dialing this PC");
            return false;
        }
        true
    }

    fn run() {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            lpszClassName: w!("lan-mouse-session-window-class"),
            ..Default::default()
        };
        // SAFETY: `class` is a valid window class with a static name.
        if unsafe { RegisterClassW(&class) } == 0 {
            log::warn!(
                "could not watch for system shutdown (RegisterClassW: {}); a peer keeps dialing this PC",
                std::io::Error::last_os_error()
            );
            return;
        }
        // Top-level and never shown: only such a window receives the end of
        // session messages.
        // SAFETY: the class was registered above; no parent, menu or param.
        let created = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("lan-mouse-session-window-class"),
                w!("lan-mouse-session-window"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        };
        if let Err(e) = created {
            log::warn!("could not watch for system shutdown ({e}); a peer keeps dialing this PC");
            return;
        }
        log::info!("watching for system shutdown: links close before it");
        let mut msg = MSG::default();
        // SAFETY: `msg` is a valid out pointer; the loop serves this thread's
        // window until the process exits.
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            // Never block a shutdown.
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => {
                // wParam is FALSE when the shutdown was cancelled.
                if wparam.0 != 0 {
                    disconnect_peers();
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Blocks (bounded) until the service closed its links: the process may
    /// be terminated as soon as `WM_ENDSESSION` returns.
    fn disconnect_peers() {
        let Some(tx) = TX.get() else { return };
        log::info!("system is shutting down: disconnecting every peer");
        let (event, mut done) = GoingToSleep::new();
        if tx.try_send(SleepNotice::ShuttingDown(event)).is_err() {
            return;
        }
        let deadline = Instant::now() + SERVICE_DEADLINE;
        while Instant::now() < deadline {
            match done.try_recv() {
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(10)),
                _ => break,
            }
        }
        std::thread::sleep(FLUSH);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_on_time_check_is_no_sleep() {
        assert_eq!(slept_for(WAKE_CHECK_INTERVAL, WAKE_CHECK_INTERVAL), None);
    }

    #[test]
    fn a_short_stall_or_clock_correction_is_no_sleep() {
        assert_eq!(
            slept_for(Duration::from_secs(3), Duration::from_secs(10)),
            None
        );
    }

    #[test]
    fn the_clock_counting_the_sleep_running_ahead_is_a_sleep() {
        // Linux/macOS: the monotonic clock stopped while suspended
        assert_eq!(
            slept_for(WAKE_CHECK_INTERVAL, Duration::from_secs(241)),
            Some(Duration::from_secs(240))
        );
    }

    #[test]
    fn a_late_monotonic_check_is_a_sleep() {
        // Windows: the monotonic clock kept counting through the suspend
        assert_eq!(
            slept_for(Duration::from_secs(61), Duration::from_secs(61)),
            Some(Duration::from_secs(60))
        );
    }

    /// Runs the OS's call on a thread of its own, as Windows does, while this
    /// one answers like the service. Returns what arrived and how long the
    /// call held the OS back.
    #[cfg(windows)]
    fn answer(
        rx: &mut SleepEvents,
        call: impl FnOnce() + Send + 'static,
    ) -> (Option<SleepNotice>, Duration) {
        let start = Instant::now();
        let os = std::thread::spawn(move || {
            call();
            start.elapsed()
        });
        let notice = loop {
            match rx.try_recv() {
                Ok(notice) => break Some(notice),
                Err(_) if os.is_finished() => break None,
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        let notice = notice.map(|notice| match notice {
            SleepNotice::GoingToSleep(event) => {
                // the links take a moment to close, and the OS waits for it
                std::thread::sleep(Duration::from_millis(300));
                event.done();
                SleepNotice::GoingToSleep(GoingToSleep::new().0)
            }
            SleepNotice::ShuttingDown(event) => {
                std::thread::sleep(Duration::from_millis(300));
                event.done();
                SleepNotice::ShuttingDown(GoingToSleep::new().0)
            }
            other => other,
        });
        (notice, os.join().expect("the call"))
    }

    /// Windows accepts the subscription, and a suspend waits for the links to
    /// close, but not for a service that hangs.
    #[cfg(windows)]
    #[test]
    fn a_windows_suspend_waits_for_the_links_to_close() {
        use windows::Win32::UI::WindowsAndMessaging::{
            PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND,
        };

        let (tx, mut rx) = mpsc::channel(1);
        assert!(windows_power::register(tx.clone()), "not subscribed");

        let notify = move |kind| windows_power::notify_for_test(&tx, kind);
        let suspend = notify.clone();
        let (notice, held) = answer(&mut rx, move || suspend(PBT_APMSUSPEND));
        assert!(matches!(notice, Some(SleepNotice::GoingToSleep(_))));
        assert!(held >= Duration::from_millis(300), "too early: {held:?}");
        assert!(held < Duration::from_secs(2), "too long: {held:?}");

        for kind in [PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND] {
            let wake = notify.clone();
            let (notice, _) = answer(&mut rx, move || wake(kind));
            assert!(notice.is_none(), "waking is no suspend");
        }

        // nobody answers
        let start = Instant::now();
        notify(PBT_APMSUSPEND);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    /// The real messages Windows sends at the end of a session, to the real
    /// window: asking never blocks the shutdown, a cancelled one changes
    /// nothing, and a certain one waits for the links to close.
    #[cfg(windows)]
    #[test]
    fn a_windows_shutdown_waits_for_the_links_to_close() {
        use windows::{
            Win32::{
                Foundation::{LPARAM, WPARAM},
                UI::WindowsAndMessaging::{
                    FindWindowW, SendMessageW, WM_ENDSESSION, WM_QUERYENDSESSION,
                },
            },
            core::w,
        };

        fn send(message: u32, ending: bool) -> isize {
            // SAFETY: a window of this process, found by its class.
            unsafe {
                let window = FindWindowW(w!("lan-mouse-session-window-class"), None)
                    .expect("the hidden window");
                SendMessageW(
                    window,
                    message,
                    Some(WPARAM(usize::from(ending))),
                    Some(LPARAM(0)),
                )
                .0
            }
        }

        let (tx, mut rx) = mpsc::channel(1);
        assert!(windows_session::watch(tx), "not watching");
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: no pointers but the static class name.
        while unsafe { FindWindowW(w!("lan-mouse-session-window-class"), None) }.is_err() {
            assert!(Instant::now() < deadline, "the window never appeared");
            std::thread::sleep(Duration::from_millis(10));
        }

        let (notice, _) = answer(&mut rx, || {
            assert_eq!(send(WM_QUERYENDSESSION, true), 1, "blocks the shutdown");
            send(WM_ENDSESSION, false);
        });
        assert!(notice.is_none(), "a cancelled shutdown disconnected");

        let (notice, held) = answer(&mut rx, || {
            send(WM_ENDSESSION, true);
        });
        assert!(matches!(notice, Some(SleepNotice::ShuttingDown(_))));
        assert!(held >= Duration::from_millis(300), "too early: {held:?}");
        assert!(held < Duration::from_secs(4), "too long: {held:?}");
    }
}
