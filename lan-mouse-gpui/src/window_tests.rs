//! The window itself: opened without a screen (GPUI's test platform), clicked
//! and typed in like a person would, checking what reaches the service.
//!
//! Elements are found by their `test_name`, which every `action_button`
//! has (its id).

use std::sync::mpsc::Receiver;

use gpui::{Entity, KeyDownEvent, Keystroke, Modifiers, Pixels, TestAppContext, VisualTestContext};
use lan_mouse_ipc::{DragAcross, EdgeMapping};

use super::*;

thread_local! {
    /// GPUI keeps the place of elements that are gone, so the names carry the
    /// frame they were drawn in.
    static FRAME: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(super) fn next_frame() {
    FRAME.set(FRAME.get() + 1);
}

pub(super) fn in_this_frame(name: &str) -> String {
    format!("{name}#{}", FRAME.get())
}

/// Tall enough for every card of a page, so nothing has to be scrolled to.
const TALL: (f32, f32) = (1400.0, 6000.0);

struct Ui<'a> {
    dashboard: Entity<Dashboard>,
    bridge: async_channel::Sender<BridgeMessage>,
    requests: Receiver<FrontendRequest>,
    cx: &'a mut VisualTestContext,
}

impl<'a> Ui<'a> {
    /// The window connected to a service that has the demo's PCs.
    fn open(cx: &'a mut TestAppContext) -> Self {
        let (bridge, messages) = async_channel::unbounded();
        let (dashboard, cx) = cx.add_window_view(|_, cx| {
            let mut dashboard = Dashboard::new_with_bridge(cx, *b"testing\0", messages);
            dashboard.language = Language::English;
            dashboard.cable_tip_hidden = false;
            dashboard
        });
        let (writer, requests) = std::sync::mpsc::channel();
        let mut ui = Self {
            dashboard,
            bridge,
            requests,
            cx,
        };
        ui.resize(TALL);
        ui.message(BridgeMessage::Writer(ServiceWriter { tx: writer }));
        for event in demo::events() {
            ui.event(event);
        }
        let greeting = ui.sent();
        assert!(greeting.contains(&FrontendRequest::Enumerate()));
        ui
    }

    fn resize(&mut self, (width, height): (f32, f32)) {
        self.cx
            .simulate_resize(size(gpui::px(width), gpui::px(height)));
        self.cx.run_until_parked();
    }

    fn message(&mut self, message: BridgeMessage) {
        assert!(self.bridge.try_send(message).is_ok(), "no window");
        self.cx.run_until_parked();
    }

    fn event(&mut self, event: FrontendEvent) {
        self.message(BridgeMessage::Event(Box::new(event)));
    }

    /// Where an element is, or `None` when it is not on the window.
    fn find(&mut self, name: &str) -> Option<Bounds<Pixels>> {
        // `debug_bounds` wants a name that lives as long as the program
        self.cx.debug_bounds(in_this_frame(name).leak())
    }

    fn bounds(&mut self, name: &str) -> Bounds<Pixels> {
        self.find(name)
            .unwrap_or_else(|| panic!("{name} is not on the window"))
    }

    fn click(&mut self, name: &str) {
        let centre = self.bounds(name).center();
        self.cx.simulate_click(centre, Modifiers::none());
        self.cx.run_until_parked();
    }

    /// Type as a keyboard does: the key's name, and the text it produces.
    fn type_text(&mut self, text: &str) {
        for character in text.chars() {
            let key = match character {
                ' ' => "space".to_string(),
                other => other.to_lowercase().to_string(),
            };
            let modifiers = Modifiers {
                shift: character.is_uppercase(),
                ..Default::default()
            };
            self.key(&key, Some(character.to_string()), modifiers);
        }
    }

    fn key(&mut self, key: &str, key_char: Option<String>, modifiers: Modifiers) {
        self.cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke {
                modifiers,
                key: key.into(),
                key_char,
            },
            is_held: false,
        });
        self.cx.run_until_parked();
    }

    fn press(&mut self, key: &str) {
        self.key(key, None, Modifiers::none());
    }

    fn erase(&mut self, characters: usize) {
        for _ in 0..characters {
            self.press("backspace");
        }
    }

    /// What was asked of the service since the last call.
    fn sent(&mut self) -> Vec<FrontendRequest> {
        self.requests.try_iter().collect()
    }

    /// Click, and check that exactly this is asked of the service.
    fn asks(&mut self, button: &str, wanted: impl IntoIterator<Item = FrontendRequest>) {
        self.click(button);
        let wanted: Vec<_> = wanted.into_iter().collect();
        assert_eq!(self.sent(), wanted, "{button}");
    }

    fn read<R>(&mut self, read: impl FnOnce(&Dashboard) -> R) -> R {
        self.dashboard.read_with(self.cx, |this, _| read(this))
    }
}

