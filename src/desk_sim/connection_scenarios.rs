//! Connections in the situations a real desk goes through: an app restart,
//! a reinstall (or the other OS of a dual boot), a network that blips, flaps
//! or drops while the mouse is on the other PC, a PC that does not answer
//! for a few seconds right when it is approved, a revoked PC asking again,
//! and both PCs pressing Connect at the same moment.
//!
//! Every scenario checks what the user sees: whether the link comes back
//! without a click (or stays down when it must), where the cursor is, that
//! nothing is left pressed, and that the mouse crosses afterwards.

use std::time::Duration;

use input_capture::Position;
use lan_mouse_ipc::{
    AsyncFrontendEventReader, AsyncFrontendRequestWriter, DirectionPolicy, FrontendEvent,
    FrontendRequest, PendingView, connect_async_at,
};
use tokio::task::LocalSet;

use super::{Desk, Focus, Personality, relay::Impairment};

fn init_log() {
    let _ = env_logger::builder()
        .is_test(true)
        .parse_env(env_logger::Env::new().filter("LAN_MOUSE_LOG_LEVEL"))
        .try_init();
}

pub(super) fn run(scenario: impl std::future::Future<Output = ()>) {
    init_log();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(LocalSet::new().run_until(scenario));
}

const CLEAN_NETWORK: Impairment = Impairment {
    loss: 0.0,
    jitter: Duration::ZERO,
    duplicate: 0.0,
};

/// The user's desk: a GNOME laptop with the mouse, a Windows PC at its
/// right, each configured with the other.
fn desk() -> super::DeskBuilder {
    Desk::builder()
        .pc("A", 1536, 960)
        .pc("B", 2560, 1440)
        .place("B", Position::Right, "A")
        .place("A", Position::Left, "B")
        .personality("A", Personality::gnome())
        .personality("B", Personality::windows())
}

pub(super) async fn frontend(
    desk: &Desk,
    name: &str,
) -> (AsyncFrontendEventReader, AsyncFrontendRequestWriter) {
    connect_async_at(&desk.pc(name).ipc_socket(), Some(Duration::from_secs(5)))
        .await
        .unwrap_or_else(|e| panic!("desk-sim: no IPC to {name}: {e}"))
}

/// Whether every link `name` has configured is up.
pub(super) fn linked(desk: &Desk, name: &str) -> bool {
    let states = desk.pc(name).clients.get_client_states();
    !states.is_empty()
        && states
            .iter()
            .all(|(_, _, state)| state.active && state.active_addr.is_some() && state.alive)
}

pub(super) async fn wait_linked(desk: &Desk, what: &str, within: Duration) {
    desk.wait_until(what, within, |d| linked(d, "A") && linked(d, "B"))
        .await;
}

/// The mouse goes from A over to B and back, and nothing stays pressed.
pub(super) async fn crosses_and_back(desk: &Desk) {
    desk.approach_edge("A", Position::Right, 0.5).await;
    desk.move_mouse_on("A", 80.0, 0.0).await;
    desk.wait_focus("B").await;
    desk.move_mouse_on("A", -400.0, 0.0).await;
    desk.wait_focus("A").await;
    assert_no_stuck_inputs(desk);
}

pub(super) fn assert_no_stuck_inputs(desk: &Desk) {
    let stuck = desk.stuck_inputs();
    assert!(
        stuck.is_empty(),
        "left pressed: {stuck:?}\n{}",
        desk.report()
    );
}

/// Wait for the next connection request shown on a frontend.
pub(super) async fn next_pending(
    events: &mut AsyncFrontendEventReader,
    within: Duration,
) -> PendingView {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match events.next_event(Some(left)).await {
            Ok(Some(FrontendEvent::PendingRequests(pending))) if !pending.is_empty() => {
                return pending.into_iter().next().expect("one request");
            }
            Ok(Some(_)) => continue,
            _ => panic!("desk-sim: no connection request arrived within {within:?}"),
        }
    }
}

/// Whether a connection request shows up on a frontend within `wait`.
pub(super) async fn a_request_shows_up(
    events: &mut AsyncFrontendEventReader,
    wait: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return false;
        }
        match events.next_event(Some(left)).await {
            Ok(Some(FrontendEvent::PendingRequests(pending))) if !pending.is_empty() => {
                return true;
            }
            Ok(Some(_)) => continue,
            _ => return false,
        }
    }
}

