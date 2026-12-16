//! Keyboard and mouse input between two PCs, whatever happens while a key or
//! a button is down: nothing may stay pressed on either PC, and what is typed
//! or clicked arrives once, complete and in order.
//!
//! Every scenario runs on the pairs of operating systems of the [`inputs`]
//! table. A key that stays down is the worst bug a KVM can have: every key
//! typed afterwards is a shortcut.

use std::{
    future::Future,
    time::{Duration, Instant},
};

use input_capture::Position;
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
};
use lan_mouse_ipc::FrontendRequest;
use tokio::task::LocalSet;

use super::{Desk, Focus, Personality, lock, relay::Impairment};

const LEFTCTRL: u32 = 29;
const LEFTSHIFT: u32 = 42;
const LEFTALT: u32 = 56;
const LEFTMETA: u32 = 125;
const RIGHTCTRL: u32 = 97;
const RIGHTSHIFT: u32 = 54;
const RIGHTALT: u32 = 100;
const RIGHTMETA: u32 = 126;
const MODIFIERS: [u32; 8] = [
    LEFTCTRL, LEFTSHIFT, LEFTALT, LEFTMETA, RIGHTCTRL, RIGHTSHIFT, RIGHTALT, RIGHTMETA,
];
const BUTTONS: [u32; 5] = [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_BACK, BTN_FORWARD];
const KEY_A: u32 = 30;
const KEY_C: u32 = 46;
const KEY_V: u32 = 47;
const KEY_0: u32 = 11;

/// Longest a key may stay down on the other PC once it cannot be told to let
/// go: its connection watchdog has to notice.
const WATCHDOG: Duration = Duration::from_secs(10);
const SOON: Duration = Duration::from_secs(2);

/// Run `scenario` on A with B on its right.
fn run<F: Future<Output = ()>>(
    a: fn() -> Personality,
    b: fn() -> Personality,
    scenario: fn(Desk) -> F,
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
            .pc("A", 1536, 960)
            .pc("B", 2560, 1440)
            .place("B", Position::Right, "A")
            .place("A", Position::Left, "B")
            .personality("A", a())
            .personality("B", b())
            // a perfect network that can be cut
            .impaired(Impairment {
                loss: 0.0,
                jitter: Duration::ZERO,
                duplicate: 0.0,
            })
            .start()
            .await;
        scenario(desk).await;
    }));
}

macro_rules! inputs {
    ($($scenario:ident,)*) => {
        inputs!(@pair gnome_to_windows, gnome, windows; $($scenario,)*);
        inputs!(@pair windows_to_gnome, windows, gnome; $($scenario,)*);
        inputs!(@pair windows_to_windows, windows, windows; $($scenario,)*);
        inputs!(@pair gnome_to_sway, gnome, sway; $($scenario,)*);
    };
    (@pair $pair:ident, $a:ident, $b:ident; $($scenario:ident,)*) => {
        mod $pair {
            $(
                #[test]
                fn $scenario() {
                    super::run(super::Personality::$a, super::Personality::$b, super::$scenario);
                }
            )*
        }
    };
}

inputs! {
    every_modifier_held_while_crossing_comes_up_on_both_pcs,
    every_modifier_held_while_coming_home_comes_up_on_both_pcs,
    every_button_goes_down_and_up_on_the_other_pc_only,
    typing_arrives_once_and_in_order,
    a_double_click_is_two_clicks,
    the_wheel_arrives_complete_and_in_order,
    a_key_that_repeats_stops_with_its_release,
    what_is_typed_at_home_stays_at_home,
    releases_lost_in_a_burst_still_arrive,
    a_lost_network_lets_go_of_everything,
    quitting_lets_go_of_everything_on_the_other_pc,
    the_other_pc_restarting_comes_back_with_nothing_held,
    turning_the_link_off_lets_go_of_everything,
    the_home_hotkey_lets_go_of_everything,
    the_release_chord_leaves_no_modifier_behind,
    a_release_nobody_saw_ends_with_the_return,
}

