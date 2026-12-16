//! End-to-end tests of the libei backend against a real GNOME Shell.
//!
//! Run through `scripts/gnome-headless.sh --test`, which starts a throwaway
//! headless GNOME Shell (Ubuntu mode, auto-hiding dock) and a probe extension
//! that reports the pointer and the dock state. Without that session
//! (`LAN_MOUSE_TEST_PROBE` unset) every test returns immediately, so a plain
//! `cargo test` stays hermetic.
//!
//! The EIS socket comes straight from Mutter's `org.gnome.Mutter.RemoteDesktop`
//! D-Bus API (what the RemoteDesktop portal uses underneath), so no consent
//! dialog is involved; everything after the socket is the shipping backend.
#![cfg(all(unix, not(target_os = "macos")))]

use std::{collections::HashMap, os::fd::OwnedFd, path::PathBuf, time::Duration};

use input_emulation::{InputEmulation, PointerEdge};
use input_event::{Event, PointerEvent};
use zbus::zvariant::{self, OwnedObjectPath};

const MUTTER_RD: &str = "org.gnome.Mutter.RemoteDesktop";
const MUTTER_RD_PATH: &str = "/org/gnome/Mutter/RemoteDesktop";
const MUTTER_RD_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";

/// Dock states as ubuntu-dock numbers them (`docking.js` `State`).
const DOCK_HIDDEN: i64 = 0;
const DOCK_SHOWING: i64 = 1;
const DOCK_SHOWN: i64 = 2;

fn probe_path() -> Option<PathBuf> {
    std::env::var_os("LAN_MOUSE_TEST_PROBE").map(PathBuf::from)
}

#[derive(Debug, Clone, Copy)]
struct Probe {
    x: i64,
    y: i64,
    /// modifiers and buttons the shell has down (`Clutter.ModifierType`)
    mods: i64,
    /// primary monitor (the one with the dock): origin and size
    mx: i64,
    my: i64,
    width: i64,
    height: i64,
    dock: i64,
}

/// The probe file is flat JSON written by the test extension.
fn read_probe() -> Option<Probe> {
    let text = std::fs::read_to_string(probe_path()?).ok()?;
    let field = |key: &str| -> Option<i64> {
        let pattern = format!("\"{key}\":");
        let start = text.find(&pattern)? + pattern.len();
        let rest = &text[start..];
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        rest[..end].trim().parse::<f64>().ok().map(|v| v as i64)
    };
    Some(Probe {
        x: field("x")?,
        y: field("y")?,
        mods: field("mods")?,
        mx: field("mx")?,
        my: field("my")?,
        width: field("width")?,
        height: field("height")?,
        dock: field("dock")?,
    })
}

