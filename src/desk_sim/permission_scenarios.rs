//! What a device may do, decided on one PC and checked on the screens: deny
//! (for good or for a while), per-direction permissions, session grants, the
//! pairing window and an imported policy.
//!
//! The rules themselves have unit tests (`devices.rs`, `listen.rs`). Here the
//! user's click goes through the real service, and what counts is whether
//! the other PC's mouse, keyboard and clipboard still get in, on the live
//! session and after a new Connect.

use std::time::Duration;

use input_capture::Position;
use input_event::{Event, KeyboardEvent};
use lan_mouse_ipc::{
    AsyncFrontendEventReader, Capabilities, DirectionPolicy, FrontendEvent, FrontendRequest,
};

use super::connection_scenarios::{
    a_request_shows_up, fingerprint, frontend, linked, next_pending, press_connect, run,
    wait_linked,
};
use super::{Desk, Focus};

const KEY_A: u32 = 30;

/// A (with the mouse) and B at its right, each configured with the other;
/// loopback is trusted by address, so they are linked without a prompt.
fn desk() -> super::DeskBuilder {
    Desk::builder()
        .pc("A", 1920, 1080)
        .pc("B", 1920, 1080)
        .place("B", Position::Right, "A")
        .place("A", Position::Left, "B")
}

/// A has B configured; B knows nobody and has to say yes.
async fn strangers() -> Desk {
    Desk::builder()
        .pc("A", 1920, 1080)
        .pc("B", 1920, 1080)
        .place("B", Position::Right, "A")
        .untrusted()
        .without_link_wait()
        .start()
        .await
}

fn only(capabilities: Capabilities) -> DirectionPolicy {
    DirectionPolicy {
        allowed: true,
        capabilities,
    }
}

/// `key` presses the app on `name` got from the other PC.
fn keys_typed(desk: &Desk, name: &str, key: u32) -> usize {
    desk.pc(name)
        .state()
        .injected_other
        .iter()
        .filter(|event| {
            matches!(event, Event::Keyboard(KeyboardEvent::Key { key: k, state: 1, .. }) if *k == key)
        })
        .count()
}

async fn to_b(desk: &Desk) {
    desk.approach_edge("A", Position::Right, 0.5).await;
    desk.move_mouse(80.0, 0.0).await;
    desk.wait_focus("B").await;
}

/// A's mouse is pushed at the edge and neither moves B's cursor nor leaves A.
async fn assert_kept_out(desk: &Desk, why: &str) {
    let before = desk.pc("B").state().injected_motions;
    desk.approach_edge("A", Position::Right, 0.5).await;
    desk.move_mouse(200.0, 0.0).await;
    desk.wait_until("the cursor is on A", Duration::from_secs(5), |d| {
        d.focus() == Focus::On("A")
    })
    .await;
    assert_eq!(
        desk.pc("B").state().injected_motions,
        before,
        "{why}: A moved B's cursor\n{}",
        desk.report()
    );
    desk.move_mouse(-300.0, 0.0).await;
}

async fn unlinked(desk: &Desk, name: &'static str) {
    desk.wait_until("the link dropped", Duration::from_secs(10), |d| {
        !linked(d, name)
    })
    .await;
}