async fn cross(desk: &Desk) {
    desk.approach_edge("A", Position::Right, 0.5).await;
    desk.move_mouse_on("A", 200.0, 0.0).await;
    desk.wait_focus("B").await;
}

async fn come_home(desk: &Desk) {
    desk.move_mouse_on("A", -900.0, 0.0).await;
    desk.wait_focus("A").await;
}

/// No app on any PC believes a key or a button is down that nobody holds.
async fn nothing_stuck(desk: &Desk, what: &str, within: Duration) {
    desk.wait_until(&format!("nothing stays down: {what}"), within, |desk| {
        desk.stuck_inputs().is_empty()
    })
    .await;
}

/// Ctrl, Shift and the left button go down on B.
async fn hold_on_b(desk: &Desk) {
    desk.key_on("A", LEFTCTRL, 1).await;
    desk.key_on("A", LEFTSHIFT, 1).await;
    desk.button_on("A", BTN_LEFT, 1).await;
    desk.wait_until("B has them down", SOON, |desk| {
        let state = desk.pc("B").state();
        state.app_keys.len() == 2 && state.app_buttons.len() == 1
    })
    .await;
}

async fn let_go(desk: &Desk) {
    desk.button_on("A", BTN_LEFT, 0).await;
    desk.key_on("A", LEFTSHIFT, 0).await;
    desk.key_on("A", LEFTCTRL, 0).await;
}

/// B itself let go, with the keys and the button still held on A.
async fn b_let_go(desk: &Desk, within: Duration) {
    desk.wait_until("B let go", within, |desk| {
        let state = desk.pc("B").state();
        state.app_keys.is_empty() && state.app_buttons.is_empty()
    })
    .await;
}

/// The key, button and wheel events B's apps got so far.
fn received(desk: &Desk) -> Vec<Event> {
    desk.pc("B")
        .state()
        .injected_other
        .iter()
        .filter(|event| !matches!(event, Event::Keyboard(KeyboardEvent::Modifiers { .. })))
        .map(|event| match *event {
            Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => key_event(key, state),
            Event::Pointer(PointerEvent::Button { button, state, .. }) => {
                button_event(button, state)
            }
            other => other,
        })
        .collect()
}

fn key_event(key: u32, state: u8) -> Event {
    Event::Keyboard(KeyboardEvent::Key {
        time: 0,
        key,
        state,
    })
}

fn button_event(button: u32, state: u32) -> Event {
    Event::Pointer(PointerEvent::Button {
        time: 0,
        button,
        state,
    })
}

/// B's apps got exactly `expected`, and get nothing more.
async fn b_receives(desk: &Desk, expected: &[Event]) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while received(desk).len() < expected.len() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // the late copies of the releases must not show up as input
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(received(desk), expected, "{}", desk.report());
}

/// Ctrl is held when the pointer crosses and let go on the other PC: the bug
/// that left it pressed on Windows.
async fn every_modifier_held_while_crossing_comes_up_on_both_pcs(desk: Desk) {
    for key in MODIFIERS {
        desk.key_on("A", key, 1).await;
        assert!(desk.pc("A").state().app_keys.contains(&key));
        cross(&desk).await;
        // the keyboard repeats a held key, so B gets it too
        desk.key_on("A", key, 1).await;
        desk.wait_until("the held key reaches B", SOON, |desk| {
            desk.pc("B").state().app_keys.contains(&key)
        })
        .await;
        desk.key_on("A", key, 0).await;
        nothing_stuck(&desk, &format!("key {key} let go on B"), SOON).await;
        come_home(&desk).await;
        nothing_stuck(&desk, &format!("key {key}, back home"), SOON).await;
    }
}