async fn wait_probe(what: &str, within: Duration, ok: impl Fn(&Probe) -> bool) -> Probe {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if let Some(probe) = read_probe() {
            if ok(&probe) {
                return probe;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for {what}; last probe: {probe:?}");
            }
        } else if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for {what}; no probe file");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A Mutter remote-desktop session and its EIS socket (pointer + keyboard).
async fn mutter_eis() -> (zbus::Connection, OwnedObjectPath, OwnedFd) {
    let bus = zbus::Connection::session().await.expect("session bus");
    let reply = bus
        .call_method(
            Some(MUTTER_RD),
            MUTTER_RD_PATH,
            Some(MUTTER_RD),
            "CreateSession",
            &(),
        )
        .await
        .expect("Mutter RemoteDesktop.CreateSession");
    let session: OwnedObjectPath = reply.body().deserialize().expect("session path");
    bus.call_method(
        Some(MUTTER_RD),
        session.as_str(),
        Some(MUTTER_RD_SESSION),
        "Start",
        &(),
    )
    .await
    .expect("RemoteDesktop.Session.Start");
    let mut options: HashMap<&str, zvariant::Value> = HashMap::new();
    // keyboard (1) | pointer (2)
    options.insert("device-types", zvariant::Value::U32(3));
    let reply = bus
        .call_method(
            Some(MUTTER_RD),
            session.as_str(),
            Some(MUTTER_RD_SESSION),
            "ConnectToEIS",
            &(options,),
        )
        .await
        .expect("RemoteDesktop.Session.ConnectToEIS");
    let fd: zvariant::OwnedFd = reply.body().deserialize().expect("EIS fd");
    (bus, session, fd.into())
}

async fn stop(bus: &zbus::Connection, session: &OwnedObjectPath) {
    let _ = bus
        .call_method(
            Some(MUTTER_RD),
            session.as_str(),
            Some(MUTTER_RD_SESSION),
            "Stop",
            &(),
        )
        .await;
}

async fn motion(emulation: &mut InputEmulation, dx: f64, dy: f64) {
    emulation
        .consume(Event::Pointer(PointerEvent::Motion { time: 0, dx, dy }), 0)
        .await
        .expect("inject motion");
}

/// Wait until the backend has its EIS devices (the first motions after the
/// handshake may otherwise be dropped).
async fn wait_devices(emulation: &mut InputEmulation) {
    let before = read_probe().expect("probe");
    for n in 0..200 {
        // both ways: an earlier test may have left the pointer at an edge
        let dx = if n % 20 < 10 { 1.0 } else { -1.0 };
        motion(emulation, dx, 0.0).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        if read_probe().is_some_and(|p| p.x != before.x || p.y != before.y) {
            return;
        }
    }
    panic!("EIS devices never moved the pointer");
}

/// Move the pointer (relative motion, no remote control) to `(x, y)`.
async fn walk_to(emulation: &mut InputEmulation, x: i64, y: i64) {
    for _ in 0..200 {
        let p = read_probe().expect("probe");
        let (dx, dy) = ((x - p.x) as f64, (y - p.y) as f64);
        if dx.abs() < 2.0 && dy.abs() < 2.0 {
            return;
        }
        // One axis at a time: a diagonal step out of a corner next to a
        // missing monitor area is clamped away entirely.
        let step = |d: f64| (d / 2.0).clamp(-40.0, 40.0);
        if dy.abs() >= 2.0 {
            motion(emulation, 0.0, step(dy)).await;
        } else {
            motion(emulation, step(dx), 0.0).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!(
        "could not walk the pointer to ({x}, {y}): {:?}",
        read_probe()
    );
}

/// Regression for "under remote control the Ubuntu Dock does not open unless
/// the cursor is flung at the bottom": a peer drives this screen (absolute
/// tracker armed through the right edge), walks the pointer to the bottom
/// edge and keeps pushing like a user would. The auto-hidden dock has to
/// show, which needs real pressure on Mutter's barrier, not just a pointer
/// clamped onto the last row.
#[tokio::test(flavor = "current_thread")]
async fn pushing_against_the_bottom_edge_under_remote_control_opens_the_dock() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;

            // Setup, outside remote control: the dock starts shown and only
            // auto-hides once the pointer has hovered it and left. Walk over
            // it (bottom centre) and up to the middle of the screen.
            let screen = read_probe().expect("probe");
            let centre_x = screen.mx + screen.width / 2;
            let bottom = screen.my + screen.height - 1;
            walk_to(&mut emulation, centre_x, bottom - 20).await;
            walk_to(&mut emulation, centre_x, screen.my + screen.height / 2).await;
            let start = wait_probe("the dock to auto-hide", Duration::from_secs(10), |p| {
                p.dock == DOCK_HIDDEN
            })
            .await;

            // The peer enters through the right edge of the desktop,
            // mid-height, and walks left onto the dock's monitor (with a
            // second monitor on the right it crosses that one first).
            emulation
                .begin_remote_control(PointerEdge::Right, Some(0.5), true)
                .await;
            // the entry warp, before trusting the probe's x again
            motion(&mut emulation, -1.0, 0.0).await;
            wait_probe(
                "the pointer at the entry edge",
                Duration::from_secs(5),
                |p| p.x > centre_x + 8,
            )
            .await;
            for _ in 0..2000 {
                let p = read_probe().expect("probe");
                if p.x <= centre_x {
                    break;
                }
                motion(&mut emulation, -8.0, 0.0).await;
                tokio::time::sleep(Duration::from_millis(4)).await;
            }
            // Down to the bottom and keep pushing: ~2 s, 10 px per event,
            // well past the 100 px pressure threshold.
            let mut opened = None;
            for i in 0..250 {
                motion(&mut emulation, 0.0, 10.0).await;
                tokio::time::sleep(Duration::from_millis(8)).await;
                if let Some(p) = read_probe() {
                    if matches!(p.dock, DOCK_SHOWING | DOCK_SHOWN) {
                        opened = Some((i, p));
                        break;
                    }
                }
            }
            let last = read_probe().expect("probe");
            emulation.end_remote_control().await;
            emulation.terminate().await;
            stop(&bus, &session).await;

            assert_eq!(
                last.y,
                start.my + start.height - 1,
                "the pointer must reach the bottom row: {last:?}"
            );
            let (events, probe) = opened.unwrap_or_else(|| {
                panic!(
                    "the auto-hidden dock never opened while pushing against the bottom edge \
                     under remote control; last probe: {last:?} (screen {}x{})",
                    start.width, start.height
                )
            });
            eprintln!("dock opened after {events} pushes: {probe:?}");
        })
        .await;
}