/// The app's name is in the title bar only: nothing (a second name or logo)
/// sits between it and the first entry of the side menu.
#[gpui::test]
fn the_app_name_is_shown_once(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    let first = ui.bounds("page-devices");
    let padding = gpui::px(20.0);
    match ui.find("titlebar") {
        Some(title) => {
            let gap = first.top() - title.bottom();
            assert!(gap >= gpui::px(0.0) && gap <= padding, "{gap:?}");
        }
        // Windows draws the title bar itself
        None => assert!(first.top() <= padding, "{first:?}"),
    }
}

/// At the smallest size the window allows, in both languages, no button of
/// the header or of a card is cut off at the right.
#[gpui::test]
fn every_button_fits_the_smallest_window(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.resize((880.0, 6000.0));
    for language in ["language-en", "language-ptbr"] {
        ui.click("page-settings");
        ui.click(language);
        let pages: [(&str, &[&str]); 3] = [
            (
                "page-devices",
                &[
                    "add-device",
                    "toggle-0",
                    "go-0",
                    "layout-client-0",
                    "delete-client-0",
                    "toggle-1",
                    "delete-client-1",
                ],
            ),
            (
                "page-network",
                &["scan-network", "add-discovered-192.168.166.12-4242"],
            ),
            (
                "page-settings",
                &["quit-app", "toggle-clipboard", "update-test-off"],
            ),
        ];
        for (page, buttons) in pages {
            ui.click(page);
            for button in buttons {
                let bounds = ui.bounds(button);
                assert!(
                    bounds.left() > gpui::px(220.0) && bounds.right() <= gpui::px(880.0),
                    "{language}, {button}: {bounds:?}"
                );
            }
        }
    }
}

#[gpui::test]
fn every_setting_reaches_the_service(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.event(FrontendEvent::CaptureStatus(Status::Disabled));
    ui.event(FrontendEvent::EmulationStatus(Status::Disabled));
    ui.click("page-settings");
    use FrontendRequest as Ask;
    for (button, request) in [
        ("enable-capture", Ask::EnableCapture),
        ("enable-emulation", Ask::EnableEmulation),
        ("start-pairing", Ask::StartPairing(60)),
        ("abs-sensitivity-up", Ask::SetAbsoluteSensitivity(110)),
        ("abs-sensitivity-down", Ask::SetAbsoluteSensitivity(90)),
        ("drag-across-hold", Ask::SetDragAcross(DragAcross::Hold)),
        ("drag-across-cross", Ask::SetDragAcross(DragAcross::Cross)),
        ("keep-wifi-awake-on", Ask::SetKeepWifiAwake(true)),
        ("keep-wifi-awake-off", Ask::SetKeepWifiAwake(false)),
        ("save-config", Ask::SaveConfiguration),
        ("diagnostic-report", Ask::CreateDiagnosticReport),
        ("collect-logs", Ask::CollectLogs),
        ("refresh-history", Ask::ListHistory { limit: 20 }),
        ("export-policy", Ask::ExportPolicy),
    ] {
        ui.asks(button, [request]);
    }
    // a switch asks for the opposite of what the service last said
    for enabled in [true, false] {
        ui.event(FrontendEvent::ClipboardStatus(ClipboardStatus {
            enabled,
            ..Default::default()
        }));
        ui.asks("toggle-clipboard", [Ask::SetClipboardEnabled(!enabled)]);
    }
}

#[gpui::test]
fn each_card_acts_on_its_own_pc(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    use FrontendRequest as Ask;
    // 0 is linked, 5 is off
    ui.asks("toggle-0", [Ask::Activate(0, false)]);
    ui.asks("toggle-5", [Ask::Activate(5, true)]);
    ui.asks("go-0", [Ask::GoTo(Some(0))]);
    ui.asks("sensitivity-up-1", [Ask::UpdateSensitivity(1, 110)]);
    ui.asks("sensitivity-down-0", [Ask::UpdateSensitivity(0, 90)]);
    for handle in [5, 0, 3] {
        let button = format!("delete-client-{handle}");
        ui.asks(&button, [Ask::Delete(handle)]);
        ui.event(FrontendEvent::Deleted(handle));
        assert!(ui.find(&button).is_none(), "{handle} is still there");
    }
    assert!(ui.find("delete-client-1").is_some());
}

