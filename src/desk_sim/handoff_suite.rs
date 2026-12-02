//! Hand-off suite: crossing to the other PC and coming back must never be
//! held by a timer, a quick re-entry must never be undone by the previous
//! return, and the activation residual must never bounce the cursor back.
//!
//! Every scenario runs on every OS pair the desk simulator models (a source
//! needs a capture backend, so X11 is only a target). The receiving GNOME
//! models the libei tracker's positional return gate (2 px with a source of
//! this build, 16 px without), so these tests hold the real decision rules,
//! not a simplified edge.

use std::time::{Duration, Instant};

use futures::future::LocalBoxFuture;
use input_capture::Position;
use tokio::task::LocalSet;

use super::metrics::outward;
use super::screen::Personality;
use super::{Desk, Focus, Hand, ScreenEvent};

/// Longest a quick come-back may take, from the crossing to the cursor being
/// free at home again, motion included. The old timed gates alone were 250 ms
/// (libei settle) and 80 ms (source reverse guard); the motion of these
/// gestures takes under 20 ms and a loopback hop well under 1 ms.
/// Linux key codes of the default switch hotkey (Right Alt + Right Shift + 0).
const KEY_RIGHTALT: u32 = 100;
const KEY_RIGHTSHIFT: u32 = 54;
const KEY_0: u32 = 11;

const QUICK_RETURN_BUDGET: Duration = Duration::from_millis(50);

const SOURCES: [fn() -> Personality; 3] =
    [Personality::gnome, Personality::windows, Personality::sway];
const TARGETS: [fn() -> Personality; 4] = [
    Personality::gnome,
    Personality::windows,
    Personality::sway,
    Personality::x11,
];

/// Run `play` on a desk of two 1920x1080 PCs, B to the right of A, for every
/// source/target pair. `play` gets the pair label for its messages.
fn every_pair(hand: Hand, play: for<'a> fn(&'a Desk, &'a str) -> LocalBoxFuture<'a, ()>) {
    for source in SOURCES {
        for target in TARGETS {
            on_desk(source, target, hand, play);
        }
    }
}

fn on_desk(
    source: fn() -> Personality,
    target: fn() -> Personality,
    hand: Hand,
    play: for<'a> fn(&'a Desk, &'a str) -> LocalBoxFuture<'a, ()>,
) {
    let _ = env_logger::builder()
        .is_test(true)
        .parse_env(env_logger::Env::new().filter("LAN_MOUSE_LOG_LEVEL"))
        .try_init();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(LocalSet::new().run_until(async move {
        let desk = Desk::builder()
            .pc("A", 1920, 1080)
            .pc("B", 1920, 1080)
            .place("B", Position::Right, "A")
            .place("A", Position::Left, "B")
            .personality("A", source())
            .personality("B", target())
            .hand(hand)
            .start()
            .await;
        let label = format!("{} -> {}", source().label, target().label);
        play(&desk, &label).await;
        desk.wait_until(
            &format!("{label}: no input left held"),
            Duration::from_secs(2),
            |d| d.stuck_inputs().is_empty(),
        )
        .await;
    }));
}

/// Walk A's cursor to its right edge and push `px` past the point 6 px
/// inside it; returns once B is driven.
async fn cross(desk: &Desk, px: f64) {
    desk.approach_edge("A", Position::Right, 0.5).await;
    let (ox, oy) = outward(Position::Right);
    desk.move_mouse_on("A", ox * px, oy * px).await;
    desk.wait_focus("B").await;
}

/// Move A's mouse back towards A by `px`.
async fn come_back(desk: &Desk, px: f64) {
    let (ox, oy) = outward(Position::Right);
    desk.move_mouse_on("A", -ox * px, -oy * px).await;
}

/// Times of A's `n`-th capture begin and the release after it.
fn capture_window(desk: &Desk, n: usize) -> Option<(Instant, Instant)> {
    let state = desk.pc("A").state();
    let begin = state
        .log
        .iter()
        .filter(|l| matches!(l.event, ScreenEvent::CaptureBegin { .. }))
        .nth(n)?
        .at;
    let released = state
        .log
        .iter()
        .find(|l| l.at >= begin && matches!(l.event, ScreenEvent::CaptureReleased { .. }))?
        .at;
    Some((begin, released))
}

/// The cursor stays on `name` with the hand still: no ping-pong.
async fn rests_on(desk: &Desk, label: &str, name: &'static str) {
    desk.hold(
        &format!("{label}: the cursor rests on {name}"),
        Duration::from_millis(300),
        |d| d.focus() == Focus::On(name),
    )
    .await;
}

/// Cross, move a little into B and come straight back: the cursor is home
/// again as soon as the motion reaches the edge, never after a timer.
#[test]
fn a_quick_return_is_not_held_by_a_timer() {
    every_pair(Hand::default(), |desk, label| {
        Box::pin(async move {
            cross(desk, 40.0).await;
            come_back(desk, 120.0).await;
            desk.wait_until(
                &format!("{label}: back on A after a quick return"),
                Duration::from_secs(2),
                |d| d.focus() == Focus::On("A"),
            )
            .await;
            let (begin, released) = capture_window(desk, 0)
                .unwrap_or_else(|| panic!("{label}: no capture window\n{}", desk.report()));
            let took = released.duration_since(begin);
            assert!(
                took <= QUICK_RETURN_BUDGET,
                "{label}: the quick return took {took:?} (budget {QUICK_RETURN_BUDGET:?})\n{}",
                desk.report()
            );
            rests_on(desk, label, "A").await;
            assert_eq!(
                desk.pc("A").capture_begins(),
                1,
                "{label}\n{}",
                desk.report()
            );
        })
    });
}