/// The cursor-hiding extension's state files, in the headless session's
/// runtime dir.
fn cursor_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("runtime dir")).join("lan-mouse")
}

/// The pointer's x once it has stopped: on a loaded machine the last motions
/// of a walk land after the walk has seen its target.
async fn resting_x() -> i64 {
    let mut x = read_probe().expect("probe").x;
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = read_probe().expect("probe").x;
        if now == x {
            return x;
        }
        x = now;
    }
}

/// Whether the extension reports the cursor hidden (`None`: no status yet).
fn cursor_hidden() -> Option<bool> {
    let status = std::fs::read_to_string(cursor_dir().join("cursor-extension-status")).ok()?;
    if status.contains("tracker=0") {
        return None;
    }
    Some(status.contains("inhibited=1"))
}

async fn wait_cursor(hidden: bool, within: Duration) -> Duration {
    let started = std::time::Instant::now();
    while started.elapsed() < within {
        if cursor_hidden() == Some(hidden) {
            return started.elapsed();
        }
        tokio::time::sleep(Duration::from_micros(200)).await;
    }
    panic!(
        "the cursor did not become {} within {within:?} (status: {:?})",
        if hidden { "hidden" } else { "visible" },
        std::fs::read_to_string(cursor_dir().join("cursor-extension-status"))
    );
}

/// The return hand-off on the Ubuntu side, as the user feels it: the
/// keyboard and mouse come back from the peer (the service parks the cursor
/// with the "return" marker and drops the heartbeat) and the hand keeps
/// moving. The cursor must show with the first movement - not after a poll
/// tick or a distance threshold - and must stay hidden while nothing moves
/// (a border flap must not flash it).
#[tokio::test(flavor = "current_thread")]
async fn the_cursor_reappears_with_the_first_movement_after_a_return() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;
            let screen = read_probe().expect("probe");
            walk_to(
                &mut emulation,
                screen.mx + screen.width / 2,
                screen.my + screen.height / 2,
            )
            .await;

            let dir = cursor_dir();
            std::fs::create_dir_all(&dir).unwrap();
            let heartbeat = dir.join("cursor-hide");
            let park = dir.join("cursor-park");
            let mut hide_delays = Vec::new();
            let mut show_delays = Vec::new();
            // where the pointer is once every motion sent so far has landed
            let mut expected_x = resting_x().await;
            for round in 0..10 {
                // driving the peer: heartbeat, cursor hidden
                std::fs::write(&heartbeat, b"1").unwrap();
                hide_delays.push(wait_cursor(true, Duration::from_secs(2)).await);

                // control comes back: park first, then the heartbeat goes
                std::fs::write(&park, b"return").unwrap();
                std::fs::remove_file(&heartbeat).unwrap();
                tokio::time::sleep(Duration::from_millis(120)).await;
                assert_eq!(
                    cursor_hidden(),
                    Some(true),
                    "round {round}: the cursor showed before the mouse moved"
                );

                // the hand moves: 3 px every 4 ms (a mouse at moderate speed)
                let started = std::time::Instant::now();
                let dx = if round % 2 == 0 { 3 } else { -3 };
                let shown = loop {
                    expected_x += dx;
                    motion(&mut emulation, dx as f64, 0.0).await;
                    let step = std::time::Instant::now();
                    let mut visible = false;
                    while step.elapsed() < Duration::from_millis(4) {
                        if cursor_hidden() == Some(false) {
                            visible = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_micros(200)).await;
                    }
                    if visible {
                        break started.elapsed();
                    }
                    assert!(
                        started.elapsed() < Duration::from_secs(2),
                        "round {round}: the cursor never showed while the mouse moved"
                    );
                };
                show_delays.push(shown);
                // A loaded Mutter applies the last motion late: in the next
                // round it would count as the hand moving after the return.
                wait_probe("the last motion to land", Duration::from_secs(5), |p| {
                    p.x == expected_x
                })
                .await;
                assert!(
                    !park.exists(),
                    "round {round}: the park marker was left behind"
                );
            }
            hide_delays.sort();
            show_delays.sort();
            eprintln!(
                "cursor hide after the heartbeat: median {:?}, worst {:?}",
                hide_delays[hide_delays.len() / 2],
                hide_delays.last().unwrap()
            );
            eprintln!(
                "cursor show after the first movement: median {:?}, worst {:?}",
                show_delays[show_delays.len() / 2],
                show_delays.last().unwrap()
            );
            // The extension's fallback poll runs every 50 ms: a show that
            // waited for it would have a median near 25 ms, so the median is
            // what tells "with the first movement" from "on the next tick".
            // Locally every round is under ~10 ms; a shared CI runner
            // sometimes stalls the whole session for one round (hides too,
            // seen at 145 ms), which must not fail the test - only a lag a
            // hand would feel does.
            let median = show_delays[show_delays.len() / 2];
            assert!(
                median <= Duration::from_millis(15),
                "the cursor took a median {median:?} to reappear after the mouse moved"
            );
            // sorted: all rounds but the one that may have been stalled
            let lagging = show_delays[show_delays.len() - 2];
            assert!(
                lagging <= Duration::from_millis(100),
                "the cursor took {lagging:?} or more to reappear in two rounds"
            );
            stop(&bus, &session).await;
        })
        .await;
}