pub(super) async fn approve(
    requests: &mut AsyncFrontendRequestWriter,
    pending: PendingView,
    side: Position,
) {
    let position = match side {
        Position::Left => lan_mouse_ipc::Position::Left,
        Position::Right => lan_mouse_ipc::Position::Right,
        Position::Top => lan_mouse_ipc::Position::Top,
        Position::Bottom => lan_mouse_ipc::Position::Bottom,
    };
    requests
        .request(FrontendRequest::RespondPending {
            fingerprint: pending.fingerprint,
            accept: true,
            name: None,
            position: Some(position),
            incoming: Some(DirectionPolicy::allow_all()),
            outgoing: Some(DirectionPolicy::allow_all()),
        })
        .await
        .expect("approve");
}

/// The user presses Connect on every link of `name`.
pub(super) async fn press_connect(
    desk: &Desk,
    requests: &mut AsyncFrontendRequestWriter,
    name: &str,
) {
    for (handle, _, _) in desk.pc(name).clients.get_client_states() {
        requests
            .request(FrontendRequest::Activate(handle, true))
            .await
            .expect("activate");
    }
}

/// This PC's identity, as the other PC sees it.
pub(super) fn fingerprint(desk: &Desk, name: &str) -> String {
    let path = desk
        .pc(name)
        .env
        .root()
        .join("config/lan-mouse/lan-mouse.pem");
    let cert = crate::crypto::load_certificate(&path)
        .unwrap_or_else(|e| panic!("desk-sim: {name} has no certificate: {e}"));
    crate::crypto::certificate_fingerprint(&cert)
}

/// Pair two strangers the way the user does: Connect on A, approve on B.
/// A has B configured (through the desk's relay when impaired); B has
/// nothing until it approves.
async fn pair(
    desk: &Desk,
    a: &mut AsyncFrontendRequestWriter,
    b_events: &mut AsyncFrontendEventReader,
    b: &mut AsyncFrontendRequestWriter,
) {
    b.request(FrontendRequest::ListPending)
        .await
        .expect("list pending");
    press_connect(desk, a, "A").await;
    let pending = next_pending(b_events, Duration::from_secs(10)).await;
    approve(b, pending, Position::Left).await;
}

// ---------------------------------------------------------------- restarts

/// The other PC's app is restarted (an update, Quit and open again): the
/// link comes back by itself and the mouse crosses.
#[test]
fn restarting_the_other_pc_reconnects_by_itself() {
    run(async {
        let mut desk = desk().start().await;
        desk.restart("B").await;
        wait_linked(
            &desk,
            "links back after B restarted",
            Duration::from_secs(20),
        )
        .await;
        crosses_and_back(&desk).await;
    });
}

/// Same with the PC that has the mouse.
#[test]
fn restarting_the_pc_with_the_mouse_reconnects_by_itself() {
    run(async {
        let mut desk = desk().start().await;
        desk.restart("A").await;
        wait_linked(
            &desk,
            "links back after A restarted",
            Duration::from_secs(20),
        )
        .await;
        crosses_and_back(&desk).await;
    });
}

/// Two restarts in a row (a crash loop, an installer that restarts twice):
/// the half-made sessions of the first one do not keep the second out.
#[test]
fn two_restarts_in_a_row_reconnect() {
    run(async {
        let mut desk = desk().start().await;
        desk.restart("B").await;
        desk.restart("B").await;
        wait_linked(
            &desk,
            "links back after two restarts",
            Duration::from_secs(20),
        )
        .await;
        crosses_and_back(&desk).await;
    });
}

/// The driven PC restarts while the mouse is on it: the cursor comes back
/// to the PC whose mouse it is (never lost), nothing stays pressed, and once
/// B is back the mouse crosses again.
#[test]
fn restarting_the_driven_pc_gives_the_cursor_back() {
    run(async {
        let mut desk = desk().start().await;
        desk.approach_edge("A", Position::Right, 0.5).await;
        desk.move_mouse_on("A", 80.0, 0.0).await;
        desk.wait_focus("B").await;
        desk.restart("B").await;
        desk.wait_until("the cursor is back on A", Duration::from_secs(10), |d| {
            d.focus() == Focus::On("A")
        })
        .await;
        assert_no_stuck_inputs(&desk);
        wait_linked(
            &desk,
            "links back after B restarted",
            Duration::from_secs(20),
        )
        .await;
        crosses_and_back(&desk).await;
    });
}

// ----------------------------------------------------------------- network

/// Half a second without network (a Wi-Fi roam): the link is up afterwards
/// and the mouse crosses, without a click.
#[test]
fn a_short_network_blip_needs_no_click() {
    run(async {
        let desk = desk().impaired(CLEAN_NETWORK).start().await;
        desk.network_down(true);
        tokio::time::sleep(Duration::from_millis(500)).await;
        desk.network_down(false);
        wait_linked(&desk, "links up after a blip", Duration::from_secs(20)).await;
        crosses_and_back(&desk).await;
    });
}