#[gpui::test]
fn a_pc_is_added_by_typing_its_address(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("add-device");
    ui.type_text("192.168.0.7x");
    ui.erase(1);
    ui.press("tab");
    ui.erase(4);
    ui.type_text("no");
    ui.press("enter");
    assert!(ui.sent().is_empty(), "added with a nonsense port");
    // still open, to fix the port
    ui.erase(2);
    ui.type_text("4300");
    ui.click("add-pos-top");
    ui.asks(
        "add-dialog-submit",
        [FrontendRequest::AddClient {
            hostname: Some("192.168.0.7".into()),
            fix_ips: Vec::new(),
            port: 4300,
            position: Position::Top,
            fingerprint: None,
        }],
    );
    assert!(ui.find("add-dialog-submit").is_none(), "still open");

    ui.click("add-device");
    ui.type_text("x");
    ui.press("escape");
    assert!(ui.find("add-dialog-submit").is_none(), "still open");
    assert!(ui.sent().is_empty());
}

/// Names are text: spaces, capitals and accents are typed as on any field,
/// and a shortcut is no text.
#[gpui::test]
fn a_device_is_renamed_with_spaces_capitals_and_accents(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("page-settings");
    let device = ui.read(|this| this.devices[2].clone());
    ui.click(&format!("rename-{}", device.fingerprint));
    ui.erase(device.name.chars().count());
    ui.type_text("PC da Sala é aqui");
    let control = Modifiers {
        control: true,
        ..Default::default()
    };
    ui.key("a", None, control);
    ui.press("left");
    ui.press("enter");
    assert_eq!(
        ui.sent(),
        [FrontendRequest::RenameDevice {
            fingerprint: device.fingerprint,
            name: "PC da Sala é aqui".into(),
        }]
    );
}

#[gpui::test]
fn the_dialogs_of_settings_reach_the_service(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("page-settings");
    ui.click("change-port");
    ui.erase(4);
    ui.type_text("4300");
    ui.asks(
        "settings-dialog-submit",
        [FrontendRequest::ChangePort(4300)],
    );

    ui.click("add-address-rule");
    ui.type_text("192.168.0.0/24");
    ui.asks(
        "settings-dialog-submit",
        [FrontendRequest::AddAddressRule {
            address: "192.168.0.0/24".into(),
            incoming: DirectionPolicy::allow_all(),
            outgoing: DirectionPolicy::allow_all(),
        }],
    );

    ui.click("add-certificate");
    ui.click("settings-field-1");
    ui.type_text("AB:CD");
    ui.click("settings-field-0");
    ui.type_text("Ana");
    ui.asks(
        "settings-dialog-submit",
        [FrontendRequest::AuthorizeKey("Ana".into(), "AB:CD".into())],
    );

    ui.click("change-port");
    ui.type_text("1");
    ui.asks("settings-dialog-cancel", []);
}

/// The scan's "Add" adds the PC of that row, once, and says what happened.
#[gpui::test]
fn a_found_pc_is_added_from_its_row(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("page-network");
    ui.asks("scan-network", [FrontendRequest::ScanNetwork]);
    ui.asks("scan-network", []);
    let mut found = ui.read(|this| this.discovered.clone());
    let guest = found.last().expect("the guest").clone();
    let mut second = guest.clone();
    second.ip = "192.168.166.13".parse().expect("ip");
    second.hostname = Some("outro".into());
    found.push(second);
    ui.event(FrontendEvent::NetworkScan(found));
    let button = "add-discovered-192.168.166.12-4242";
    ui.asks(
        button,
        [FrontendRequest::AddClient {
            hostname: guest.hostname.clone(),
            fix_ips: vec![guest.ip],
            port: 4242,
            position: Position::Left,
            fingerprint: guest.fingerprint.clone(),
        }],
    );
    ui.asks(button, []);
    ui.event(FrontendEvent::Error("no".into()));
    assert!(ui.read(|this| this.add_notice == Some(("no".into(), false))));
    ui.click("dismiss-add-notice");
    assert!(ui.read(|this| this.add_notice.is_none()));
    // this one is already configured
    assert!(ui.find("add-discovered-192.168.166.166-4242").is_none());
}

#[gpui::test]
fn a_request_to_connect_is_approved_or_denied(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    let pending = ui.read(|this| this.pending[0].clone());
    let mut other = pending.clone();
    other.fingerprint = "AA:BB".into();
    ui.event(FrontendEvent::PendingRequests(vec![pending.clone(), other]));
    let answer = |fingerprint: &str, accept: bool| FrontendRequest::RespondPending {
        fingerprint: fingerprint.into(),
        accept,
        name: None,
        position: accept.then_some(Position::Left),
        incoming: accept.then(DirectionPolicy::allow_all),
        outgoing: accept.then(DirectionPolicy::allow_all),
    };
    let fingerprint = pending.fingerprint;
    ui.asks(
        &format!("approve-{fingerprint}"),
        [answer(&fingerprint, true)],
    );
    ui.asks("deny-AA:BB", [answer("AA:BB", false)]);
}