async fn buttons_held(bus: &zbus::Connection) -> Option<u32> {
    let reply = bus
        .call_method(
            Some("org.gnome.Shell"),
            "/dev/lanmouse/Cursor",
            Some("dev.lanmouse.Cursor"),
            "ButtonsHeld",
            &(),
        )
        .await
        .ok()?;
    reply.body().deserialize().ok()
}

/// The cursor extension tells which mouse buttons are down (the capture
/// portal cannot): a drag reaching the edge must be recognised.
#[tokio::test(flavor = "current_thread")]
async fn the_cursor_extension_reports_a_held_button() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;

            let mut mask = None;
            for _ in 0..100 {
                mask = buttons_held(&bus).await;
                if mask.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(mask.map(|m| m & 0x1f00), Some(0), "no button down at first");

            let button = |state| {
                Event::Pointer(PointerEvent::Button {
                    time: 0,
                    button: input_event::BTN_LEFT,
                    state,
                })
            };
            emulation.consume(button(1), 0).await.expect("press");
            let mut held = 0;
            for _ in 0..50 {
                held = buttons_held(&bus).await.unwrap_or(0) & 0x1f00;
                if held != 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(held, 1 << 8, "the left button is down");

            emulation.consume(button(0), 0).await.expect("release");
            let mut after = 1;
            for _ in 0..50 {
                after = buttons_held(&bus).await.unwrap_or(1) & 0x1f00;
                if after == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(after, 0, "released");
            stop(&bus, &session).await;
        })
        .await;
}

/// Regression for "after the laptop woke from suspend the peer's cursor
/// vanished": the compositor drops the EIS connection across a suspend. The
/// first failure surfaced while releasing the keys of the departing peer,
/// where it is only logged, and every later event then went into the dead
/// socket with `Ok(())`, so the service never restarted emulation. The
/// failure has to be reported on every event until the backend is replaced.
#[tokio::test(flavor = "current_thread")]
async fn a_dropped_eis_connection_keeps_failing_until_emulation_restarts() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;

            // What a suspend does: the compositor ends the session.
            stop(&bus, &session).await;
            tokio::time::sleep(Duration::from_millis(300)).await;

            // The peer times out while the machine sleeps; destroying it
            // releases its keys and swallows that error.
            emulation.destroy(0).await;
            emulation.create(0).await;

            for attempt in 0..3 {
                let result = emulation
                    .consume(
                        Event::Pointer(PointerEvent::Motion {
                            time: 0,
                            dx: 1.0,
                            dy: 0.0,
                        }),
                        0,
                    )
                    .await;
                assert!(
                    result.is_err(),
                    "motion #{attempt} on a dead EIS connection reported success"
                );
            }
            emulation.terminate().await;
        })
        .await;
}

