//! Caps Lock / Num Lock sync between real services on virtual PCs.
//!
//! Each simulated PC keeps its lock state like an OS would: a lock key typed
//! on its own keyboard toggles it, and so does a lock key injected by the
//! emulation backend. The service reads that state through the same lock
//! reader hook the OS readers plug into.

use std::time::Duration;

use input_capture::Position;
use lan_mouse_proto::lock_bits::{CAPS, NUM};
use tokio::task::LocalSet;

use super::Desk;
use crate::lock_sync::{KEY_CAPSLOCK, KEY_NUMLOCK};

fn init_log() {
    let _ = env_logger::builder()
        .is_test(true)
        .parse_env(env_logger::Env::new().filter("LAN_MOUSE_LOG_LEVEL"))
        .try_init();
}

/// A (holding the mouse) with B on its right, connected both ways.
async fn desk_with(configure: impl FnOnce(super::DeskBuilder) -> super::DeskBuilder) -> Desk {
    let builder = Desk::builder()
        .pc("A", 1920, 1080)
        .pc("B", 1920, 1080)
        .place("B", Position::Right, "A")
        .place("A", Position::Left, "B");
    configure(builder).start().await
}

/// Lock polls every PC runs before a check: a change is read and sent in
/// one poll, applied by the peer, read back there in the next and, if it
/// bounced, re-sent and applied again. Anything still bouncing after this
/// many polls shows up as extra injected taps.
const SETTLE_POLLS: usize = 6;

async fn settle(desk: &Desk) {
    desk.settle_lock_polls(SETTLE_POLLS).await;
}

async fn wait_locks(desk: &Desk, name: &'static str, bits: u8, on: u8) {
    desk.wait_until(
        &format!("{name} locks {bits:#04b} == {on:#04b}"),
        Duration::from_secs(5),
        |desk| desk.pc(name).locks() & bits == on,
    )
    .await;
}

fn taps(desk: &Desk, name: &str) -> usize {
    desk.pc(name).state().injected_lock_taps
}

#[tokio::test(flavor = "current_thread")]
async fn caps_lock_on_one_pc_lights_the_other_and_back() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b).await;
            // Let both services take their baseline reading.
            settle(&desk).await;

            desk.key_tap_on("A", KEY_CAPSLOCK).await;
            assert_eq!(desk.pc("A").locks() & CAPS, CAPS, "the local key toggles A");
            wait_locks(&desk, "B", CAPS, CAPS).await;
            settle(&desk).await;
            assert_eq!(desk.pc("A").locks() & CAPS, CAPS, "{}", desk.report());
            assert_eq!(desk.pc("B").locks() & CAPS, CAPS, "{}", desk.report());
            assert_eq!(taps(&desk, "B"), 1, "B toggled exactly once");
            assert_eq!(taps(&desk, "A"), 0, "B's echo must not bounce back to A");

            desk.key_tap_on("B", KEY_CAPSLOCK).await;
            wait_locks(&desk, "A", CAPS, 0).await;
            settle(&desk).await;
            assert_eq!(desk.pc("B").locks() & CAPS, 0);
            assert_eq!(taps(&desk, "A"), 1);
            assert_eq!(taps(&desk, "B"), 1, "no extra toggle on B");
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn num_lock_syncs_both_ways_without_touching_caps_lock() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b).await;
            settle(&desk).await;

            desk.key_tap_on("B", KEY_NUMLOCK).await;
            wait_locks(&desk, "A", NUM, NUM).await;
            // let A's service read the synced state before the user acts
            settle(&desk).await;
            desk.key_tap_on("A", KEY_NUMLOCK).await;
            wait_locks(&desk, "B", NUM, 0).await;
            settle(&desk).await;
            for name in ["A", "B"] {
                assert_eq!(desk.pc(name).locks(), 0, "{name}: {}", desk.report());
            }
            assert_eq!(taps(&desk, "A") + taps(&desk, "B"), 2);
        })
        .await;
}

/// While A controls B, Caps Lock typed on A's keyboard goes to B (the
/// capture grabs it, A's OS never sees it). B's lock changes, and A must
/// follow so the LED of the keyboard in use is right.
#[tokio::test(flavor = "current_thread")]
async fn a_lock_key_typed_while_controlling_the_peer_lights_both_keyboards() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b).await;
            settle(&desk).await;
            desk.move_mouse(1200.0, 0.0).await;
            desk.wait_focus("B").await;

            desk.key_tap_on("A", KEY_CAPSLOCK).await;
            wait_locks(&desk, "B", CAPS, CAPS).await;
            wait_locks(&desk, "A", CAPS, CAPS).await;
            settle(&desk).await;
            assert_eq!(desk.pc("A").locks() & CAPS, CAPS, "{}", desk.report());
            assert_eq!(desk.pc("B").locks() & CAPS, CAPS, "{}", desk.report());
            // the forwarded key on B, the synced toggle on A, nothing more
            assert_eq!(taps(&desk, "B"), 1, "{}", desk.report());
            assert_eq!(taps(&desk, "A"), 1, "{}", desk.report());
        })
        .await;
}