/// Overshoot the edge by a few px and correct straight back: the tiny entry
/// is enough for a return, no deadband or settle keeps the cursor on B.
#[test]
fn a_tiny_overshoot_comes_straight_back() {
    every_pair(Hand::default(), |desk, label| {
        Box::pin(async move {
            // 6 px inside A plus 10 px: about 4 px into B
            cross(desk, 10.0).await;
            come_back(desk, 60.0).await;
            desk.wait_until(
                &format!("{label}: an overshoot of a few px comes back"),
                Duration::from_secs(2),
                |d| d.focus() == Focus::On("A"),
            )
            .await;
            let (begin, released) = capture_window(desk, 0)
                .unwrap_or_else(|| panic!("{label}: no capture window\n{}", desk.report()));
            let took = released.duration_since(begin);
            assert!(
                took <= QUICK_RETURN_BUDGET,
                "{label}: the overshoot was held {took:?} (budget {QUICK_RETURN_BUDGET:?})\n{}",
                desk.report()
            );
            rests_on(desk, label, "A").await;
        })
    });
}

/// Ten crossings and returns in a row, with no pause anywhere: every one
/// lands, and the receiver ends up released.
#[test]
fn ten_quick_round_trips_in_a_row_all_land() {
    every_pair(Hand::default(), |desk, label| {
        Box::pin(async move {
            for round in 0..10 {
                cross(desk, 40.0).await;
                come_back(desk, 80.0).await;
                desk.wait_until(
                    &format!("{label}: round {round} came back"),
                    Duration::from_secs(2),
                    |d| d.focus() == Focus::On("A"),
                )
                .await;
            }
            rests_on(desk, label, "A").await;
            assert_eq!(
                desk.pc("A").capture_begins(),
                10,
                "{label}\n{}",
                desk.report()
            );
            assert_eq!(
                desk.pc("B").remote_begins(),
                10,
                "{label}\n{}",
                desk.report()
            );
            assert!(
                desk.pc("B").state().remote_edge.is_none(),
                "{label}: B still believes it is driven\n{}",
                desk.report()
            );
        })
    });
}

/// Come back and push straight out again in one movement: the re-entry
/// happens within the same millisecond as the return and must not be
/// disarmed by the previous `Leave` (the receiver used to end the new
/// session when the old `PeerLeft` caught up).
#[test]
fn a_re_entry_right_after_a_return_is_not_undone() {
    every_pair(Hand::default(), |desk, label| {
        Box::pin(async move {
            for round in 0..5 {
                cross(desk, 40.0).await;
                // back past the edge and straight out again, no pause
                come_back(desk, 60.0).await;
                let (ox, oy) = outward(Position::Right);
                desk.move_mouse_on("A", ox * 40.0, oy * 40.0).await;
                desk.wait_until(
                    &format!("{label}: round {round}: the re-entry reached B"),
                    Duration::from_secs(2),
                    |d| d.focus() == Focus::On("B"),
                )
                .await;
                rests_on(desk, label, "B").await;
                come_back(desk, 200.0).await;
                desk.wait_focus("A").await;
            }
        })
    });
}

/// The switch hotkey brings the keyboard home and the hand pushes straight
/// back out: the new crossing is not undone by the hotkey's `Leave`.
#[test]
fn crossing_again_right_after_the_hotkey_is_not_undone() {
    every_pair(Hand::default(), |desk, label| {
        Box::pin(async move {
            for round in 0..5 {
                cross(desk, 40.0).await;
                desk.key_chord_on("A", &[KEY_RIGHTALT, KEY_RIGHTSHIFT, KEY_0])
                    .await;
                let (ox, oy) = outward(Position::Right);
                desk.move_mouse_on("A", ox * 40.0, oy * 40.0).await;
                desk.wait_until(
                    &format!("{label}: round {round}: crossed again after the hotkey"),
                    Duration::from_secs(2),
                    |d| d.focus() == Focus::On("B"),
                )
                .await;
                rests_on(desk, label, "B").await;
                come_back(desk, 200.0).await;
                desk.wait_focus("A").await;
            }
        })
    });
}

/// Two PCs of this build recognise each other as guarding the activation
/// residual, so the receiver uses the 2 px return gate from the first
/// crossing on.
#[test]
fn both_sides_negotiate_the_guarded_entry() {
    every_pair(Hand::default(), |desk, label| {
        Box::pin(async move {
            cross(desk, 40.0).await;
            let guarded = desk.pc("B").state().source_guarded.clone();
            assert_eq!(
                guarded,
                vec![true],
                "{label}: the first crossing must already be ENTRY_GUARDED\n{}",
                desk.report()
            );
        })
    });
}

/// The GNOME activation residual (reverse burst, then a backswing after the
/// first forward delta) never bounces the cursor back, at a 1000 Hz and at a
/// 125 Hz mouse: the guard counts events, not milliseconds.
#[test]
fn the_activation_residual_never_bounces_back() {
    for hand in [
        Hand::default(),
        Hand {
            step_px: 1.0,
            interval: Duration::from_millis(8),
        },
    ] {
        for target in TARGETS {
            on_desk(Personality::gnome, target, hand, |desk, label| {
                Box::pin(async move {
                    cross(desk, 40.0).await;
                    rests_on(desk, label, "B").await;
                    assert_eq!(
                        desk.pc("A").capture_begins(),
                        1,
                        "{label}\n{}",
                        desk.report()
                    );
                })
            });
        }
    }
}