/// Whether Mutter really draws the pointer, as the probe sees it (`None`:
/// the probe cannot tell).
fn cursor_drawn() -> Option<bool> {
    let text = std::fs::read_to_string(probe_path()?).ok()?;
    let start = text.find("\"cursorVisible\":")? + "\"cursorVisible\":".len();
    let rest = &text[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    match rest[..end].trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

async fn wait_drawn(drawn: bool, what: &str, within: Duration) {
    let started = std::time::Instant::now();
    while started.elapsed() < within {
        if cursor_drawn() == Some(drawn) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!(
        "{what}: the cursor was not {} within {within:?} (probe {:?}, extension {:?})",
        if drawn { "drawn" } else { "hidden" },
        cursor_drawn(),
        std::fs::read_to_string(cursor_dir().join("cursor-extension-status"))
    );
}

/// The cursor hides and stays hidden on screen for all of `period`. The
/// probe is a snapshot, on a loaded machine taken before the hide.
async fn stays_hidden(what: &str, period: Duration) {
    wait_drawn(false, what, Duration::from_millis(250)).await;
    let started = std::time::Instant::now();
    while started.elapsed() < period {
        assert_ne!(
            cursor_drawn(),
            Some(true),
            "{what}: the cursor showed after {:?} (extension {:?})",
            started.elapsed(),
            std::fs::read_to_string(cursor_dir().join("cursor-extension-status"))
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn remove_markers() {
    let dir = cursor_dir();
    let _ = std::fs::remove_file(dir.join("cursor-hide"));
    let _ = std::fs::remove_file(dir.join("cursor-park"));
}

/// "Handing off from Ubuntu to Windows, the Ubuntu cursor sometimes stays
/// visible": a peer drives this screen and the user moves back to the peer
/// diagonally. The peer keeps sending motion for a round trip after the
/// return, which slides the cursor along the edge it left through; the
/// service rewrites the park marker when the peer confirms (PeerLeft). None
/// of that is the local user, so the cursor must stay hidden; the local
/// mouse moving afterwards shows it.
#[tokio::test(flavor = "current_thread")]
async fn a_parked_cursor_stays_hidden_through_the_peers_last_motion() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;
            remove_markers();
            let screen = read_probe().expect("probe");
            let park = cursor_dir().join("cursor-park");
            std::fs::create_dir_all(cursor_dir()).unwrap();
            for round in 0..5 {
                walk_to(
                    &mut emulation,
                    screen.mx + screen.width - 1,
                    screen.my + screen.height / 3,
                )
                .await;
                wait_drawn(true, "before the return", Duration::from_secs(2)).await;

                // the return: the service parks at once (EdgeReturn) ...
                std::fs::write(&park, b"1").unwrap();
                // ... the peer's motion of the round trip slides the cursor
                // down the edge (a 1000 Hz mouse, 40 ms of Wi-Fi round trip)
                for _ in 0..20 {
                    motion(&mut emulation, 4.0, 3.0).await;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                // ... and the peer confirms: the service parks again
                std::fs::write(&park, b"1").unwrap();
                stays_hidden(
                    &format!("round {round}: parked after the peer's last motion"),
                    Duration::from_millis(800),
                )
                .await;
                assert!(park.exists(), "round {round}: the park marker was dropped");

                // the local user takes this mouse: the cursor comes back
                for _ in 0..10 {
                    motion(&mut emulation, -3.0, 0.0).await;
                    tokio::time::sleep(Duration::from_millis(4)).await;
                }
                wait_drawn(
                    true,
                    &format!("round {round}: the local mouse moved"),
                    Duration::from_millis(500),
                )
                .await;
            }
            remove_markers();
            stop(&bus, &session).await;
        })
        .await;
}

/// The service refreshes the heartbeat about once a second; a heartbeat a
/// little over two seconds old is still a live capture and must keep the
/// cursor hidden. The extension used to compare whole-second mtimes, which
/// aged such a heartbeat by up to a second more and showed the cursor in the
/// middle of controlling the other PC.
#[tokio::test(flavor = "current_thread")]
async fn a_heartbeat_two_seconds_old_still_hides_the_cursor() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;
            remove_markers();
            std::fs::create_dir_all(cursor_dir()).unwrap();
            let heartbeat = cursor_dir().join("cursor-hide");
            for round in 0..3 {
                std::fs::write(&heartbeat, b"1").unwrap();
                wait_drawn(false, "heartbeat written", Duration::from_secs(2)).await;
                // A clock early in its second, a heartbeat written late in
                // the second three seconds back: about 2.1 s old.
                let now = loop {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap();
                    if (50..200).contains(&now.subsec_millis()) {
                        break now;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                };
                let written = std::time::UNIX_EPOCH + Duration::new(now.as_secs() - 3, 990_000_000);
                std::fs::File::options()
                    .write(true)
                    .open(&heartbeat)
                    .unwrap()
                    .set_modified(written)
                    .unwrap();
                stays_hidden(
                    &format!("round {round}: a 2.1 s old heartbeat"),
                    Duration::from_millis(300),
                )
                .await;
                // and the injected pointer events of a session never show it
                for _ in 0..20 {
                    motion(&mut emulation, 2.0, 1.0).await;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                std::fs::write(&heartbeat, b"1").unwrap();
                stays_hidden(
                    &format!("round {round}: motion while hidden"),
                    Duration::from_millis(200),
                )
                .await;
                std::fs::remove_file(&heartbeat).unwrap();
                wait_drawn(true, "heartbeat removed", Duration::from_secs(2)).await;
            }
            remove_markers();
            stop(&bus, &session).await;
        })
        .await;
}

/// "The Ubuntu cursor vanished, and handing off from Windows to Ubuntu it
/// vanishes too": Windows drives this screen, hands back (the service parks
/// the cursor), and enters again (the service removes the park marker before
/// the first motion). While the peer drives, the user looks at this cursor:
/// it must be drawn, every time.
#[tokio::test(flavor = "current_thread")]
async fn the_cursor_shows_whenever_the_peer_enters_again_after_a_return() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;
            remove_markers();
            std::fs::create_dir_all(cursor_dir()).unwrap();
            let park = cursor_dir().join("cursor-park");
            for round in 0..6 {
                // the peer enters through the right edge: the service removes
                // the park marker of the previous return, then motion follows
                let _ = std::fs::remove_file(&park);
                emulation
                    .begin_remote_control(PointerEdge::Right, Some(0.4), true)
                    .await;
                for _ in 0..60 {
                    motion(&mut emulation, -6.0, 1.0).await;
                    tokio::time::sleep(Duration::from_millis(4)).await;
                }
                wait_drawn(
                    true,
                    &format!("round {round}: the peer drives this screen"),
                    Duration::from_millis(500),
                )
                .await;
                // still drawn a while later, while the peer keeps moving
                for _ in 0..50 {
                    motion(&mut emulation, 3.0, -1.0).await;
                    tokio::time::sleep(Duration::from_millis(4)).await;
                }
                assert_eq!(
                    cursor_drawn(),
                    Some(true),
                    "round {round}: the cursor vanished while the peer drives (extension {:?})",
                    std::fs::read_to_string(cursor_dir().join("cursor-extension-status"))
                );
                // the return: parked at the edge, hidden
                for _ in 0..80 {
                    motion(&mut emulation, 8.0, 0.0).await;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                std::fs::write(&park, b"1").unwrap();
                emulation.end_remote_control().await;
                std::fs::write(&park, b"1").unwrap(); // the peer's confirmation
                wait_drawn(
                    false,
                    &format!("round {round}: parked"),
                    Duration::from_secs(1),
                )
                .await;
                tokio::time::sleep(Duration::from_millis(300)).await;
                if round % 2 == 1 {
                    // the local user takes this mouse instead: the cursor
                    // comes back on this screen
                    for _ in 0..10 {
                        motion(&mut emulation, -3.0, 0.0).await;
                        tokio::time::sleep(Duration::from_millis(4)).await;
                    }
                    wait_drawn(
                        true,
                        &format!("round {round}: the local mouse moved"),
                        Duration::from_millis(500),
                    )
                    .await;
                }
            }
            remove_markers();
            emulation.terminate().await;
            stop(&bus, &session).await;
        })
        .await;
}

const MUTTER_IC: &str = "org.gnome.Mutter.InputCapture";
const MUTTER_IC_PATH: &str = "/org/gnome/Mutter/InputCapture";
const MUTTER_IC_SESSION: &str = "org.gnome.Mutter.InputCapture.Session";

/// A Mutter input-capture session (what the InputCapture portal uses
/// underneath) with one barrier on a side edge of the primary monitor,
/// enabled: the right one, or the left one when another monitor sits on the
/// right (Mutter refuses a barrier between two monitors). Returns the session,
/// its EIS socket, which must stay open, and the direction out of the screen
/// (1.0 = right, -1.0 = left).
async fn mutter_capture_side_edge(bus: &zbus::Connection) -> (OwnedObjectPath, OwnedFd, f64) {
    let reply = bus
        .call_method(
            Some(MUTTER_IC),
            MUTTER_IC_PATH,
            Some(MUTTER_IC),
            "CreateSession",
            &(3u32,),
        )
        .await
        .expect("Mutter InputCapture.CreateSession");
    let session: OwnedObjectPath = reply.body().deserialize().expect("capture session");
    let call = |method: &'static str| {
        bus.call_method(
            Some(MUTTER_IC),
            session.as_str(),
            Some(MUTTER_IC_SESSION),
            method,
            &(),
        )
    };
    let reply = call("GetZones").await.expect("GetZones");
    let (serial, zones): (u32, Vec<(u32, u32, i32, i32)>) =
        reply.body().deserialize().expect("zones");
    let p = read_probe().expect("probe");
    let (left, right) = (p.mx as i32, (p.mx + p.width) as i32);
    let (top, bottom) = (p.my as i32, (p.my + p.height - 1) as i32);
    let right_taken = zones
        .iter()
        .any(|&(_, height, x, y)| x == right && y <= bottom && y + height as i32 > top);
    let (edge, outward) = if right_taken {
        (left, -1.0)
    } else {
        (right, 1.0)
    };
    let barrier = (edge, top, edge, bottom);
    bus.call_method(
        Some(MUTTER_IC),
        session.as_str(),
        Some(MUTTER_IC_SESSION),
        "AddBarrier",
        &(serial, barrier),
    )
    .await
    .expect("AddBarrier");
    let reply = call("ConnectToEIS")
        .await
        .expect("InputCapture ConnectToEIS");
    let fd: zvariant::OwnedFd = reply.body().deserialize().expect("capture EIS fd");
    call("Enable").await.expect("Enable");
    (session, fd.into(), outward)
}