/// On GNOME a captured Caps Lock also toggles the controlling PC. B then gets
/// the key and the new state, and must not toggle a second time because its
/// last reading predates the key.
#[tokio::test(flavor = "current_thread")]
async fn a_captured_lock_key_that_also_toggles_this_pc_toggles_the_peer_once() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b).await;
            {
                let mut a = desk.pc("A").state();
                a.locks_follow_captured_keys = true;
                // B polls half an interval after A, not at the same moment.
                a.stall_next_lock_read = Some(crate::lock_sync::POLL_INTERVAL / 2);
            }
            settle(&desk).await;
            desk.move_mouse(1200.0, 0.0).await;
            desk.wait_focus("B").await;

            for press in 1..=4 {
                // Right after B's reading: A's next one comes first, so A's
                // state reaches B while B's last reading predates the key.
                let reads = desk.pc("B").state().lock_reads;
                desk.wait_until("B reads its locks", Duration::from_secs(5), |desk| {
                    desk.pc("B").state().lock_reads > reads
                })
                .await;
                desk.key_tap_on("A", KEY_CAPSLOCK).await;
                settle(&desk).await;
                let expected = if press % 2 == 1 { CAPS } else { 0 };
                for name in ["A", "B"] {
                    assert_eq!(
                        desk.pc(name).locks() & CAPS,
                        expected,
                        "{name} after press {press}: {}",
                        desk.report()
                    );
                }
                assert_eq!(taps(&desk, "B"), press, "only the forwarded key");
                assert_eq!(taps(&desk, "A"), 0, "A already toggled itself");
            }
        })
        .await;
}

/// The keyboard the user types on wins the hand-off: A starts with Caps Lock
/// on and B with it off (they were never synced); moving the mouse to B
/// switches B's on.
#[tokio::test(flavor = "current_thread")]
async fn the_controlling_keyboard_wins_the_handoff() {
    init_log();
    LocalSet::new()
        .run_until(async {
            // Diverged before either service took a reading: a baseline is
            // not a change, so nothing is broadcast.
            let desk = desk_with(|b| b.locks("A", CAPS)).await;
            settle(&desk).await;
            assert_eq!(desk.pc("B").locks(), 0, "a baseline is not a change");

            desk.move_mouse(1200.0, 0.0).await;
            desk.wait_focus("B").await;
            wait_locks(&desk, "B", CAPS, CAPS).await;

            // Matching locks: further hand-offs inject nothing.
            let before = taps(&desk, "A") + taps(&desk, "B");
            for _ in 0..3 {
                desk.move_mouse(-1000.0, 0.0).await;
                desk.wait_focus("A").await;
                desk.move_mouse(1000.0, 0.0).await;
                desk.wait_focus("B").await;
            }
            settle(&desk).await;
            assert_eq!(
                taps(&desk, "A") + taps(&desk, "B"),
                before,
                "{}",
                desk.report()
            );
        })
        .await;
}

/// `sync_num_lock = false` on A: A neither applies nor sends Num Lock, while
/// Caps Lock keeps syncing.
#[tokio::test(flavor = "current_thread")]
async fn num_lock_stays_local_when_its_sync_is_disabled() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b.top_config("A", "sync_num_lock = false")).await;
            settle(&desk).await;

            desk.key_tap_on("B", KEY_NUMLOCK).await;
            desk.key_tap_on("A", KEY_CAPSLOCK).await;
            wait_locks(&desk, "B", CAPS, CAPS).await;
            settle(&desk).await;
            assert_eq!(desk.pc("A").locks() & NUM, 0, "A ignores B's Num Lock");

            desk.key_tap_on("A", KEY_NUMLOCK).await;
            settle(&desk).await;
            assert_eq!(
                desk.pc("B").locks() & NUM,
                NUM,
                "A does not send its Num Lock: B keeps its own"
            );
        })
        .await;
}

/// Both PCs show `on` for `bits`.
fn assert_locks(desk: &Desk, bits: u8, on: u8, when: &str) {
    for name in ["A", "B"] {
        assert_eq!(
            desk.pc(name).locks() & bits,
            on,
            "{name} {when}: {}",
            desk.report()
        );
    }
}