/// The next event `pick` accepts.
async fn next_event<T>(
    events: &mut AsyncFrontendEventReader,
    what: &str,
    pick: impl Fn(FrontendEvent) -> Option<T>,
) -> T {
    let wait = async {
        loop {
            match events.next_event(None).await {
                Ok(Some(event)) => {
                    if let Some(found) = pick(event) {
                        return found;
                    }
                }
                other => panic!("desk-sim: IPC ended waiting for {what}: {other:?}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("desk-sim: no {what} within 10 s"))
}

// -------------------------------------------------------------------- deny

/// B denies A while A's mouse is on B: the cursor goes home, nothing stays
/// pressed, and A stays out when it presses Connect and after B restarts.
#[test]
fn denying_the_pc_that_drives_this_one_throws_it_out_for_good() {
    run(async {
        let mut desk = desk().start().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let a_fp = fingerprint(&desk, "A");
        to_b(&desk).await;
        {
            let (_b_events, mut b) = frontend(&desk, "B").await;
            b.request(FrontendRequest::DenyDevice {
                fingerprint: a_fp,
                expires_in: None,
            })
            .await
            .expect("deny");
        }
        unlinked(&desk, "A").await;
        desk.wait_until("the cursor is back on A", Duration::from_secs(10), |d| {
            d.focus() == Focus::On("A")
        })
        .await;
        let stuck = desk.stuck_inputs();
        assert!(stuck.is_empty(), "left pressed: {stuck:?}");

        for when in ["after the deny", "after B restarted"] {
            let (mut b_events, mut b) = frontend(&desk, "B").await;
            b.request(FrontendRequest::ListPending).await.expect("list");
            press_connect(&desk, &mut a, "A").await;
            assert!(
                !a_request_shows_up(&mut b_events, Duration::from_secs(3)).await,
                "{when}: a denied PC raised a request"
            );
            assert!(!linked(&desk, "A"), "{when}: A got in\n{}", desk.report());
            assert_kept_out(&desk, when).await;
            drop((b_events, b));
            if when == "after the deny" {
                desk.restart("B").await;
            }
        }
    });
}

/// "Deny for a while": A is out until the time is up, then Connect works.
#[test]
fn a_timed_deny_ends_by_itself() {
    run(async {
        let desk = desk().start().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (_b_events, mut b) = frontend(&desk, "B").await;
        b.request(FrontendRequest::DenyDevice {
            fingerprint: fingerprint(&desk, "A"),
            expires_in: Some(4),
        })
        .await
        .expect("deny");
        unlinked(&desk, "A").await;
        press_connect(&desk, &mut a, "A").await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(!linked(&desk, "A"), "A got in early\n{}", desk.report());

        tokio::time::sleep(Duration::from_secs(4)).await;
        press_connect(&desk, &mut a, "A").await;
        desk.wait_until("A is back", Duration::from_secs(20), |d| linked(d, "A"))
            .await;
        to_b(&desk).await;
    });
}

// ------------------------------------------------------------- permissions

/// B allows A's mouse but not its keyboard: on the link that is already up
/// the cursor still crosses and no key arrives; giving the keyboard back
/// works without reconnecting.
#[test]
fn taking_the_keyboard_away_applies_to_the_live_link() {
    run(async {
        let desk = desk().start().await;
        let (_b_events, mut b) = frontend(&desk, "B").await;
        let a_fp = fingerprint(&desk, "A");
        to_b(&desk).await;
        desk.key_tap_on("A", KEY_A).await;
        desk.wait_until("the key typed on B", Duration::from_secs(5), |d| {
            keys_typed(d, "B", KEY_A) == 1
        })
        .await;

        let set = |incoming| FrontendRequest::SetDevicePolicy {
            fingerprint: a_fp.clone(),
            incoming,
            outgoing: DirectionPolicy::allow_all(),
        };
        b.request(set(only(Capabilities::POINTER)))
            .await
            .expect("pointer only");
        tokio::time::sleep(Duration::from_millis(300)).await;
        desk.key_tap_on("A", KEY_A).await;
        let motions = desk.pc("B").state().injected_motions;
        desk.move_mouse(60.0, 30.0).await;
        desk.wait_until("the mouse still moves on B", Duration::from_secs(5), |d| {
            d.pc("B").state().injected_motions > motions
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(keys_typed(&desk, "B", KEY_A), 1, "a key got through");
        assert!(linked(&desk, "A"), "the link stays\n{}", desk.report());

        b.request(set(DirectionPolicy::allow_all()))
            .await
            .expect("allow again");
        tokio::time::sleep(Duration::from_millis(300)).await;
        desk.key_tap_on("A", KEY_A).await;
        desk.wait_until("keys work again", Duration::from_secs(5), |d| {
            keys_typed(d, "B", KEY_A) == 2
        })
        .await;
    });
}

/// B switches "may control this PC" off for A and on again.
#[test]
fn switching_incoming_control_off_drops_the_link_until_it_is_on_again() {
    run(async {
        let desk = desk().start().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (_b_events, mut b) = frontend(&desk, "B").await;
        let a_fp = fingerprint(&desk, "A");
        let set = |incoming| FrontendRequest::SetDevicePolicy {
            fingerprint: a_fp.clone(),
            incoming,
            outgoing: DirectionPolicy::allow_all(),
        };
        b.request(set(DirectionPolicy::deny())).await.expect("off");
        // whatever the link does, nothing from A may reach B
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_kept_out(&desk, "incoming control is off").await;
        press_connect(&desk, &mut a, "A").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_kept_out(&desk, "after pressing Connect").await;

        b.request(set(DirectionPolicy::allow_all()))
            .await
            .expect("on");
        press_connect(&desk, &mut a, "A").await;
        desk.wait_until("A linked again", Duration::from_secs(20), |d| {
            linked(d, "A")
        })
        .await;
        to_b(&desk).await;
    });
}

/// A forbids itself to control B: A's cursor stays home, while B may still
/// control A.
#[test]
fn switching_outgoing_control_off_only_stops_that_direction() {
    run(async {
        let desk = desk().start().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        a.request(FrontendRequest::SetDevicePolicy {
            fingerprint: fingerprint(&desk, "B"),
            incoming: DirectionPolicy::allow_all(),
            outgoing: DirectionPolicy::deny(),
        })
        .await
        .expect("no outgoing");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_kept_out(&desk, "outgoing control is off").await;

        desk.wait_until("B linked", Duration::from_secs(20), |d| linked(d, "B"))
            .await;
        desk.approach_edge("B", Position::Left, 0.5).await;
        desk.move_mouse_on("B", -80.0, 0.0).await;
        desk.wait_focus_from("B", "A").await;
    });
}

/// A may read B's clipboard and not write it: a copy on B pastes on A, a
/// copy on A never replaces what B has.
#[test]
fn a_device_without_clipboard_write_cannot_change_this_clipboard() {
    run(async {
        let desk = desk().start().await;
        let (_b_events, mut b) = frontend(&desk, "B").await;
        b.request(FrontendRequest::SetDevicePolicy {
            fingerprint: fingerprint(&desk, "A"),
            incoming: only(Capabilities(
                Capabilities::POINTER.0 | Capabilities::KEYBOARD.0 | Capabilities::CLIPBOARD_READ.0,
            )),
            outgoing: DirectionPolicy::allow_all(),
        })
        .await
        .expect("read only");
        tokio::time::sleep(Duration::from_millis(300)).await;

        desk.copy_text("B", "from B");
        let from_b = desk.paste("B");
        desk.wait_paste("A", &from_b).await;

        desk.copy_text("A", "from A");
        desk.hold("B keeps its clipboard", Duration::from_secs(3), |d| {
            d.paste("B") == from_b
        })
        .await;
    });
}

// ----------------------------------------------------------- session grant

/// "Only this time": A gets in without becoming a known device. When its
/// session ends the grant is gone, and B has to be asked again.
#[test]
fn a_session_grant_ends_with_the_session() {
    run(async {
        let mut desk = strangers().await;
        let a_fp = fingerprint(&desk, "A");
        {
            let (_a_events, mut a) = frontend(&desk, "A").await;
            let (mut b_events, mut b) = frontend(&desk, "B").await;
            b.request(FrontendRequest::ListPending).await.expect("list");
            press_connect(&desk, &mut a, "A").await;
            let pending = next_pending(&mut b_events, Duration::from_secs(10)).await;
            assert_eq!(pending.fingerprint, a_fp);
            b.request(FrontendRequest::GrantSession {
                fingerprint: pending.fingerprint,
                name: Some("guest".into()),
                position: Some(lan_mouse_ipc::Position::Left),
                incoming: only(Capabilities::POINTER),
            })
            .await
            .expect("grant");
            desk.wait_until("A is in", Duration::from_secs(20), |d| linked(d, "A"))
                .await;
            to_b(&desk).await;
            desk.key_tap_on("A", KEY_A).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(keys_typed(&desk, "B", KEY_A), 0, "pointer only");
            desk.move_mouse(-400.0, 0.0).await;
            desk.wait_focus("A").await;

            let saved = std::fs::read_to_string(
                desk.pc("B").env.root().join("config/lan-mouse/config.toml"),
            )
            .expect("B's config");
            assert!(
                !saved.contains(&a_fp),
                "a session grant was saved:\n{saved}"
            );
        }

        desk.restart("A").await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        b.request(FrontendRequest::ListPending).await.expect("list");
        press_connect(&desk, &mut a, "A").await;
        let again = next_pending(&mut b_events, Duration::from_secs(15)).await;
        assert_eq!(again.fingerprint, a_fp, "B is asked again");
        assert!(!linked(&desk, "A"), "A got in unasked\n{}", desk.report());
    });
}

// ---------------------------------------------------------- pairing window

/// Pairing mode with "pointer only": the first stranger gets in without a
/// prompt, with those permissions only; the window closes behind it and B is
/// told who came in. A second stranger has to ask.
#[test]
fn the_pairing_window_takes_one_device_with_its_permissions() {
    run(async {
        let desk = Desk::builder()
            .pc("A", 1920, 1080)
            .pc("B", 1920, 1080)
            .pc("C", 1920, 1080)
            .place("B", Position::Right, "A")
            .place("B", Position::Left, "C")
            .untrusted()
            .without_link_wait()
            .start()
            .await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        let (_c_events, mut c) = frontend(&desk, "C").await;
        // C's link dials by itself from the start; keep it out of the way
        for (handle, _, _) in desk.pc("C").clients.get_client_states() {
            c.request(FrontendRequest::Activate(handle, false))
                .await
                .expect("C waits");
        }
        desk.wait_until("C waits", Duration::from_secs(5), |d| {
            let clients = d.pc("C").clients.get_client_states();
            clients.iter().all(|(_, _, state)| !state.active)
        })
        .await;
        b.request(FrontendRequest::StartPairingScoped {
            seconds: 60,
            incoming: only(Capabilities::POINTER),
            outgoing: DirectionPolicy::deny(),
        })
        .await
        .expect("pairing");
        next_event(&mut b_events, "open pairing window", |event| {
            matches!(event, FrontendEvent::PairingActive(true)).then_some(())
        })
        .await;

        press_connect(&desk, &mut a, "A").await;
        let review = next_event(&mut b_events, "pairing review", |event| match event {
            FrontendEvent::PairingReview(devices) => Some(devices),
            _ => None,
        })
        .await;
        assert_eq!(
            review
                .iter()
                .map(|device| device.fingerprint.clone())
                .collect::<Vec<_>>(),
            [fingerprint(&desk, "A")]
        );
        next_event(&mut b_events, "closed pairing window", |event| {
            matches!(event, FrontendEvent::PairingActive(false)).then_some(())
        })
        .await;
        desk.wait_until("A is in", Duration::from_secs(20), |d| linked(d, "A"))
            .await;
        to_b(&desk).await;
        desk.key_tap_on("A", KEY_A).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(keys_typed(&desk, "B", KEY_A), 0, "pointer only");

        press_connect(&desk, &mut c, "C").await;
        let pending = next_pending(&mut b_events, Duration::from_secs(15)).await;
        assert_eq!(
            pending.fingerprint,
            fingerprint(&desk, "C"),
            "the second device has to ask"
        );
        assert!(!linked(&desk, "C"), "C got in\n{}", desk.report());
    });
}

// ------------------------------------------------------------------ import

async fn exported(
    events: &mut AsyncFrontendEventReader,
    requests: &mut lan_mouse_ipc::AsyncFrontendRequestWriter,
) -> serde_json::Value {
    requests
        .request(FrontendRequest::ExportPolicy)
        .await
        .expect("export");
    let json = next_event(events, "exported policy", |event| match event {
        FrontendEvent::PolicyExport { json } => Some(json),
        _ => None,
    })
    .await;
    serde_json::from_str(&json).expect("the export is JSON")
}

/// An imported policy that denies A takes effect on the session A has open,
/// like pressing Deny, and not only on its next connection.
#[test]
fn importing_a_policy_that_denies_a_device_throws_it_out() {
    run(async {
        let desk = desk().start().await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        let a_fp = fingerprint(&desk, "A");
        to_b(&desk).await;
        let mut policy = exported(&mut b_events, &mut b).await;
        policy["devices"] = serde_json::json!([]);
        policy["denied"] = serde_json::json!([{ "fingerprint": a_fp }]);
        b.request(FrontendRequest::ImportPolicy {
            json: policy.to_string(),
        })
        .await
        .expect("import");
        unlinked(&desk, "A").await;
        desk.wait_until("the cursor is back on A", Duration::from_secs(10), |d| {
            d.focus() == Focus::On("A")
        })
        .await;
        assert_kept_out(&desk, "denied by the imported policy").await;
    });
}

/// An imported policy that forbids controlling A stops B's own mouse too.
#[test]
fn importing_a_policy_applies_the_outgoing_direction() {
    run(async {
        let desk = desk().start().await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        desk.approach_edge("B", Position::Left, 0.5).await;
        desk.move_mouse_on("B", -80.0, 0.0).await;
        desk.wait_focus_from("B", "A").await;
        desk.move_mouse_on("B", 400.0, 0.0).await;
        desk.wait_focus_from("B", "B").await;

        let mut policy = exported(&mut b_events, &mut b).await;
        policy["devices"] = serde_json::json!([{
            "fingerprint": fingerprint(&desk, "A"),
            "name": "A",
            "incoming": DirectionPolicy::allow_all(),
            "outgoing": DirectionPolicy::deny(),
        }]);
        b.request(FrontendRequest::ImportPolicy {
            json: policy.to_string(),
        })
        .await
        .expect("import");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let before = desk.pc("A").state().injected_motions;
        desk.approach_edge("B", Position::Left, 0.5).await;
        desk.move_mouse_on("B", -200.0, 0.0).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            desk.pc("A").state().injected_motions,
            before,
            "B still controls A\n{}",
            desk.report()
        );
    });
}

/// A broken policy file changes nothing: B says so and A stays in.
#[test]
fn a_broken_policy_file_changes_nothing() {
    run(async {
        let desk = desk().start().await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        let before = exported(&mut b_events, &mut b).await;
        for json in [
            "not json".to_string(),
            serde_json::json!({ "devices": [], "address_rules": [],
                "denied": [{ "fingerprint": "nonsense" }] })
            .to_string(),
        ] {
            b.request(FrontendRequest::ImportPolicy { json })
                .await
                .expect("import");
            next_event(&mut b_events, "error", |event| match event {
                FrontendEvent::Error(e) if e.contains("invalid policy") => Some(()),
                _ => None,
            })
            .await;
        }
        assert_eq!(exported(&mut b_events, &mut b).await, before);
        wait_linked(&desk, "still linked", Duration::from_secs(5)).await;
        to_b(&desk).await;
    });
}

/// Editing config.toml by hand to revoke A works on the open session too.
#[test]
fn denying_a_device_in_the_config_file_throws_it_out() {
    run(async {
        let desk = desk().start().await;
        let (_b_events, mut b) = frontend(&desk, "B").await;
        let a_fp = fingerprint(&desk, "A");
        b.request(FrontendRequest::SaveConfiguration)
            .await
            .expect("save");
        to_b(&desk).await;
        let path = desk.pc("B").env.root().join("config/lan-mouse/config.toml");
        let mut config: toml_edit::DocumentMut = std::fs::read_to_string(&path)
            .expect("B's config")
            .parse()
            .expect("TOML");
        config["denied_fingerprints"] = toml_edit::value(toml_edit::Array::from_iter([a_fp]));
        std::fs::write(&path, config.to_string()).expect("edit");
        unlinked(&desk, "A").await;
        assert_kept_out(&desk, "revoked in the config file").await;
    });
}
