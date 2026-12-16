//! The remaining switches and buttons of the window, pressed on a running
//! desk: clipboard on/off, the port, restarting capture and emulation, the
//! card's addresses and pinned certificate, removing a card, keys allowed by
//! hand, the address rules and the history.
//!
//! As in `frontend_scenarios`, the request goes through the real IPC to a
//! real service, and what counts is what it changes on the two screens.

use std::time::Duration;

use input_capture::Position;
use lan_mouse_ipc::{
    AsyncFrontendEventReader, AsyncFrontendRequestWriter, Capabilities, ClientHandle,
    DirectionPolicy, EdgeMapping, FrontendEvent, FrontendRequest,
};

use super::{
    Desk,
    connection_scenarios::{
        a_request_shows_up, crosses_and_back, fingerprint, frontend, linked, press_connect, run,
        wait_linked,
    },
    free_udp_port,
};

/// A (with the mouse) and B at its right, each configured with the other.
async fn linked_desk() -> Desk {
    Desk::builder()
        .pc("A", 1920, 1080)
        .pc("B", 1920, 1080)
        .place("B", Position::Right, "A")
        .place("A", Position::Left, "B")
        .start()
        .await
}

/// A has B configured; B knows nobody.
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

/// The only client `name` has.
fn card(desk: &Desk, name: &str) -> ClientHandle {
    let clients = desk.pc(name).clients.get_client_states();
    assert_eq!(clients.len(), 1, "{name} has one card");
    clients[0].0
}