/// Push in `direction` until the capture barrier activates.
async fn push_until_activated(
    bus: &zbus::Connection,
    session: &OwnedObjectPath,
    emulation: &mut InputEmulation,
    direction: f64,
) {
    use futures::StreamExt;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(MUTTER_IC_SESSION)
        .unwrap()
        .member("Activated")
        .unwrap()
        .path(session.as_str())
        .unwrap()
        .build();
    let mut activated = zbus::MessageStream::for_match_rule(rule, bus, None)
        .await
        .expect("match Activated");
    for _ in 0..100 {
        motion(emulation, 20.0 * direction, 0.0).await;
        if tokio::time::timeout(Duration::from_millis(30), activated.next())
            .await
            .is_ok()
        {
            return;
        }
    }
    panic!("the capture barrier never activated: {:?}", read_probe());
}

/// Regression for "hold at the edge while dragging works on Windows only":
/// a drag (left button down) that reaches the capture barrier must still be
/// seen as a drag at the moment the capture activates, since that is when
/// Lan Mouse asks which buttons are held to decide whether to cross.
#[tokio::test(flavor = "current_thread")]
async fn a_drag_reaching_the_capture_barrier_still_reports_its_button() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, rd, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;
            let p = read_probe().expect("probe");
            walk_to(&mut emulation, p.mx + p.width / 2, p.my + p.height / 2).await;
            let (capture, _capture_fd, outward) = mutter_capture_side_edge(&bus).await;

            emulation
                .consume(
                    Event::Pointer(PointerEvent::Button {
                        time: 0,
                        button: input_event::BTN_LEFT,
                        state: 1,
                    }),
                    0,
                )
                .await
                .expect("press");
            push_until_activated(&bus, &capture, &mut emulation, outward).await;
            let held = buttons_held(&bus).await.expect("ButtonsHeld") & 0x1f00;
            eprintln!("buttons held at activation: {held:#x}");

            // Leave the shell as the next test expects it: capture given
            // back and gone, button up. The assertion comes after that.
            let options: HashMap<&str, zvariant::Value> = HashMap::new();
            let ic = |method: &'static str| {
                bus.call_method(
                    Some(MUTTER_IC),
                    capture.as_str(),
                    Some(MUTTER_IC_SESSION),
                    method,
                    &(),
                )
            };
            bus.call_method(
                Some(MUTTER_IC),
                capture.as_str(),
                Some(MUTTER_IC_SESSION),
                "Release",
                &(options,),
            )
            .await
            .expect("InputCapture Release");
            let _ = ic("Disable").await;
            let _ = ic("Close").await;
            emulation
                .consume(
                    Event::Pointer(PointerEvent::Button {
                        time: 0,
                        button: input_event::BTN_LEFT,
                        state: 0,
                    }),
                    0,
                )
                .await
                .expect("release");
            // off the edge: the next test nudges the pointer right
            walk_to(&mut emulation, p.mx + p.width / 2, p.my + p.height / 2).await;
            emulation.terminate().await;
            assert_eq!(held, 1 << 8, "the drag's left button is down at activation");
            stop(&bus, &rd).await;
        })
        .await;
}

