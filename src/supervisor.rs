//! Makes sure a service is running for as long as the window is open.
//!
//! The launcher (`lan-mouse` without arguments) starts the daemon and then the
//! window. Deciding once, at launch, was not enough:
//!
//! - a daemon that died (a port Windows reserved at boot, a crash) stayed
//!   dead, and the window kept saying "Connecting…" with every button doing
//!   nothing;
//! - opening Lan Mouse right after quitting it found the old daemon still
//!   shutting down, so no new one was started - and a moment later there was
//!   none at all.
//!
//! The supervisor checks for the whole life of the window: while the daemon
//! it started runs, nothing to do; otherwise, when no service answers, it
//! starts one, waiting longer after each quick failure so a daemon that cannot
//! start is not restarted in a tight loop. The reason a start failed is
//! recorded by the daemon (see `lan_mouse_ipc::service_files`) and shown by
//! the window.
//!
//! Quitting stays a quit: the window asks the service to shut down, the
//! supervisor is stopped as soon as the window exits, and the launcher then
//! stops whatever daemon is in the shared slot - including one the supervisor
//! may have started in between.

use std::{
    io,
    process::{Child, ExitStatus},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

/// How a supervised process ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Exit {
    /// Requested shutdown, or another instance already running.
    Clean,
    /// Error, panic or crash.
    Failed,
}

/// A process the supervisor watches.
pub trait Supervised: Send {
    /// `None` while it runs.
    fn poll_exit(&mut self) -> io::Result<Option<Exit>>;
}

impl Supervised for Child {
    fn poll_exit(&mut self) -> io::Result<Option<Exit>> {
        Ok(self.try_wait()?.map(classify_exit))
    }
}

/// A non-zero exit code is a failure (an error is exit 1, a panic 101). On
/// Unix a crash signal is a failure too, but a plain SIGINT/SIGTERM/SIGKILL is
/// someone stopping the service on purpose.
pub fn classify_exit(status: ExitStatus) -> Exit {
    match status.code() {
        Some(0) => Exit::Clean,
        Some(_) => Exit::Failed,
        None => {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                match status.signal() {
                    Some(
                        libc::SIGSEGV | libc::SIGABRT | libc::SIGBUS | libc::SIGILL | libc::SIGFPE,
                    ) => Exit::Failed,
                    _ => Exit::Clean,
                }
            }
            #[cfg(not(unix))]
            Exit::Clean
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// How often the daemon this process started is checked.
    pub poll: Duration,
    /// How often a service started elsewhere is checked for an answer.
    pub probe: Duration,
    /// Wait between starts; doubled after each start that did not last.
    pub min_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            poll: Duration::from_millis(500),
            probe: Duration::from_secs(2),
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
        }
    }
}