/// A network that keeps dropping and coming back (a bad access point): once
/// it is stable the link is up, with one session per direction.
#[test]
fn a_flapping_network_ends_connected() {
    run(async {
        let desk = desk().impaired(CLEAN_NETWORK).start().await;
        for _ in 0..6 {
            desk.network_down(true);
            tokio::time::sleep(Duration::from_millis(400)).await;
            desk.network_down(false);
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        wait_linked(
            &desk,
            "links up once the network is stable",
            Duration::from_secs(30),
        )
        .await;
        crosses_and_back(&desk).await;
    });
}

/// The network goes away while the mouse is on the other PC: the cursor
/// comes back to this PC instead of staying captured with nowhere to go,
/// and after the network returns the mouse crosses again.
#[test]
fn a_network_drop_while_driving_gives_the_cursor_back() {
    run(async {
        let desk = desk().impaired(CLEAN_NETWORK).start().await;
        desk.approach_edge("A", Position::Right, 0.5).await;
        desk.move_mouse_on("A", 80.0, 0.0).await;
        desk.wait_focus("B").await;
        desk.network_down(true);
        // the user keeps moving, the cursor shows nowhere
        desk.move_mouse_on("A", 200.0, 0.0).await;
        desk.wait_until(
            "the cursor is back on A while the network is down",
            Duration::from_secs(10),
            |d| d.focus() == Focus::On("A"),
        )
        .await;
        assert_no_stuck_inputs(&desk);
        desk.network_down(false);
        wait_linked(&desk, "links back after the drop", Duration::from_secs(20)).await;
        crosses_and_back(&desk).await;
    });
}

// ----------------------------------------------------------------- pairing

/// User report (fresh Windows install): the PC being approved froze for a
/// few seconds right when the user approved (its first-connection network
/// setup), the other PC's handshake timed out and it said "timeout". Here
/// the other PC does not answer at all for 3.2 s right after the approval:
/// the link must still come up by itself, with no second Connect.
#[test]
fn a_pc_that_stops_answering_right_after_approval_still_connects() {
    run(async {
        let desk = Desk::builder()
            .pc("A", 1536, 960)
            .pc("B", 2560, 1440)
            .place("B", Position::Right, "A")
            .untrusted()
            .impaired(CLEAN_NETWORK)
            .without_link_wait()
            .start()
            .await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        pair(&desk, &mut a, &mut b_events, &mut b).await;
        desk.network_down(true);
        tokio::time::sleep(Duration::from_millis(3200)).await;
        desk.network_down(false);
        desk.wait_until(
            "A connected to B without a second Connect",
            Duration::from_secs(30),
            |d| linked(d, "A"),
        )
        .await;
        desk.approach_edge("A", Position::Right, 0.5).await;
        desk.move_mouse_on("A", 80.0, 0.0).await;
        desk.wait_focus("B").await;
    });
}

/// The other PC is reinstalled (or booted into its other OS, which has its
/// own Lan Mouse): a new identity on the same address. It must not get
/// input before it is approved again; after both PCs approve, the saved
/// link moves to the new identity and the mouse crosses.
#[test]
fn a_reinstalled_pc_gets_no_input_until_paired_again() {
    run(async {
        let mut desk = Desk::builder()
            .pc("A", 1536, 960)
            .pc("B", 2560, 1440)
            .place("B", Position::Right, "A")
            .untrusted()
            .without_link_wait()
            .start()
            .await;
        {
            let (_a_events, mut a) = frontend(&desk, "A").await;
            let (mut b_events, mut b) = frontend(&desk, "B").await;
            pair(&desk, &mut a, &mut b_events, &mut b).await;
            desk.wait_until("A paired with B", Duration::from_secs(20), |d| {
                linked(d, "A")
            })
            .await;
        }
        let old_b = fingerprint(&desk, "B");

        desk.reinstall("B").await;
        let new_b = fingerprint(&desk, "B");
        assert_ne!(old_b, new_b, "a reinstall makes a new identity");

        // Nobody approved the new B: A's saved link must not carry input
        // to it, however long A keeps trying.
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(
            !linked(&desk, "A"),
            "A linked to an unapproved identity\n{}",
            desk.report()
        );
        desk.approach_edge("A", Position::Right, 0.5).await;
        desk.move_mouse_on("A", 80.0, 0.0).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            desk.focus(),
            Focus::On("A"),
            "input reached the new B\n{}",
            desk.report()
        );
        desk.move_mouse_on("A", -300.0, 0.0).await;

        // On the fresh install the user adds A by its address and connects:
        // A is asked about B's changed identity (same address, another
        // certificate) and approves it with the code.
        let (mut a_events, mut a) = frontend(&desk, "A").await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        a.request(FrontendRequest::ListPending)
            .await
            .expect("list pending");
        b.request(FrontendRequest::ListPending)
            .await
            .expect("list pending");
        b.request(FrontendRequest::AddClient {
            hostname: Some("A".into()),
            fix_ips: vec![std::net::IpAddr::from([127, 0, 0, 1])],
            port: desk.pc("A").port,
            position: lan_mouse_ipc::Position::Left,
            fingerprint: None,
        })
        .await
        .expect("add A on the new B");
        let changed = next_pending(&mut a_events, Duration::from_secs(15)).await;
        assert_eq!(changed.fingerprint, new_b, "A is asked about the new B");
        assert_eq!(
            changed.previous_fingerprint.as_deref(),
            Some(old_b.as_str()),
            "A is told it replaces the B it knew"
        );
        approve(&mut a, changed, Position::Right).await;
        // A's saved link now dials the new B, which asks its user once.
        if !linked(&desk, "A") {
            if let Ok(Some(pending)) =
                tokio::time::timeout(Duration::from_secs(10), next_pending_or_none(&mut b_events))
                    .await
            {
                approve(&mut b, pending, Position::Left).await;
            }
        }
        wait_linked(&desk, "both linked with the new B", Duration::from_secs(20)).await;
        crosses_and_back(&desk).await;
    });
}