async fn send(requests: &mut AsyncFrontendRequestWriter, request: FrontendRequest) {
    requests.request(request).await.expect("ipc request");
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

async fn next_error(events: &mut AsyncFrontendEventReader, what: &str) -> String {
    next_event(events, what, |event| match event {
        FrontendEvent::Error(message) => Some(message),
        _ => None,
    })
    .await
}

async fn unlinked(desk: &Desk, name: &'static str, what: &str) {
    desk.wait_until(what, Duration::from_secs(10), |d| !linked(d, name))
        .await;
}

fn pasted(desk: &Desk, name: &str) -> Option<String> {
    let text = desk.paste(name);
    let text = text.get(input_clipboard::Format::Text)?;
    Some(String::from_utf8_lossy(text).into_owned())
}

async fn wait_pasted(desk: &Desk, name: &str, text: &str) {
    let what = format!("{text:?} pastes on {name}");
    desk.wait_until(&what, Duration::from_secs(10), |d| {
        pasted(d, name).as_deref() == Some(text)
    })
    .await;
}

// --------------------------------------------------------------- clipboard

/// Switched off on one PC, nothing copied on either side crosses; the switch
/// survives a restart; switched on again, the current copy arrives without
/// having to copy it once more.
#[test]
fn the_clipboard_switch_stops_and_resumes_both_directions() {
    run(async {
        let mut desk = linked_desk().await;
        desk.copy_text("A", "before");
        wait_pasted(&desk, "B", "before").await;

        {
            let (mut events, mut requests) = frontend(&desk, "B").await;
            send(&mut requests, FrontendRequest::SetClipboardEnabled(false)).await;
            next_event(&mut events, "clipboard off", |event| match event {
                FrontendEvent::ClipboardStatus(status) if !status.enabled => Some(()),
                _ => None,
            })
            .await;
        }
        for when in ["switched off", "after a restart"] {
            let (a, b) = (format!("A {when}"), format!("B {when}"));
            desk.copy_text("A", &a);
            desk.copy_text("B", &b);
            desk.hold("nothing crosses", Duration::from_secs(1), |d| {
                pasted(d, "A") == Some(a.clone()) && pasted(d, "B") == Some(b.clone())
            })
            .await;
            if when == "switched off" {
                desk.restart("B").await;
                wait_linked(&desk, "B is back", Duration::from_secs(20)).await;
            }
        }

        let (mut events, mut requests) = frontend(&desk, "B").await;
        send(&mut requests, FrontendRequest::SetClipboardEnabled(true)).await;
        next_event(&mut events, "clipboard on", |event| match event {
            FrontendEvent::ClipboardStatus(status) if status.enabled && status.available => {
                Some(())
            }
            _ => None,
        })
        .await;
        desk.copy_text("B", "on again");
        wait_pasted(&desk, "A", "on again").await;
        desk.copy_text("A", "both ways");
        wait_pasted(&desk, "B", "both ways").await;
    });
}

// -------------------------------------------------------------------- port

/// The port changed in the settings is the one other PCs reach from then on,
/// also after a restart.
#[test]
fn a_changed_port_is_where_the_other_pc_connects() {
    run(async {
        let mut desk = linked_desk().await;
        let (old, new) = (desk.pc("B").port, free_udp_port());
        {
            let (mut events, mut requests) = frontend(&desk, "B").await;
            send(&mut requests, FrontendRequest::ChangePort(new)).await;
            let answer = next_event(&mut events, "the new port", |event| match event {
                FrontendEvent::PortChanged(port, error) if port != old || error.is_some() => {
                    Some((port, error))
                }
                _ => None,
            })
            .await;
            assert_eq!(answer, (new, None));
        }
        let (_events, mut requests) = frontend(&desk, "A").await;
        let b = card(&desk, "A");
        send(&mut requests, FrontendRequest::UpdatePort(b, new)).await;
        press_connect(&desk, &mut requests, "A").await;
        wait_linked(&desk, "A reaches the new port", Duration::from_secs(20)).await;
        desk.wait_until("the old port is free", Duration::from_secs(20), |_| {
            std::net::UdpSocket::bind(("0.0.0.0", old)).is_ok()
        })
        .await;
        crosses_and_back(&desk).await;

        desk.restart("B").await;
        wait_linked(&desk, "the port was saved", Duration::from_secs(20)).await;
    });
}

/// A port another program holds is refused with the reason, and the running
/// link does not notice.
#[test]
fn a_port_in_use_is_refused_and_the_link_stays() {
    run(async {
        let desk = linked_desk().await;
        let taken = std::net::UdpSocket::bind(("0.0.0.0", 0)).expect("a port");
        let port = taken.local_addr().expect("address").port();
        let (mut events, mut requests) = frontend(&desk, "B").await;
        send(&mut requests, FrontendRequest::ChangePort(port)).await;
        let (still, error) = next_event(&mut events, "the refusal", |event| match event {
            FrontendEvent::PortChanged(port, Some(error)) => Some((port, error)),
            _ => None,
        })
        .await;
        assert_eq!(still, desk.pc("B").port);
        assert!(!error.is_empty());
        desk.hold("the link stays", Duration::from_secs(1), |d| linked(d, "A"))
            .await;
        crosses_and_back(&desk).await;
    });
}

// ------------------------------------------------------ capture, emulation

/// "Enable" next to a stopped capture or emulation starts it again: after
/// the OS ended B's input sessions, A drives B and B drives A.
#[test]
fn the_enable_buttons_restart_input_the_os_ended() {
    run(async {
        let desk = linked_desk().await;
        crosses_and_back(&desk).await;
        let (_events, mut requests) = frontend(&desk, "B").await;
        desk.pc("B").state().suspend();
        tokio::time::sleep(Duration::from_millis(500)).await;
        desk.pc("B").state().resume();
        send(&mut requests, FrontendRequest::EnableEmulation).await;
        send(&mut requests, FrontendRequest::EnableCapture).await;
        wait_linked(&desk, "both linked", Duration::from_secs(20)).await;
        crosses_and_back(&desk).await;

        desk.approach_edge("B", Position::Left, 0.5).await;
        desk.move_mouse_on("B", -80.0, 0.0).await;
        desk.wait_focus_from("B", "A").await;
        desk.move_mouse_on("B", 400.0, 0.0).await;
        desk.wait_focus_from("B", "B").await;
    });
}

/// Pressed while everything works, the same buttons break nothing.
#[test]
fn the_enable_buttons_are_harmless_on_a_working_pc() {
    run(async {
        let desk = linked_desk().await;
        for name in ["A", "B"] {
            let (_events, mut requests) = frontend(&desk, name).await;
            send(&mut requests, FrontendRequest::EnableCapture).await;
            send(&mut requests, FrontendRequest::EnableEmulation).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        crosses_and_back(&desk).await;
    });
}

// -------------------------------------------------------------------- card

/// Removing the card while the mouse is on that PC brings the mouse home and
/// closes the edge, also after a restart.
#[test]
fn removing_the_card_brings_the_mouse_home_for_good() {
    run(async {
        let mut desk = linked_desk().await;
        desk.approach_edge("A", Position::Right, 0.5).await;
        desk.move_mouse(80.0, 0.0).await;
        desk.wait_focus("B").await;
        {
            let (mut events, mut requests) = frontend(&desk, "A").await;
            let b = card(&desk, "A");
            send(&mut requests, FrontendRequest::Delete(b)).await;
            next_event(&mut events, "the card gone", |event| match event {
                FrontendEvent::Deleted(handle) if handle == b => Some(()),
                _ => None,
            })
            .await;
        }
        desk.wait_focus("A").await;
        let stuck = desk.stuck_inputs();
        assert!(stuck.is_empty(), "left pressed: {stuck:?}");

        desk.restart("A").await;
        assert!(desk.pc("A").clients.get_client_states().is_empty());
        desk.approach_edge("A", Position::Right, 0.5).await;
        desk.move_mouse(300.0, 0.0).await;
        desk.hold("no way to B", Duration::from_millis(500), |d| {
            d.focus() == super::Focus::On("A")
        })
        .await;
    });
}

/// An address that leads nowhere drops the link at once instead of showing
/// the old one; the right address brings it back.
#[test]
fn changing_the_address_moves_the_link() {
    run(async {
        let desk = linked_desk().await;
        let (_events, mut requests) = frontend(&desk, "A").await;
        let b = card(&desk, "A");
        // TEST-NET-1: never assigned
        let nowhere = vec!["192.0.2.1".parse().expect("address")];
        send(&mut requests, FrontendRequest::UpdateFixIps(b, nowhere)).await;
        unlinked(&desk, "A", "the old link is gone").await;
        let here = vec!["127.0.0.1".parse().expect("address")];
        send(&mut requests, FrontendRequest::UpdateFixIps(b, here)).await;
        press_connect(&desk, &mut requests, "A").await;
        wait_linked(&desk, "back at the right address", Duration::from_secs(20)).await;
        crosses_and_back(&desk).await;
    });
}

/// A card pinned to another certificate never connects to a PC this one does
/// not know, and a mistyped fingerprint is refused without removing the pin.
#[test]
fn a_mistyped_fingerprint_does_not_remove_the_pin() {
    run(async {
        let desk = strangers().await;
        let (mut events, mut requests) = frontend(&desk, "A").await;
        let (_b_events, mut on_b) = frontend(&desk, "B").await;
        let b = card(&desk, "A");
        let pin = |fp: &str| FrontendRequest::UpdateFingerprint(b, Some(fp.into()));
        send(&mut requests, pin(&["ab"; 32].join(":"))).await;
        send(&mut requests, pin("not a fingerprint")).await;
        let error = next_error(&mut events, "the refusal").await;
        assert!(error.contains("fingerprint"), "{error}");
        // B lets A in: only the pin can keep them apart
        let allow = FrontendRequest::AuthorizeKey("A".into(), fingerprint(&desk, "A"));
        send(&mut on_b, allow).await;
        press_connect(&desk, &mut requests, "A").await;
        desk.hold("A must not trust B", Duration::from_secs(3), |d| {
            !linked(d, "A")
        })
        .await;

        send(&mut requests, pin(&fingerprint(&desk, "B"))).await;
        press_connect(&desk, &mut requests, "A").await;
        desk.wait_until("pinned to B itself", Duration::from_secs(30), |d| {
            linked(d, "A")
        })
        .await;
    });
}

/// The placement drawn in the screen layout reaches the other PC mirrored,
/// and both keep it after a restart. (How it moves the crossing point is
/// tested in `edge_map`: the simulated PCs do not report their monitors.)
#[test]
fn the_screen_layout_is_mirrored_on_the_other_pc() {
    run(async {
        let mut desk = linked_desk().await;
        {
            let (_events, mut requests) = frontend(&desk, "A").await;
            let b = card(&desk, "A");
            let mapping = EdgeMapping::Literal { offset: 300 };
            send(
                &mut requests,
                FrontendRequest::UpdateEdgeMapping(b, mapping),
            )
            .await;
        }
        let offset = |d: &Desk, name: &str| {
            let cards = d.pc(name).clients.get_client_states();
            match cards[0].1.edge_mapping {
                EdgeMapping::Literal { offset } => Some(offset),
                EdgeMapping::Proportional => None,
            }
        };
        desk.wait_until("both keep the layout", Duration::from_secs(15), |d| {
            offset(d, "A") == Some(300) && offset(d, "B") == Some(-300)
        })
        .await;
        for name in ["A", "B"] {
            desk.restart(name).await;
        }
        assert_eq!(offset(&desk, "A"), Some(300));
        assert_eq!(offset(&desk, "B"), Some(-300));
        wait_linked(&desk, "linked again", Duration::from_secs(20)).await;
        crosses_and_back(&desk).await;
    });
}

// ------------------------------------------------------------------ access

/// A key allowed by hand gets in without a prompt; taken away, it is thrown
/// out and has to ask.
#[test]
fn a_key_allowed_by_hand_gets_in_until_it_is_removed() {
    run(async {
        let desk = strangers().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        let a_fp = fingerprint(&desk, "A");
        let allow = FrontendRequest::AuthorizeKey("PC da sala".into(), a_fp.clone());
        send(&mut b, allow).await;
        press_connect(&desk, &mut a, "A").await;
        desk.wait_until("A got in", Duration::from_secs(20), |d| linked(d, "A"))
            .await;

        send(&mut b, FrontendRequest::RemoveAuthorizedKey(a_fp)).await;
        unlinked(&desk, "A", "A was thrown out").await;
        press_connect(&desk, &mut a, "A").await;
        a_request_shows_up(&mut b_events, Duration::from_secs(5)).await;
        assert!(!linked(&desk, "A"), "A got in again\n{}", desk.report());

        send(
            &mut b,
            FrontendRequest::AuthorizeKey("x".into(), "ab:cd".into()),
        )
        .await;
        let error = next_error(&mut b_events, "the refusal").await;
        assert!(error.contains("fingerprint"), "{error}");
    });
}

/// "Allow and add": the device gets in and B gets a working card for it, so
/// both can drive each other.
#[test]
fn allowing_a_device_with_its_side_adds_its_card() {
    run(async {
        let desk = strangers().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (_b_events, mut b) = frontend(&desk, "B").await;
        send(
            &mut b,
            FrontendRequest::AuthorizeDevice {
                fingerprint: fingerprint(&desk, "A"),
                name: "PC da sala".into(),
                position: lan_mouse_ipc::Position::Left,
            },
        )
        .await;
        press_connect(&desk, &mut a, "A").await;
        desk.wait_until("B has a card for A", Duration::from_secs(20), |d| {
            linked(d, "A") && !d.pc("B").clients.get_client_states().is_empty()
        })
        .await;
        let states = desk.pc("B").clients.get_client_states();
        assert_eq!(states[0].1.pos, lan_mouse_ipc::Position::Left);
    });
}

/// An address rule lets in without a prompt and hands out its permissions
/// only; nonsense is refused.
#[test]
fn an_address_rule_grants_exactly_its_permissions() {
    run(async {
        let desk = strangers().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        let pointer = DirectionPolicy {
            allowed: true,
            capabilities: Capabilities::from_names("pointer").expect("a capability"),
        };
        let rule = |address: &str| FrontendRequest::AddAddressRule {
            address: address.into(),
            incoming: pointer,
            outgoing: DirectionPolicy::allow_all(),
        };
        send(&mut b, rule("not an address")).await;
        next_error(&mut b_events, "the refusal").await;
        send(&mut b, rule("127.0.0.1")).await;
        press_connect(&desk, &mut a, "A").await;
        desk.wait_until("A got in", Duration::from_secs(20), |d| linked(d, "A"))
            .await;
        send(&mut b, FrontendRequest::ListDevices).await;
        let device = next_event(&mut b_events, "A in the list", |event| match event {
            FrontendEvent::Devices(devices) => devices.into_iter().next(),
            _ => None,
        })
        .await;
        assert_eq!(device.incoming, pointer);

        send(&mut b, FrontendRequest::ListHistory { limit: 50 }).await;
        let history = next_event(&mut b_events, "the history", |event| match event {
            FrontendEvent::ConnectionHistory(history) => Some(history),
            _ => None,
        })
        .await;
        assert!(!history.is_empty(), "nothing in the history");
    });
}

// ------------------------------------------------------------------- probe

/// "Test this address" tells a PC that runs Lan Mouse from one that does not.
#[test]
fn testing_an_address_tells_whether_lan_mouse_runs_there() {
    run(async {
        let desk = linked_desk().await;
        let (mut events, mut requests) = frontend(&desk, "A").await;
        for (port, expected) in [(desk.pc("B").port, true), (free_udp_port(), false)] {
            let ip = "127.0.0.1".parse().expect("address");
            send(&mut requests, FrontendRequest::ProbeDevice { ip, port }).await;
            let found = next_event(&mut events, "the answer", |event| match event {
                FrontendEvent::ProbeResult { lan_mouse, .. } => Some(lan_mouse),
                _ => None,
            })
            .await;
            assert_eq!(found, expected, "port {port}");
        }
        assert!(linked(&desk, "A"), "the test dropped the link");
    });
}

/// The window says hello and gets the version and every card.
#[test]
fn a_new_window_gets_the_version_and_the_cards() {
    run(async {
        let desk = linked_desk().await;
        let (mut events, mut requests) = frontend(&desk, "A").await;
        // also one from another version
        for ipc_version in [lan_mouse_ipc::IPC_VERSION, 0] {
            send(&mut requests, FrontendRequest::Hello { ipc_version }).await;
            let answer = next_event(&mut events, "hello", |event| match event {
                FrontendEvent::Hello { ipc_version } => Some(ipc_version),
                _ => None,
            })
            .await;
            assert_eq!(answer, lan_mouse_ipc::IPC_VERSION);
        }
        send(&mut requests, FrontendRequest::Enumerate()).await;
        let cards = next_event(&mut events, "the cards", |event| match event {
            FrontendEvent::Enumerate(cards) => Some(cards),
            _ => None,
        })
        .await;
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].1.port, desk.pc("B").port);
    });
}