/// Keep a service running until `stop` is signalled or dropped.
///
/// `slot` holds the daemon this process started (if any) and stays shared
/// with the caller, which stops it on quit. `reachable` tells whether some
/// service answers on the IPC endpoint.
pub fn supervise<C: Supervised>(
    slot: &Arc<Mutex<Option<C>>>,
    stop: &mpsc::Receiver<()>,
    mut spawn: impl FnMut() -> io::Result<C>,
    mut reachable: impl FnMut() -> bool,
    policy: Policy,
) {
    let mut backoff = policy.min_backoff;
    let mut started = Instant::now();
    let mut next_start = Instant::now();
    let mut next_probe = Instant::now();
    // Probes in a row that found no service, and whether the daemon this
    // process started is known to be gone.
    let mut misses = 0u32;
    let mut own_gone = false;
    loop {
        match stop.recv_timeout(policy.poll) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => return,
        }
        let now = Instant::now();
        {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(child) = guard.as_mut() {
                match child.poll_exit() {
                    Ok(None) => {
                        // Ran long enough: the next failure starts the
                        // backoff over.
                        if now.duration_since(started) >= policy.max_backoff {
                            backoff = policy.min_backoff;
                        }
                        continue;
                    }
                    Ok(Some(Exit::Clean)) => {
                        log::info!("Lan Mouse service exited cleanly");
                        *guard = None;
                    }
                    Ok(Some(Exit::Failed)) => {
                        log::warn!("Lan Mouse service failed");
                        *guard = None;
                    }
                    Err(e) => {
                        log::warn!("cannot check the Lan Mouse service: {e}");
                        continue;
                    }
                }
                // Look right away whether another service took over.
                own_gone = true;
                next_probe = now;
            }
        }
        if now < next_probe {
            continue;
        }
        if reachable() {
            // Another service answers (already running, or still finishing
            // a start): nothing to start, and a later failure starts fresh.
            backoff = policy.min_backoff;
            misses = 0;
            own_gone = false;
            next_probe = Instant::now() + policy.probe;
            continue;
        }
        next_probe = Instant::now() + policy.probe;
        misses = misses.saturating_add(1);
        // A service started elsewhere (systemd, another launch) may be
        // restarting: one miss is not enough to start a second one. The
        // daemon this process started is known to be gone, so no wait then.
        if !own_gone && misses < 2 {
            continue;
        }
        if now < next_start {
            continue;
        }
        match spawn() {
            Ok(child) => {
                log::info!("no Lan Mouse service answers; started one");
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
                started = Instant::now();
                own_gone = false;
                misses = 0;
            }
            Err(e) => log::warn!("cannot start the Lan Mouse service: {e}"),
        }
        next_start = Instant::now() + backoff;
        backoff = (backoff * 2).min(policy.max_backoff);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        thread,
    };

    /// A fake child that runs for `polls_left` checks and then exits.
    struct Fake {
        polls_left: usize,
        exit: Exit,
    }

    impl Supervised for Fake {
        fn poll_exit(&mut self) -> io::Result<Option<Exit>> {
            if self.polls_left == 0 {
                Ok(Some(self.exit))
            } else {
                self.polls_left -= 1;
                Ok(None)
            }
        }
    }

    fn runs_forever() -> Fake {
        Fake {
            polls_left: usize::MAX,
            exit: Exit::Clean,
        }
    }

    fn exits(exit: Exit) -> Fake {
        Fake {
            polls_left: 0,
            exit,
        }
    }

    fn fast() -> Policy {
        Policy {
            poll: Duration::from_millis(2),
            probe: Duration::from_millis(2),
            min_backoff: Duration::from_millis(5),
            max_backoff: Duration::from_millis(40),
        }
    }

    struct Run {
        slot: Arc<Mutex<Option<Fake>>>,
        spawns: usize,
    }

    /// Supervise `first` until `until` holds (or `settle` passes when
    /// `until` never does), with `next` as the children spawned in order and
    /// `answering` as whether some service answers.
    fn run(
        first: Option<Fake>,
        next: Vec<io::Result<Fake>>,
        answering: Arc<AtomicBool>,
        policy: Policy,
        settle: Duration,
        until: impl Fn(&Arc<Mutex<Option<Fake>>>, usize) -> bool,
    ) -> Run {
        let slot = Arc::new(Mutex::new(first));
        let spawns = Arc::new(AtomicUsize::new(0));
        let (stop_tx, stop_rx) = mpsc::channel();
        let handle = {
            let slot = slot.clone();
            let spawns = spawns.clone();
            let mut next: VecDeque<_> = next.into();
            thread::spawn(move || {
                supervise(
                    &slot,
                    &stop_rx,
                    || {
                        spawns.fetch_add(1, Ordering::SeqCst);
                        next.pop_front().unwrap_or(Ok(runs_forever()))
                    },
                    || answering.load(Ordering::SeqCst),
                    policy,
                )
            })
        };
        let start = Instant::now();
        let deadline = start + Duration::from_secs(5);
        while !until(&slot, spawns.load(Ordering::SeqCst)) {
            if start.elapsed() >= settle && settle > Duration::ZERO {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "supervisor did not get there in time"
            );
            thread::sleep(Duration::from_millis(1));
        }
        drop(stop_tx);
        handle.join().expect("supervisor thread");
        let spawns = spawns.load(Ordering::SeqCst);
        Run { slot, spawns }
    }

    fn answering(yes: bool) -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(yes))
    }

    const NEVER: fn(&Arc<Mutex<Option<Fake>>>, usize) -> bool = |_, _| false;
    const SETTLE: Duration = Duration::from_millis(100);

    #[test]
    fn a_service_that_failed_at_startup_is_started_again() {
        let r = run(
            Some(exits(Exit::Failed)),
            vec![],
            answering(false),
            fast(),
            Duration::ZERO,
            |slot, spawns| spawns == 1 && slot.lock().unwrap().is_some(),
        );
        assert_eq!(r.spawns, 1);
        assert!(r.slot.lock().unwrap().is_some(), "handed back for shutdown");
    }

    /// Lan Mouse opened right after quitting it: the launcher found the old
    /// service still shutting down and started none; then it was gone.
    #[test]
    fn a_service_that_vanishes_after_launch_is_replaced() {
        let r = run(
            None,
            vec![],
            answering(false),
            fast(),
            Duration::ZERO,
            |slot, spawns| spawns == 1 && slot.lock().unwrap().is_some(),
        );
        assert_eq!(r.spawns, 1);
    }

    /// A service started elsewhere (systemd) restarting misses one probe:
    /// that must not start a second service next to it.
    #[test]
    fn one_missed_probe_of_a_service_started_elsewhere_starts_nothing() {
        let slot: Arc<Mutex<Option<Fake>>> = Arc::new(Mutex::new(None));
        let (stop_tx, stop_rx) = mpsc::channel();
        let probes = Arc::new(AtomicUsize::new(0));
        let spawns = Arc::new(AtomicUsize::new(0));
        let handle = {
            let (slot, probes, spawns) = (slot.clone(), probes.clone(), spawns.clone());
            thread::spawn(move || {
                supervise(
                    &slot,
                    &stop_rx,
                    || {
                        spawns.fetch_add(1, Ordering::SeqCst);
                        Ok(runs_forever())
                    },
                    // answers, misses once, then answers again
                    || probes.fetch_add(1, Ordering::SeqCst) != 1,
                    fast(),
                )
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while probes.load(Ordering::SeqCst) < 10 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        drop(stop_tx);
        handle.join().unwrap();
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_service_started_elsewhere_that_answers_is_left_alone() {
        let r = run(None, vec![], answering(true), fast(), SETTLE, NEVER);
        assert_eq!(r.spawns, 0);
        assert!(r.slot.lock().unwrap().is_none());
    }

    /// The daemon this process started exits cleanly because another service
    /// already runs: nothing to start while that one answers.
    #[test]
    fn a_clean_exit_with_another_service_answering_starts_nothing() {
        let r = run(
            Some(exits(Exit::Clean)),
            vec![],
            answering(true),
            fast(),
            SETTLE,
            NEVER,
        );
        assert_eq!(r.spawns, 0);
    }

    /// While the window is open there is always a service: one that stopped
    /// cleanly and left nothing answering is started again.
    #[test]
    fn a_clean_exit_with_nothing_answering_starts_a_service() {
        let r = run(
            Some(exits(Exit::Clean)),
            vec![],
            answering(false),
            fast(),
            Duration::ZERO,
            |slot, spawns| spawns == 1 && slot.lock().unwrap().is_some(),
        );
        assert_eq!(r.spawns, 1);
    }

    #[test]
    fn a_running_child_is_not_probed_or_replaced() {
        let r = run(
            Some(runs_forever()),
            vec![],
            answering(false),
            fast(),
            SETTLE,
            NEVER,
        );
        assert_eq!(
            r.spawns, 0,
            "the own daemon is starting; never start a second one"
        );
    }

    #[test]
    fn repeated_failures_back_off_instead_of_looping() {
        let policy = Policy {
            poll: Duration::from_millis(1),
            probe: Duration::from_millis(1),
            min_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(80),
        };
        let failing = || Ok(exits(Exit::Failed));
        let start = Instant::now();
        let r = run(
            Some(exits(Exit::Failed)),
            vec![failing(), failing(), failing(), failing(), failing()],
            answering(false),
            policy,
            Duration::ZERO,
            |_, spawns| spawns >= 5,
        );
        assert!(r.spawns >= 5);
        // Before the 5th start: 20 + 40 + 80 + 80 ms of waiting at least.
        assert!(
            start.elapsed() >= Duration::from_millis(200),
            "restarted too fast: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_failing_spawn_is_retried() {
        let r = run(
            Some(exits(Exit::Failed)),
            vec![Err(io::Error::other("exe missing during an update"))],
            answering(false),
            fast(),
            Duration::ZERO,
            |slot, spawns| spawns >= 2 && slot.lock().unwrap().is_some(),
        );
        assert_eq!(r.spawns, 2);
    }

    #[test]
    fn stopping_ends_the_supervisor_and_keeps_the_running_child() {
        let r = run(
            Some(runs_forever()),
            vec![],
            answering(false),
            fast(),
            Duration::ZERO,
            |_, _| true,
        );
        assert_eq!(r.spawns, 0);
        assert!(
            r.slot.lock().unwrap().is_some(),
            "the caller stops it on quit"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exit_statuses_are_classified() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(classify_exit(ExitStatus::from_raw(0)), Exit::Clean);
        assert_eq!(classify_exit(ExitStatus::from_raw(1 << 8)), Exit::Failed);
        assert_eq!(
            classify_exit(ExitStatus::from_raw(101 << 8)),
            Exit::Failed,
            "panic"
        );
        assert_eq!(
            classify_exit(ExitStatus::from_raw(libc::SIGSEGV)),
            Exit::Failed
        );
        assert_eq!(
            classify_exit(ExitStatus::from_raw(libc::SIGTERM)),
            Exit::Clean
        );
    }

    #[cfg(windows)]
    #[test]
    fn exit_statuses_are_classified() {
        use std::os::windows::process::ExitStatusExt;
        assert_eq!(classify_exit(ExitStatus::from_raw(0)), Exit::Clean);
        assert_eq!(classify_exit(ExitStatus::from_raw(1)), Exit::Failed);
        assert_eq!(
            classify_exit(ExitStatus::from_raw(101)),
            Exit::Failed,
            "panic"
        );
    }

    /// Real processes, end to end through `std::process::Child`: a daemon
    /// stand-in that exits with an error is replaced.
    #[cfg(unix)]
    #[test]
    fn a_real_failing_process_is_restarted() {
        use std::process::Command;
        let slot = Arc::new(Mutex::new(Some(
            Command::new("sh")
                .args(["-c", "exit 1"])
                .spawn()
                .expect("spawn"),
        )));
        let (stop_tx, stop_rx) = mpsc::channel();
        let spawned = Arc::new(AtomicUsize::new(0));
        let handle = {
            let slot = slot.clone();
            let spawned = spawned.clone();
            thread::spawn(move || {
                supervise(
                    &slot,
                    &stop_rx,
                    || {
                        spawned.fetch_add(1, Ordering::SeqCst);
                        Command::new("sleep").arg("30").spawn()
                    },
                    || false,
                    fast(),
                )
            })
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while spawned.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "the failed process was not restarted"
            );
            thread::sleep(Duration::from_millis(5));
        }
        drop(stop_tx);
        handle.join().unwrap();
        let mut child = slot.lock().unwrap().take().expect("restarted child");
        let _ = child.kill();
        let _ = child.wait();
    }
}