/// Ctrl, Shift and Alt, and the bit each one sets in `Clutter.ModifierType`.
const MODIFIERS: [(u32, i64); 3] = [(29, 1 << 2), (42, 1 << 0), (56, 1 << 3)];

async fn key(emulation: &mut InputEmulation, key: u32, state: u8) {
    let event = Event::Keyboard(input_event::KeyboardEvent::Key {
        time: 0,
        key,
        state,
    });
    emulation.consume(event, 0).await.expect("key");
}

/// The peer that drives this PC disappears with Ctrl, Shift and
/// Alt held: GNOME itself must have them all up again.
#[tokio::test(flavor = "current_thread")]
async fn a_peer_that_disappears_leaves_no_modifier_down_in_gnome() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, session, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;
            let mask = MODIFIERS.iter().map(|(_, bit)| bit).sum::<i64>();
            for &(code, _) in &MODIFIERS {
                key(&mut emulation, code, 1).await;
            }
            wait_probe("the modifiers down", Duration::from_secs(3), |p| {
                p.mods & mask == mask
            })
            .await;
            emulation.destroy(0).await;
            wait_probe("the modifiers up again", Duration::from_secs(3), |p| {
                p.mods & mask == 0
            })
            .await;
            stop(&bus, &session).await;
        })
        .await;
}