async fn every_modifier_held_while_coming_home_comes_up_on_both_pcs(desk: Desk) {
    for key in MODIFIERS {
        cross(&desk).await;
        desk.key_on("A", key, 1).await;
        desk.wait_until("the key is down on B", SOON, |desk| {
            desk.pc("B").state().app_keys.contains(&key)
        })
        .await;
        come_home(&desk).await;
        desk.wait_until("B lets go when it is left", SOON, |desk| {
            desk.pc("B").state().app_keys.is_empty()
        })
        .await;
        // the key is still held: it repeats at home, then comes up there
        desk.key_on("A", key, 1).await;
        desk.key_on("A", key, 0).await;
        nothing_stuck(&desk, &format!("key {key} let go at home"), SOON).await;
    }
}

async fn every_button_goes_down_and_up_on_the_other_pc_only(desk: Desk) {
    cross(&desk).await;
    let mut expected = Vec::new();
    for button in BUTTONS {
        for state in [1, 0] {
            desk.button_on("A", button, state).await;
            expected.push(button_event(button, state));
            assert!(
                desk.pc("A").state().app_buttons.is_empty(),
                "button {button:#x} clicked on A too"
            );
        }
    }
    b_receives(&desk, &expected).await;
}

/// Fast typing with shortcuts in between: one key out of place makes Ctrl+C
/// a "c", or the next letter a shortcut.
async fn typing_arrives_once_and_in_order(desk: Desk) {
    cross(&desk).await;
    let mut expected = Vec::new();
    for round in 0..20 {
        let letter = 16 + round % 10;
        for (key, state) in [
            (letter, 1),
            (KEY_A, 1), // rolled over: the next key before the last is up
            (letter, 0),
            (KEY_A, 0),
            (LEFTCTRL, 1),
            (KEY_C, 1),
            (KEY_C, 0),
            (KEY_V, 1),
            (KEY_V, 0),
            (LEFTCTRL, 0),
        ] {
            desk.key_on("A", key, state).await;
            expected.push(key_event(key, state));
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    b_receives(&desk, &expected).await;
}

async fn a_double_click_is_two_clicks(desk: Desk) {
    cross(&desk).await;
    let mut expected = Vec::new();
    for state in [1, 0, 1, 0] {
        desk.button_on("A", BTN_LEFT, state).await;
        expected.push(button_event(BTN_LEFT, state));
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    b_receives(&desk, &expected).await;
}

async fn the_wheel_arrives_complete_and_in_order(desk: Desk) {
    cross(&desk).await;
    let mut expected = Vec::new();
    // down, up and sideways, and the small steps of a high-resolution wheel
    for (axis, value) in [(0, 120), (0, 120), (0, -120), (1, 120), (0, 15), (1, -30)].repeat(5) {
        lock(&desk.pc("A").screen).local_wheel(axis, value);
        expected.push(Event::Pointer(PointerEvent::AxisDiscrete120 {
            axis,
            value,
        }));
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    b_receives(&desk, &expected).await;
}

async fn a_key_that_repeats_stops_with_its_release(desk: Desk) {
    cross(&desk).await;
    for _ in 0..30 {
        desk.key_on("A", KEY_A, 1).await;
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    desk.key_on("A", KEY_A, 0).await;
    nothing_stuck(&desk, "the repeating key", SOON).await;
    let so_far = received(&desk);
    assert_eq!(so_far.last(), Some(&key_event(KEY_A, 0)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(received(&desk), so_far, "it went on after the release");
}

async fn what_is_typed_at_home_stays_at_home(desk: Desk) {
    cross(&desk).await;
    come_home(&desk).await;
    let before = received(&desk);
    for key in [KEY_A, LEFTCTRL] {
        desk.key_on("A", key, 1).await;
        desk.key_on("A", key, 0).await;
    }
    desk.button_on("A", BTN_LEFT, 1).await;
    desk.button_on("A", BTN_LEFT, 0).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(received(&desk), before, "B got input meant for A");
    nothing_stuck(&desk, "typed at home", SOON).await;
}

/// Wi-Fi drops everything for a moment, just when all is let go.
async fn releases_lost_in_a_burst_still_arrive(desk: Desk) {
    cross(&desk).await;
    hold_on_b(&desk).await;
    desk.network_down(true);
    let_go(&desk).await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    desk.network_down(false);
    nothing_stuck(&desk, "released during the burst", Duration::from_secs(1)).await;
    assert_eq!(desk.focus(), Focus::On("B"), "still driving B");
}

async fn a_lost_network_lets_go_of_everything(desk: Desk) {
    cross(&desk).await;
    hold_on_b(&desk).await;
    desk.network_down(true);
    b_let_go(&desk, WATCHDOG).await;
    let_go(&desk).await;
    desk.network_down(false);
    nothing_stuck(&desk, "after the network came back", WATCHDOG).await;
}

async fn quitting_lets_go_of_everything_on_the_other_pc(mut desk: Desk) {
    cross(&desk).await;
    hold_on_b(&desk).await;
    desk.restart("A").await;
    b_let_go(&desk, WATCHDOG).await;
    let_go(&desk).await;
    nothing_stuck(&desk, "after A's restart", SOON).await;
}

async fn the_other_pc_restarting_comes_back_with_nothing_held(mut desk: Desk) {
    cross(&desk).await;
    hold_on_b(&desk).await;
    desk.restart("B").await;
    b_let_go(&desk, WATCHDOG).await;
    let_go(&desk).await;
    nothing_stuck(&desk, "after B's restart", WATCHDOG).await;
}

async fn turning_the_link_off_lets_go_of_everything(desk: Desk) {
    cross(&desk).await;
    hold_on_b(&desk).await;
    let handle = desk.pc("A").clients.get_client_states()[0].0;
    let (_events, mut requests) =
        lan_mouse_ipc::connect_async_at(&desk.pc("A").ipc_socket(), Some(Duration::from_secs(5)))
            .await
            .expect("ipc");
    requests
        .request(FrontendRequest::Activate(handle, false))
        .await
        .expect("deactivate");
    b_let_go(&desk, WATCHDOG).await;
    desk.wait_focus("A").await;
    let_go(&desk).await;
    nothing_stuck(&desk, "after the link was turned off", SOON).await;
}

async fn the_home_hotkey_lets_go_of_everything(desk: Desk) {
    cross(&desk).await;
    hold_on_b(&desk).await;
    desk.key_chord_on("A", &[RIGHTALT, RIGHTSHIFT, KEY_0]).await;
    desk.wait_focus("A").await;
    b_let_go(&desk, SOON).await;
    let_go(&desk).await;
    nothing_stuck(&desk, "after the hotkey", SOON).await;
}

/// The four keys of the chord are down on B at the moment it is left.
async fn the_release_chord_leaves_no_modifier_behind(desk: Desk) {
    cross(&desk).await;
    desk.key_chord_on("A", &[LEFTCTRL, LEFTSHIFT, LEFTMETA, LEFTALT])
        .await;
    desk.wait_focus("A").await;
    b_let_go(&desk, SOON).await;
    nothing_stuck(&desk, "after the chord", SOON).await;
}

/// Ctrl+Alt+Del or the lock screen while driving B: the keys come up where
/// no program can see it. Coming home must still free them on B.
async fn a_release_nobody_saw_ends_with_the_return(desk: Desk) {
    cross(&desk).await;
    desk.key_on("A", LEFTCTRL, 1).await;
    desk.key_on("A", LEFTALT, 1).await;
    desk.wait_until("both are down on B", SOON, |desk| {
        desk.pc("B").state().app_keys.len() == 2
    })
    .await;
    for key in [LEFTCTRL, LEFTALT] {
        lock(&desk.pc("A").screen).key_up_unseen(key);
    }
    come_home(&desk).await;
    nothing_stuck(&desk, "after coming home", SOON).await;
}
