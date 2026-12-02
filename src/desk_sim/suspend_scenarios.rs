//! A PC whose lid is closed for a while (suspend) must work again on its own
//! once it is opened, whatever OS each side runs - unless the OS announced
//! the suspend (see the end of this file): then the links close before the
//! sleep and stay closed until the user clicks Connect.
//!
//! A suspend takes the PC off the network and kills its OS input sessions:
//! GNOME invalidates the portal sessions (capture and RemoteDesktop),
//! Windows can drop its hooks. The simulated backends model that: every
//! session dies at the suspend and new ones fail until the lid opens. After
//! the lunch break nobody clicks anything: the cursor must cross again in
//! both directions.

use std::time::{Duration, Instant};

use input_capture::Position;
use lan_mouse_ipc::{FrontendRequest, connect_async_at};
use tokio::task::LocalSet;

use super::metrics::outward;
use super::relay::Impairment;
use super::screen::Personality;
use super::{Desk, Focus};

/// The hand PC is on the left, the other PC on its right.
const HAND: &str = "H";
const OTHER: &str = "O";

fn os(label: &str) -> Personality {
    match label {
        "gnome" => Personality::gnome(),
        "windows" => Personality::windows(),
        "sway" => Personality::sway(),
        "x11" => Personality::x11(),
        other => panic!("unknown OS {other}"),
    }
}