/// A modifier held while the pointer crosses the capture barrier and let go
/// while the other PC is driven: GNOME must not keep it down.
#[tokio::test(flavor = "current_thread")]
async fn a_modifier_held_across_the_capture_barrier_comes_up_in_gnome() {
    if probe_path().is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let (bus, rd, fd) = mutter_eis().await;
            let mut emulation = InputEmulation::libei_with_eis_fd(fd)
                .await
                .expect("libei on EIS");
            emulation.create(0).await;
            wait_devices(&mut emulation).await;
            let p = read_probe().expect("probe");
            let (x, y) = (p.mx + p.width / 2, p.my + p.height / 2);
            walk_to(&mut emulation, x, y).await;
            let (capture, _capture_fd, outward) = mutter_capture_side_edge(&bus).await;
            let mut failures = Vec::new();
            for &(code, bit) in &MODIFIERS {
                key(&mut emulation, code, 1).await;
                wait_probe("the modifier down", Duration::from_secs(3), |p| {
                    p.mods & bit != 0
                })
                .await;
                push_until_activated(&bus, &capture, &mut emulation, outward).await;
                key(&mut emulation, code, 0).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
                let options: HashMap<&str, zvariant::Value> = HashMap::new();
                bus.call_method(
                    Some(MUTTER_IC),
                    capture.as_str(),
                    Some(MUTTER_IC_SESSION),
                    "Release",
                    &(options,),
                )
                .await
                .expect("InputCapture Release");
                tokio::time::sleep(Duration::from_millis(200)).await;
                if read_probe().expect("probe").mods & bit != 0 {
                    failures.push(code);
                }
                walk_to(&mut emulation, x, y).await;
            }
            for method in ["Disable", "Close"] {
                let _ = bus
                    .call_method(
                        Some(MUTTER_IC),
                        capture.as_str(),
                        Some(MUTTER_IC_SESSION),
                        method,
                        &(),
                    )
                    .await;
            }
            stop(&bus, &rd).await;
            assert!(failures.is_empty(), "keys {failures:?} stayed down");
        })
        .await;
}