#[gpui::test]
fn a_device_is_blocked_or_revoked_from_its_row(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("page-settings");
    let fingerprint = ui.read(|this| this.devices[1].fingerprint.clone());
    ui.asks(
        &format!("block-{fingerprint}"),
        [FrontendRequest::SetDevicePolicy {
            fingerprint: fingerprint.clone(),
            incoming: DirectionPolicy::deny(),
            outgoing: DirectionPolicy::deny(),
        }],
    );
    ui.asks(
        &format!("revoke-{fingerprint}"),
        [FrontendRequest::RevokeDevice {
            fingerprint: fingerprint.clone(),
            disconnect: true,
        }],
    );
}

#[gpui::test]
fn the_screen_layout_is_edited_and_saved(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("layout-client-0");
    ui.click("layout-literal");
    ui.click("layout-centre");
    ui.click("layout-save");
    let sent = ui.sent();
    assert!(
        matches!(
            sent.last(),
            Some(FrontendRequest::UpdateEdgeMapping(
                0,
                EdgeMapping::Literal { .. }
            ))
        ),
        "{sent:?}"
    );
    ui.click("layout-client-1");
    ui.click("layout-cancel");
    assert!(ui.find("layout-save").is_none(), "still open");
    assert!(ui.sent().is_empty());
}

/// The service goes away: no card claims a link, buttons ask nobody, and all
/// works again once it is back.
#[gpui::test]
fn losing_the_service_is_shown_and_recovered_from(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    assert!(ui.read(Dashboard::healthy_link_count) > 0);
    ui.message(BridgeMessage::Closed);
    assert_eq!(ui.read(Dashboard::healthy_link_count), 0);
    assert!(ui.find("go-0").is_none(), "offers a PC it cannot reach");
    ui.asks("toggle-5", []);
    assert!(ui.read(|this| this.status.contains("Not connected")));

    let (writer, requests) = std::sync::mpsc::channel();
    ui.requests = requests;
    ui.message(BridgeMessage::Writer(ServiceWriter { tx: writer }));
    assert!(ui.sent().contains(&FrontendRequest::Enumerate()));
    ui.asks("toggle-5", [FrontendRequest::Activate(5, true)]);
}

/// Choices of the window itself are there the next time it opens.
#[gpui::test]
fn the_language_is_kept(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("page-settings");
    for (button, language) in [
        ("language-ptbr", Language::PortugueseBrazil),
        ("language-en", Language::English),
    ] {
        ui.click(button);
        assert!(ui.read(|this| this.language == language));
    }
    assert!(ui.sent().is_empty(), "the service has no language");
}

/// Closing the window is not quitting; Quit stops the service first.
#[gpui::test]
fn closing_the_window_keeps_the_service_and_quitting_stops_it(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    if ui.find("window-close").is_some() {
        ui.click("window-close");
        assert!(ui.sent().is_empty());
        assert!(!QUIT_REQUESTED.load(Ordering::SeqCst));
        assert!(ui.cx.cx.windows().is_empty(), "still open");
        return;
    }
    ui.click("page-settings");
    ui.asks("quit-app", [FrontendRequest::Shutdown]);
}

/// "Update" of a copy installed by hand opens the page of the version
/// offered; a check that fails says so.
#[gpui::test]
fn an_offered_update_opens_its_page(cx: &mut TestAppContext) {
    let mut ui = Ui::open(cx);
    ui.click("page-settings");
    assert!(ui.find("update-install").is_none(), "nothing to install");
    ui.click("update-check");
    let failed =
        |this: &Dashboard| matches!(this.update_status, update_view::UpdateStatus::Failed(_));
    assert!(ui.read(failed));

    let release = update::Release {
        tag: "v9.0.0".into(),
        version: update::Version::parse("v9.0.0"),
        notes: "- Uma novidade.".into(),
        prerelease: false,
        published: 0,
        page: "the page".into(),
        assets: Vec::new(),
    };
    ui.dashboard.update(ui.cx, |this, cx| {
        this.update_status = update_view::UpdateStatus::Available(release);
        cx.notify();
    });
    ui.cx.run_until_parked();
    assert!(
        ui.find("update-notes").is_some(),
        "the notes of the offered version"
    );
    ui.click("update-install");
    if update::method() == update::Method::Page {
        assert_eq!(update::tests::OPENED.take(), ["the page"]);
    } else {
        // no installer in that release
        assert!(ui.read(failed));
    }
    assert!(ui.sent().is_empty());
}