/// A lock switched on while A controls B is still on after the mouse goes
/// home and comes back. The controlling PC wins the hand-off, so if A did not
/// follow the change, returning to B would switch it off again (the Windows
/// hook used to swallow the key A injects to follow).
#[tokio::test(flavor = "current_thread")]
async fn a_lock_typed_on_the_peer_survives_leaving_and_returning() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b).await;
            settle(&desk).await;
            for (key, bit) in [(KEY_CAPSLOCK, CAPS), (KEY_NUMLOCK, NUM)] {
                for on in [bit, 0] {
                    desk.move_mouse(1200.0, 0.0).await;
                    desk.wait_focus("B").await;
                    desk.key_tap_on("A", key).await;
                    wait_locks(&desk, "B", bit, on).await;
                    settle(&desk).await;
                    assert_locks(&desk, bit, on, "while controlling B");
                    let before = taps(&desk, "A") + taps(&desk, "B");

                    desk.move_mouse(-1200.0, 0.0).await;
                    desk.wait_focus("A").await;
                    settle(&desk).await;
                    assert_locks(&desk, bit, on, "back on A");

                    desk.move_mouse(1200.0, 0.0).await;
                    desk.wait_focus("B").await;
                    settle(&desk).await;
                    assert_locks(&desk, bit, on, "on B again");
                    assert_eq!(
                        taps(&desk, "A") + taps(&desk, "B"),
                        before,
                        "the hand-offs had nothing to correct"
                    );

                    desk.move_mouse(-1200.0, 0.0).await;
                    desk.wait_focus("A").await;
                }
            }
        })
        .await;
}

/// Two quick presses end where they started, whether the controlling PC
/// follows a captured key by itself (GNOME) or not (Windows).
#[tokio::test(flavor = "current_thread")]
async fn two_quick_presses_on_the_peer_cancel_out() {
    init_log();
    LocalSet::new()
        .run_until(async {
            for follows in [false, true] {
                let desk = desk_with(|b| b).await;
                desk.pc("A").state().locks_follow_captured_keys = follows;
                settle(&desk).await;
                desk.move_mouse(1200.0, 0.0).await;
                desk.wait_focus("B").await;

                desk.key_tap_on("A", KEY_CAPSLOCK).await;
                desk.key_tap_on("A", KEY_CAPSLOCK).await;
                desk.wait_until("B gets both presses", Duration::from_secs(5), |desk| {
                    taps(desk, "B") >= 2
                })
                .await;
                settle(&desk).await;
                assert_locks(&desk, CAPS, 0, "after two presses");
                assert_eq!(taps(&desk, "B"), 2, "only the forwarded keys");
            }
        })
        .await;
}

/// Caps Lock pressed on the keyboard of the PC being controlled.
#[tokio::test(flavor = "current_thread")]
async fn a_lock_key_on_the_controlled_pcs_own_keyboard_reaches_the_controller() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b).await;
            settle(&desk).await;
            desk.move_mouse(1200.0, 0.0).await;
            desk.wait_focus("B").await;

            desk.key_tap_on("B", KEY_CAPSLOCK).await;
            wait_locks(&desk, "A", CAPS, CAPS).await;
            settle(&desk).await;
            assert_locks(&desk, CAPS, CAPS, "after B's own key");
            assert_eq!(taps(&desk, "A"), 1, "A followed once");
            assert_eq!(taps(&desk, "B"), 0, "A's echo must not bounce back");
        })
        .await;
}

/// The same desk driven the other way: B's mouse and keyboard control A.
#[tokio::test(flavor = "current_thread")]
async fn lock_sync_works_when_the_other_pc_controls() {
    init_log();
    LocalSet::new()
        .run_until(async {
            let desk = desk_with(|b| b).await;
            settle(&desk).await;
            desk.move_mouse_on("B", -1200.0, 0.0).await;
            desk.wait_focus_from("B", "A").await;

            desk.key_tap_on("B", KEY_CAPSLOCK).await;
            wait_locks(&desk, "A", CAPS, CAPS).await;
            settle(&desk).await;
            assert_locks(&desk, CAPS, CAPS, "while B controls A");

            desk.move_mouse_on("B", 1200.0, 0.0).await;
            desk.wait_focus_from("B", "B").await;
            desk.move_mouse_on("B", -1200.0, 0.0).await;
            desk.wait_focus_from("B", "A").await;
            settle(&desk).await;
            assert_locks(&desk, CAPS, CAPS, "on A again");
        })
        .await;
}