/// Move `from`'s mouse until its input lands on `to` (through `side` of
/// `from`): park on the edge and cross while the cursor is home, keep
/// moving while the hand-off settles, and once `to` shows the cursor check
/// that motion is really injected there.
async fn input_reaches(desk: &Desk, from: &'static str, to: &'static str, side: Position) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let (ox, oy) = outward(side);
    loop {
        match desk.focus_from(from) {
            Focus::On(pc) if pc == to => {
                let before = desk.pc(to).state().injected_motions;
                // along the edge, away from it and back: never out again
                desk.move_mouse_on(from, -ox * 40.0 - oy * 30.0, ox * 30.0 - oy * 40.0)
                    .await;
                desk.move_mouse_on(from, ox * 20.0 + oy * 30.0, -ox * 30.0 + oy * 20.0)
                    .await;
                tokio::time::sleep(Duration::from_millis(50)).await;
                if desk.pc(to).state().injected_motions > before {
                    return;
                }
            }
            Focus::On(pc) if pc == from => {
                desk.approach_edge(from, side, 0.5).await;
                desk.move_mouse_on(from, ox * 80.0, oy * 80.0).await;
            }
            // captured, but the other screen shows no cursor yet: keep the
            // hand moving while the sessions come back
            _ => desk.move_mouse_on(from, -oy * 20.0, ox * 20.0).await,
        }
        if Instant::now() >= deadline {
            panic!(
                "desk-sim: {from}'s mouse never reached {to} after the lunch break\n{}",
                desk.report()
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Close `lid`'s lid long enough for every liveness timeout to fire, then
/// open it.
async fn lunch_break(desk: &Desk, lid: &str) {
    desk.network_down(true);
    desk.pc(lid).state().suspend();
    tokio::time::sleep(Duration::from_secs(6)).await;
    desk.pc(lid).state().resume();
    desk.network_down(false);
}

/// Lunch-break desks running at once. Each runs two full services (config
/// watchers, sockets); all of them at once next to the rest of the suite ran
/// out of inotify instances (128 per user by default).
const AT_ONCE: usize = 5;

static RUNNING: std::sync::Mutex<usize> = std::sync::Mutex::new(0);
static FREED: std::sync::Condvar = std::sync::Condvar::new();

/// A slot among [`AT_ONCE`], held for the whole scenario.
struct Slot;

impl Slot {
    fn take() -> Self {
        let mut running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        while *running >= AT_ONCE {
            running = FREED.wait(running).unwrap_or_else(|e| e.into_inner());
        }
        *running += 1;
        Slot
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        FREED.notify_one();
    }
}

/// `hand_os` holds the mouse; `other_os` sits on its right. The lid of
/// `lid` closes for lunch; afterwards the mouse that moves (`mover`) must
/// reach the other PC again.
fn after_lunch(hand_os: &str, other_os: &str, lid: &'static str, mover: &'static str) {
    let _ = env_logger::builder()
        .is_test(true)
        .parse_env(env_logger::Env::new().filter("LAN_MOUSE_LOG_LEVEL"))
        .try_init();
    let _slot = Slot::take();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(LocalSet::new().run_until(async {
        let desk = Desk::builder()
            .pc(HAND, 1536, 960)
            .pc(OTHER, 2560, 1440)
            .place(OTHER, Position::Right, HAND)
            .place(HAND, Position::Left, OTHER)
            .personality(HAND, os(hand_os))
            .personality(OTHER, os(other_os))
            .impaired(Impairment {
                loss: 0.0,
                jitter: Duration::ZERO,
                duplicate: 0.0,
            })
            .start()
            .await;
        // working before lunch
        input_reaches(&desk, HAND, OTHER, Position::Right).await;
        desk.move_mouse_on(HAND, -2000.0, 0.0).await;

        let before = {
            let state = desk.pc(lid).state();
            state.emulation_sessions + state.capture_sessions
        };
        lunch_break(&desk, lid).await;

        let (to, side) = if mover == HAND {
            (OTHER, Position::Right)
        } else {
            (HAND, Position::Left)
        };
        input_reaches(&desk, mover, to, side).await;
        let state = desk.pc(lid).state();
        assert!(
            state.emulation_sessions + state.capture_sessions > before,
            "the input sessions of {lid} were started again"
        );
    }));
}

macro_rules! lunch_break_cases {
    ($($name:ident: $hand:literal -> $other:literal, lid on $lid:ident, mouse of $mover:ident;)*) => {
        $(
            #[test]
            fn $name() {
                after_lunch($hand, $other, $lid, $mover);
            }
        )*
    };
}

lunch_break_cases! {
    // The reported case: Windows drives Ubuntu, Ubuntu's lid closes.
    windows_drives_gnome_after_gnome_lunch: "windows" -> "gnome", lid on OTHER, mouse of HAND;
    gnome_mouse_reaches_windows_after_gnome_lunch: "windows" -> "gnome", lid on OTHER, mouse of OTHER;
    // The PC holding the mouse sleeps.
    gnome_drives_windows_after_gnome_lunch: "gnome" -> "windows", lid on HAND, mouse of HAND;
    windows_drives_gnome_after_windows_lunch: "windows" -> "gnome", lid on HAND, mouse of HAND;
    gnome_mouse_reaches_windows_after_windows_lunch: "windows" -> "gnome", lid on HAND, mouse of OTHER;
    // Same OS on both sides.
    gnome_drives_gnome_after_lunch: "gnome" -> "gnome", lid on OTHER, mouse of HAND;
    windows_drives_windows_after_lunch: "windows" -> "windows", lid on OTHER, mouse of HAND;
    // wlroots and X11.
    sway_drives_gnome_after_sway_lunch: "sway" -> "gnome", lid on HAND, mouse of HAND;
    gnome_drives_sway_after_sway_lunch: "gnome" -> "sway", lid on OTHER, mouse of HAND;
    windows_drives_x11_after_x11_lunch: "windows" -> "x11", lid on OTHER, mouse of HAND;
}

/// Every link of the desk is down and no client is trying to redial.
fn all_disconnected(desk: &Desk) -> bool {
    [HAND, OTHER].iter().all(|&name| {
        desk.pc(name)
            .clients
            .get_client_states()
            .iter()
            .all(|(_, _, state)| {
                !state.active && state.active_addr.is_none() && state.incoming_addr.is_none()
            })
    })
}

/// `name` has a live outgoing link that its peer can emulate on.
fn linked(desk: &Desk, name: &str) -> bool {
    desk.pc(name)
        .clients
        .get_client_states()
        .iter()
        .any(|(_, _, state)| state.alive && state.active_addr.is_some())
}

/// The OS announces the suspend before it happens (logind on Linux). Then
/// closing the lid works like clicking Disconnect: the link closes on both
/// PCs and nobody redials after the lid opens - the user asked that a laptop
/// waking up never reconnects by itself. Connect on the PC that slept brings
/// everything back.
fn announced_sleep_stays_disconnected(hand_os: &str, other_os: &str, lid: &'static str) {
    sleep_stays_disconnected(hand_os, other_os, lid, true);
}

/// No link may be up, and `lid` must not be dialing.
fn no_link_and_lid_idle(desk: &Desk, lid: &str) -> bool {
    let idle = desk
        .pc(lid)
        .clients
        .get_client_states()
        .iter()
        .all(|(_, _, state)| !state.active);
    idle && [HAND, OTHER].iter().all(|&name| {
        desk.pc(name)
            .clients
            .get_client_states()
            .iter()
            .all(|(_, _, state)| state.active_addr.is_none() && state.incoming_addr.is_none())
    })
}

/// `announced`: the OS told the service before sleeping; otherwise the
/// service only notices on waking (another OS, the notice missing), when the
/// peer never got a revoke and keeps redialing - those redials must be
/// refused.
fn sleep_stays_disconnected(hand_os: &str, other_os: &str, lid: &'static str, announced: bool) {
    let _ = env_logger::builder()
        .is_test(true)
        .parse_env(env_logger::Env::new().filter("LAN_MOUSE_LOG_LEVEL"))
        .try_init();
    let _slot = Slot::take();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(LocalSet::new().run_until(async {
        let desk = Desk::builder()
            .pc(HAND, 1536, 960)
            .pc(OTHER, 2560, 1440)
            .place(OTHER, Position::Right, HAND)
            .place(HAND, Position::Left, OTHER)
            .personality(HAND, os(hand_os))
            .personality(OTHER, os(other_os))
            .impaired(Impairment {
                loss: 0.0,
                jitter: Duration::ZERO,
                duplicate: 0.0,
            })
            .start()
            .await;
        input_reaches(&desk, HAND, OTHER, Position::Right).await;
        desk.move_mouse_on(HAND, -2000.0, 0.0).await;

        if announced {
            desk.pc(lid).going_to_sleep().await;
            desk.wait_until(
                "both PCs disconnected before the sleep",
                Duration::from_secs(5),
                all_disconnected,
            )
            .await;
        }
        lunch_break(&desk, lid).await;
        if !announced {
            desk.pc(lid).woke_unannounced().await;
        }

        // Longer than every reconnect back-off: nothing may come back.
        let settle = Instant::now() + Duration::from_millis(500);
        let quiet_until = Instant::now() + Duration::from_secs(8);
        while Instant::now() < quiet_until {
            let quiet = if announced {
                all_disconnected(&desk)
            } else {
                // the teardown of a redial racing the notice may take a moment
                Instant::now() < settle || no_link_and_lid_idle(&desk, lid)
            };
            assert!(
                quiet,
                "desk-sim: a link came back by itself after {lid} woke up\n{}",
                desk.report()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // The user clicks Connect on the PC that slept.
        let (_events, mut requests) =
            connect_async_at(&desk.pc(lid).ipc_socket(), Some(Duration::from_secs(5)))
                .await
                .expect("ipc");
        let handle = desk
            .pc(lid)
            .clients
            .get_client_states()
            .first()
            .map(|(handle, _, _)| *handle)
            .expect("the PC that slept keeps its client");
        requests
            .request(FrontendRequest::Activate(handle, true))
            .await
            .expect("ipc request");
        desk.wait_until(
            "both PCs connected again after Connect",
            Duration::from_secs(20),
            |desk| linked(desk, HAND) && linked(desk, OTHER),
        )
        .await;
        input_reaches(&desk, HAND, OTHER, Position::Right).await;
    }));
}

#[test]
fn an_announced_gnome_sleep_does_not_reconnect_by_itself() {
    // The reported case: Windows drives Ubuntu, Ubuntu's lid closes.
    announced_sleep_stays_disconnected("windows", "gnome", OTHER);
}

#[test]
fn an_announced_sleep_of_the_driving_pc_does_not_reconnect_by_itself() {
    announced_sleep_stays_disconnected("gnome", "windows", HAND);
}

#[test]
fn an_unannounced_gnome_sleep_does_not_reconnect_by_itself() {
    sleep_stays_disconnected("windows", "gnome", OTHER, false);
}

#[test]
fn an_unannounced_windows_sleep_does_not_reconnect_by_itself() {
    // Windows holds the mouse and sleeps; the GNOME PC keeps redialing.
    sleep_stays_disconnected("windows", "gnome", HAND, false);
}

/// The user shuts a PC down: the other one must show it disconnected right
/// away instead of "connecting" to a PC that is off, and must not redial it.
fn shutdown_disconnects_the_peer(hand_os: &str, other_os: &str, off: &'static str) {
    let _ = env_logger::builder()
        .is_test(true)
        .parse_env(env_logger::Env::new().filter("LAN_MOUSE_LOG_LEVEL"))
        .try_init();
    let _slot = Slot::take();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(LocalSet::new().run_until(async {
        let desk = Desk::builder()
            .pc(HAND, 1536, 960)
            .pc(OTHER, 2560, 1440)
            .place(OTHER, Position::Right, HAND)
            .place(HAND, Position::Left, OTHER)
            .personality(HAND, os(hand_os))
            .personality(OTHER, os(other_os))
            .impaired(Impairment {
                loss: 0.0,
                jitter: Duration::ZERO,
                duplicate: 0.0,
            })
            .start()
            .await;
        input_reaches(&desk, HAND, OTHER, Position::Right).await;

        desk.pc(off).shutting_down().await;
        desk.wait_until(
            "both PCs disconnected before the shutdown",
            Duration::from_secs(5),
            all_disconnected,
        )
        .await;
        // Longer than every reconnect back-off: nobody redials.
        let quiet_until = Instant::now() + Duration::from_secs(6);
        while Instant::now() < quiet_until {
            assert!(
                all_disconnected(&desk),
                "desk-sim: a link came back after {off} announced its shutdown\n{}",
                desk.report()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }));
}

#[test]
fn a_gnome_shutdown_shows_the_windows_pc_disconnected() {
    // The reported case: Ubuntu is turned off while Windows drives it.
    shutdown_disconnects_the_peer("windows", "gnome", OTHER);
}

#[test]
fn a_windows_shutdown_shows_the_gnome_pc_disconnected() {
    shutdown_disconnects_the_peer("windows", "gnome", HAND);
}