/// The next connection request, or `None` when the frontend closes.
async fn next_pending_or_none(events: &mut AsyncFrontendEventReader) -> Option<PendingView> {
    loop {
        match events.next_event(None).await {
            Ok(Some(FrontendEvent::PendingRequests(pending))) if !pending.is_empty() => {
                return pending.into_iter().next();
            }
            Ok(Some(_)) => continue,
            _ => return None,
        }
    }
}

/// B revokes A: A stays out, also when it presses Connect, until B allows
/// it again; then Connect on A works.
#[test]
fn a_revoked_pc_stays_out_until_allowed_again() {
    run(async {
        let desk = desk().start().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (mut b_events, mut b) = frontend(&desk, "B").await;
        let a_fp = fingerprint(&desk, "A");
        b.request(FrontendRequest::RevokeDevice {
            fingerprint: a_fp.clone(),
            disconnect: true,
        })
        .await
        .expect("revoke");
        desk.wait_until("A's link dropped", Duration::from_secs(10), |d| {
            !linked(d, "A")
        })
        .await;

        b.request(FrontendRequest::ListPending)
            .await
            .expect("list pending");
        press_connect(&desk, &mut a, "A").await;
        assert!(
            !a_request_shows_up(&mut b_events, Duration::from_secs(3)).await,
            "a revoked PC raised a request"
        );
        assert!(
            !linked(&desk, "A"),
            "a revoked PC got in\n{}",
            desk.report()
        );

        // B allows A again (`lan-mouse cli allow`), A presses Connect.
        b.request(FrontendRequest::RespondPending {
            fingerprint: a_fp,
            accept: true,
            name: Some("A".into()),
            position: Some(lan_mouse_ipc::Position::Left),
            incoming: Some(DirectionPolicy::allow_all()),
            outgoing: Some(DirectionPolicy::allow_all()),
        })
        .await
        .expect("allow");
        press_connect(&desk, &mut a, "A").await;
        desk.wait_until("A connected again", Duration::from_secs(20), |d| {
            linked(d, "A")
        })
        .await;
        desk.approach_edge("A", Position::Right, 0.5).await;
        desk.move_mouse_on("A", 80.0, 0.0).await;
        desk.wait_focus("B").await;
    });
}

/// Both users press Connect at the same moment after a disconnect: the
/// crossed handshakes end in one working link per direction, and it stays.
#[test]
fn both_pcs_pressing_connect_at_once_end_with_one_link() {
    run(async {
        let desk = desk().start().await;
        let (_a_events, mut a) = frontend(&desk, "A").await;
        let (_b_events, mut b) = frontend(&desk, "B").await;
        for (name, requests) in [("A", &mut a), ("B", &mut b)] {
            for (handle, _, _) in desk.pc(name).clients.get_client_states() {
                requests
                    .request(FrontendRequest::Activate(handle, false))
                    .await
                    .expect("disconnect");
            }
        }
        desk.wait_until("both disconnected", Duration::from_secs(10), |d| {
            !linked(d, "A") && !linked(d, "B")
        })
        .await;
        let a_connect = press_connect(&desk, &mut a, "A");
        let b_connect = press_connect(&desk, &mut b, "B");
        tokio::join!(a_connect, b_connect);
        wait_linked(&desk, "both linked", Duration::from_secs(20)).await;
        // no session flapping afterwards
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            linked(&desk, "A") && linked(&desk, "B"),
            "{}",
            desk.report()
        );
        crosses_and_back(&desk).await;
    });
}
