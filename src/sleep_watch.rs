//! Notice that this machine suspends, so no link comes back by itself after
//! the lid opens.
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

/// The system is about to sleep. The service answers with [`Self::done`]
/// once its links are closed; the sleep waits for that (bounded).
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
    /// the PC slept without an announcement. In production the service's own
    /// [`WakeDetector`] notices it; the desk simulator sends this instead.
    #[cfg_attr(not(test), allow(dead_code))]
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

/// Start watching the OS for announced suspends, where it can tell.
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
        windows_power::register(tx).then_some(rx)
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
        let mut signals = manager.receive_signal("PrepareForSleep").await?;
        let mut inhibitor = inhibit(&manager).await;
        log::info!("watching for system sleep: links close before a suspend and stay closed");
        while let Some(message) = signals.next().await {
            let starting: bool = message.body().deserialize()?;
            if starting {
                log::info!("system is going to sleep: disconnecting every peer");
                let (event, done) = GoingToSleep::new();
                if tx.send(SleepNotice::GoingToSleep(event)).await.is_err() {
                    break;
                }
                let _ = tokio::time::timeout(SERVICE_DEADLINE, done).await;
                tokio::time::sleep(FLUSH).await;
                // let the sleep proceed
                drop(inhibitor.take());
            } else {
                log::info!("system woke up: peers stay disconnected until Connect is clicked");
                inhibitor = inhibit(&manager).await;
            }
        }
        Ok(())
    }

    /// A delay inhibitor: logind holds the sleep (at most its
    /// `InhibitDelayMaxSec`) until the descriptor is closed.
    async fn inhibit(manager: &zbus::Proxy<'_>) -> Option<OwnedFd> {
        match manager
            .call::<_, _, OwnedFd>(
                "Inhibit",
                &(
                    "sleep",
                    "Lan Mouse",
                    "Disconnect peers before sleeping",
                    "delay",
                ),
            )
            .await
        {
            Ok(fd) => Some(fd),
            Err(e) => {
                log::warn!("could not delay system sleep ({e}); a peer may miss the disconnect");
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
}
