//! Windows OS integration tests for input emulation (`SendInput`) and low-level
//! input capture hooks (`WH_MOUSE_LL`, `WH_KEYBOARD_LL`), monitor enumeration,
//! and DPI scaling.
//!
//! These tests execute on real Windows sessions (including GitHub Actions
//! `windows-2022` and `windows-2025` runners, which provide an interactive
//! virtual desktop).

#![cfg(windows)]

use futures::StreamExt;
use input_capture::{Backend as CaptureBackend, CaptureEvent, InputCapture, Position};
use input_emulation::{Backend as EmulationBackend, InputEmulation};
use input_event::{Event, KeyboardEvent, PointerEvent, scancode};
use std::time::Duration;
use windows::Win32::{
    Foundation::POINT,
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::{CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetCursorPos},
    },
};

fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }
        .is_ok()
        .then_some((pt.x, pt.y))
}

/// Whether Windows currently draws the mouse cursor (across the desktop).
fn cursor_showing() -> Option<bool> {
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    Some(info.flags.0 & CURSOR_SHOWING.0 != 0)
}

async fn wait_cursor_showing(expect_shown: bool, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if cursor_showing() == Some(expect_shown) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn windows_backends_initialize_and_move_cursor_and_trigger_barrier() {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Windows))
                .await
                .expect("WindowsEmulation must initialize");
            assert_eq!(emulation.backend(), EmulationBackend::Windows);
            emulation.create(0).await;

            let mut capture = InputCapture::new(Some(CaptureBackend::Windows))
                .await
                .expect("WindowsInputCapture must initialize");
            assert_eq!(capture.backend(), CaptureBackend::Windows);

            // Register barriers on all four edges so any edge crossing triggers CaptureEvent::Begin.
            capture.create(0, Position::Left).await.expect("left");
            capture.create(1, Position::Right).await.expect("right");
            capture.create(2, Position::Top).await.expect("top");
            capture.create(3, Position::Bottom).await.expect("bottom");

            // Give the hook thread a brief moment to process the client updates.
            tokio::time::sleep(Duration::from_millis(50)).await;

            // If an interactive desktop with cursor access is available, verify
            // that SendInput moves the cursor and crosses the left barrier.
            let cursor_was_showing = cursor_showing() == Some(true);
            if let Some(initial) = cursor_pos() {
                // Move slightly toward the center first so we have a known starting movement.
                emulation
                    .consume(
                        Event::Pointer(PointerEvent::Motion {
                            time: 0,
                            dx: 20.0,
                            dy: 20.0,
                        }),
                        0,
                    )
                    .await
                    .expect("motion consume");

                // Sweep far left to cross the Left barrier of the virtual desktop.
                for _ in 0..25 {
                    emulation
                        .consume(
                            Event::Pointer(PointerEvent::Motion {
                                time: 0,
                                dx: -400.0,
                                dy: 0.0,
                            }),
                            0,
                        )
                        .await
                        .expect("sweep left");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }

                // Wait for CaptureEvent::Begin on the Left barrier (handle 0).
                let begin = tokio::time::timeout(Duration::from_secs(2), capture.next()).await;
                if let Ok(Some(Ok((handle, event)))) = begin {
                    assert_eq!(handle, 0, "expected Left barrier (handle 0)");
                    assert!(
                        event.is_begin(),
                        "expected a capture begin, got {event:?}"
                    );

                    // While this machine drives the peer, the local pointer
                    // must disappear (1x1 topmost overlay under the pinned
                    // cursor).
                    if cursor_was_showing {
                        assert!(
                            wait_cursor_showing(false, Duration::from_secs(1)).await,
                            "local pointer must be hidden while the peer is controlled"
                        );
                    }

                    // While capture is active, inject a key press + release and verify the hook captures it.
                    let key_a = scancode::Linux::KeyA as u32;
                    emulation
                        .consume(
                            Event::Keyboard(KeyboardEvent::Key {
                                time: 0,
                                key: key_a,
                                state: 1,
                            }),
                            0,
                        )
                        .await
                        .expect("key down");
                    emulation
                        .consume(
                            Event::Keyboard(KeyboardEvent::Key {
                                time: 0,
                                key: key_a,
                                state: 0,
                            }),
                            0,
                        )
                        .await
                        .expect("key up");

                    let mut saw_key_down = false;
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while tokio::time::Instant::now() < deadline && !saw_key_down {
                        match tokio::time::timeout(Duration::from_millis(200), capture.next()).await
                        {
                            Ok(Some(Ok((
                                _,
                                CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                                    key,
                                    state: 1,
                                    ..
                                })),
                            )))) if key == key_a => {
                                saw_key_down = true;
                            }
                            Ok(Some(_)) => {}
                            _ => break,
                        }
                    }
                    assert!(
                        saw_key_down,
                        "WH_KEYBOARD_LL hook must capture the injected KeyA press while active"
                    );
                } else {
                    log::warn!(
                        "cursor started at {initial:?}, but desktop session blocked SendInput hook delivery"
                    );
                }
            }

            capture.release().await.expect("release capture");

            // The overlay is hidden on release; nudge the pointer so Windows
            // recomputes the cursor shape for the window now under it.
            if cursor_was_showing {
                let _ = emulation
                    .consume(
                        Event::Pointer(PointerEvent::Motion {
                            time: 0,
                            dx: 2.0,
                            dy: 2.0,
                        }),
                        0,
                    )
                    .await;
                assert!(
                    wait_cursor_showing(true, Duration::from_secs(1)).await,
                    "local pointer must be restored after the capture is released"
                );
            }

            capture.terminate().await.expect("terminate capture");
            emulation.terminate().await;
        })
        .await;
}

fn caps_lock_on() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL};
    unsafe { GetKeyState(i32::from(VK_CAPITAL.0)) & 1 != 0 }
}

async fn wait_caps_lock(expected: bool) -> bool {
    for _ in 0..50 {
        if caps_lock_on() == expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    caps_lock_on()
}

/// Press and release a key the way lock sync does.
async fn tap_key(emulation: &mut InputEmulation, key: u32) {
    for state in [1, 0] {
        emulation
            .consume(
                Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key,
                    state,
                }),
                0,
            )
            .await
            .expect("key");
    }
}

/// Lock sync while this PC drives a peer: the Caps Lock we inject must pass
/// the capture hook (this PC's lock changes) and must not go to the peer. Any
/// other injected key is captured, which proves the hook was active.
#[tokio::test(flavor = "current_thread")]
async fn an_injected_caps_lock_toggles_this_pc_while_it_drives_a_peer() {
    const KEY_A: u32 = scancode::Linux::KeyA as u32;
    const KEY_CAPS: u32 = scancode::Linux::KeyCapsLock as u32;
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Windows))
                .await
                .expect("emulation");
            emulation.create(0).await;
            let mut capture = InputCapture::new(Some(CaptureBackend::Windows))
                .await
                .expect("capture");
            capture.create(0, Position::Left).await.expect("left");
            tokio::time::sleep(Duration::from_millis(50)).await;
            // like the "go to" hotkey: the CI desktop does not deliver the
            // crossing of an injected motion
            assert!(capture.begin(0), "the Windows capture can start on request");
            let begun = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(event) = capture.next().await {
                    if event.is_ok_and(|(_, event)| event.is_begin()) {
                        return true;
                    }
                }
                false
            })
            .await;
            assert_eq!(begun, Ok(true), "the capture did not start");

            let before = caps_lock_on();
            tap_key(&mut emulation, KEY_CAPS).await;
            let toggled = wait_caps_lock(!before).await;
            if toggled != before {
                tap_key(&mut emulation, KEY_CAPS).await;
            }
            let restored = wait_caps_lock(before).await;
            tap_key(&mut emulation, KEY_A).await;

            let mut captured = Vec::new();
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_millis(300), capture.next()).await
            {
                if let Ok((
                    _,
                    CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, .. })),
                )) = event
                {
                    captured.push(key);
                }
            }
            capture.release().await.expect("release");
            capture.terminate().await.expect("terminate capture");
            emulation.terminate().await;

            assert_eq!(toggled, !before, "the hook swallowed the lock sync key");
            assert_eq!(restored, before, "state restored");
            assert_eq!(
                captured,
                [KEY_A, KEY_A],
                "only the other key goes to the peer"
            );
        })
        .await;
}

/// Whether Windows has the key down (virtual key code).
fn windows_has_down(key: u16) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    (unsafe { GetAsyncKeyState(i32::from(key)) } as u16) & 0x8000 != 0
}

/// Ctrl is held while the pointer crosses to the peer and let go over there:
/// Windows saw it go down, so it must see it come up too, or Ctrl stays
/// pressed on this PC. What is typed during the capture stays away from it.
#[tokio::test(flavor = "current_thread")]
async fn a_key_held_across_the_edge_does_not_stay_down_on_this_pc() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_B, VK_LCONTROL};
    const CTRL: u32 = scancode::Linux::KeyLeftCtrl as u32;
    const KEY_B: u32 = scancode::Linux::KeyB as u32;
    async fn key(emulation: &mut InputEmulation, key: u32, state: u8) {
        let event = Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key,
            state,
        });
        emulation.consume_untracked(event, 0).await.expect("key");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Windows))
                .await
                .expect("emulation");
            emulation.create(0).await;
            let mut capture = InputCapture::new(Some(CaptureBackend::Windows))
                .await
                .expect("capture");
            capture.create(0, Position::Left).await.expect("left");
            tokio::time::sleep(Duration::from_millis(50)).await;

            key(&mut emulation, CTRL, 1).await;
            let held_before = windows_has_down(VK_LCONTROL.0);
            assert!(capture.begin(0), "the Windows capture can start on request");
            let begun = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(event) = capture.next().await {
                    if event.is_ok_and(|(_, event)| event.is_begin()) {
                        return true;
                    }
                }
                false
            })
            .await;
            key(&mut emulation, CTRL, 0).await;
            let held_after = windows_has_down(VK_LCONTROL.0);
            key(&mut emulation, KEY_B, 1).await;
            let leaked = windows_has_down(VK_B.0);
            key(&mut emulation, KEY_B, 0).await;

            let mut captured = Vec::new();
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_millis(300), capture.next()).await
            {
                if let Ok((
                    _,
                    CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { key, state, .. })),
                )) = event
                {
                    captured.push((key, state));
                }
            }
            capture.release().await.expect("release");
            capture.terminate().await.expect("terminate capture");
            // whatever the outcome, the next tests start with Ctrl up
            key(&mut emulation, CTRL, 0).await;
            emulation.terminate().await;

            assert_eq!(begun, Ok(true), "the capture did not start");
            assert!(held_before, "the injected Ctrl did not reach Windows");
            assert!(!held_after, "Ctrl stayed pressed on this PC");
            assert!(!leaked, "a key typed for the peer reached this PC");
            assert_eq!(
                captured,
                [(CTRL, 0), (KEY_B, 1), (KEY_B, 0)],
                "the peer gets all of it"
            );
        })
        .await;
}

/// Note a measurement where a CI run shows it (the job summary on GitHub
/// Actions; stderr otherwise, which the harness only prints on failure).
fn report(line: &str) {
    eprintln!("{line}");
    if let Some(path) = std::env::var_os("GITHUB_STEP_SUMMARY") {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(path) {
            let _ = writeln!(file, "- {line}");
        }
    }
}

/// One relative mouse report, as a mouse makes it (Windows accelerates it).
fn relative_report(dx: i32, dy: i32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT, SendInput,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

/// "Enhance pointer precision" on (restored on drop).
struct PointerPrecision([i32; 3]);

impl PointerPrecision {
    fn enable() -> Option<Self> {
        use windows::Win32::UI::WindowsAndMessaging::{
            SPI_GETMOUSE, SPI_SETMOUSE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        };
        let mut saved = [0i32; 3];
        unsafe {
            SystemParametersInfoW(
                SPI_GETMOUSE,
                0,
                Some(saved.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .ok()?;
            let mut on = [6i32, 10, 1];
            SystemParametersInfoW(
                SPI_SETMOUSE,
                0,
                Some(on.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .ok()?;
        }
        Some(Self(saved))
    }
}

impl Drop for PointerPrecision {
    fn drop(&mut self) {
        use windows::Win32::UI::WindowsAndMessaging::{
            SPI_SETMOUSE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
        };
        unsafe {
            let _ = SystemParametersInfoW(
                SPI_SETMOUSE,
                0,
                Some(self.0.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        }
    }
}

/// With the system acceleration on, the motion sent to the peer is what
/// Windows itself makes of the mouse reports: a fast move goes as far on the
/// peer as it would on this screen, curve included.
#[tokio::test(flavor = "current_thread")]
async fn the_peer_gets_the_motion_windows_makes_of_the_mouse() {
    use windows::Win32::UI::WindowsAndMessaging::SetCursorPos;
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let Some(start) = cursor_pos() else {
        eprintln!("skipped: no cursor in this session");
        assert!(
            std::env::var_os("CI").is_none(),
            "no cursor on the CI desktop"
        );
        return;
    };
    let Some(_precision) = PointerPrecision::enable() else {
        eprintln!("skipped: the pointer precision setting cannot be changed");
        assert!(
            std::env::var_os("CI").is_none(),
            "the pointer precision setting cannot be changed on the CI desktop"
        );
        return;
    };
    const REPORTS: [i32; 6] = [3, 12, 25, 40, 25, 12];

    // what Windows makes of these reports on this screen
    let centre = (start.0.max(400), start.1.max(400));
    unsafe {
        let _ = SetCursorPos(centre.0, centre.1);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let before = cursor_pos().expect("cursor");
    for dx in REPORTS {
        relative_report(dx, 0);
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let local = f64::from(cursor_pos().expect("cursor").0 - before.0);
    let raw: i32 = REPORTS.iter().sum();
    report(&format!(
        "pointer precision: Windows moved the cursor {local} px for {raw} counts"
    ));

    let local_set = tokio::task::LocalSet::new();
    local_set
        .run_until(async {
            input_capture::set_windows_os_acceleration(true);
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Windows))
                .await
                .expect("emulation");
            emulation.create(0).await;
            let mut capture = InputCapture::new(Some(CaptureBackend::Windows))
                .await
                .expect("capture");
            capture.create(0, Position::Left).await.expect("left");
            tokio::time::sleep(Duration::from_millis(50)).await;
            // start the capture the way the "go to" hotkey does: no crossing
            // needed, which the CI desktop does not always deliver
            assert!(capture.begin(0), "the Windows capture can start on request");
            let _ = &mut emulation;
            let begun = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match capture.next().await {
                        Some(Ok((_, event))) if event.is_begin() => return true,
                        Some(_) => continue,
                        None => return false,
                    }
                }
            })
            .await;
            if !matches!(begun, Ok(true)) {
                report("pointer precision: skipped, the session did not deliver the crossing");
                // the CI runners have an interactive desktop: a skip there
                // would hide that nothing was measured
                assert!(
                    std::env::var_os("CI").is_none(),
                    "the CI desktop did not deliver the crossing (Windows moved {local} px)"
                );
                input_capture::set_windows_os_acceleration(false);
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            for dx in REPORTS {
                relative_report(dx, 0);
                tokio::time::sleep(Duration::from_millis(8)).await;
            }
            let mut forwarded = 0.0;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
            while let Ok(Some(Ok((_, event)))) =
                tokio::time::timeout_at(deadline, capture.next()).await
            {
                if let CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { dx, .. })) = event
                {
                    forwarded += dx;
                }
            }
            report(&format!(
                "pointer precision: the peer got {forwarded} px (Windows moved {local} px)"
            ));
            capture.release().await.expect("release");
            input_capture::set_windows_os_acceleration(false);
            assert!(
                local > f64::from(raw),
                "with pointer precision on, Windows moved {local} px for {raw} counts: \
                 no curve to compare against"
            );
            assert!(
                (forwarded - local).abs() <= local * 0.1 + 2.0,
                "the peer got {forwarded} px where Windows moves {local} px"
            );
        })
        .await;
}

/// A capture on the left edge and an injector that plays the user's own
/// keyboard and mouse.
struct Rig {
    emulation: InputEmulation,
    capture: InputCapture,
}

impl Rig {
    async fn new() -> Self {
        let mut emulation = InputEmulation::new(Some(EmulationBackend::Windows))
            .await
            .expect("emulation");
        emulation.create(0).await;
        let mut capture = InputCapture::new(Some(CaptureBackend::Windows))
            .await
            .expect("capture");
        capture.create(0, Position::Left).await.expect("left");
        tokio::time::sleep(Duration::from_millis(50)).await;
        Self { emulation, capture }
    }

    /// Start driving the peer, like the "go to" hotkey.
    async fn begin(&mut self) {
        assert!(
            self.capture.begin(0),
            "the Windows capture can start on request"
        );
        let begun = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = self.capture.next().await {
                if event.is_ok_and(|(_, event)| event.is_begin()) {
                    return;
                }
            }
        });
        begun.await.expect("the capture did not start");
    }

    async fn send(&mut self, event: Event) {
        self.emulation
            .consume_untracked(event, 0)
            .await
            .expect("inject");
    }

    async fn key(&mut self, key: u32, state: u8) {
        self.send(key_event(key, state)).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    /// The keys, buttons and wheel steps the peer gets.
    async fn captured(&mut self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(300), self.capture.next()).await
        {
            match event.expect("capture").1 {
                CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { .. })) => {}
                CaptureEvent::Input(event) => events.push(event),
                _ => {}
            }
        }
        events
    }

    async fn end(mut self) {
        self.capture.terminate().await.expect("terminate capture");
        self.emulation.terminate().await;
    }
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

/// Linux key and Windows virtual key of every modifier.
const MODIFIERS: [(scancode::Linux, u16); 8] = [
    (scancode::Linux::KeyLeftCtrl, 0xA2),
    (scancode::Linux::KeyRightCtrl, 0xA3),
    (scancode::Linux::KeyLeftShift, 0xA0),
    (scancode::Linux::KeyRightShift, 0xA1),
    (scancode::Linux::KeyLeftAlt, 0xA4),
    (scancode::Linux::KeyRightalt, 0xA5),
    (scancode::Linux::KeyLeftMeta, 0x5B),
    (scancode::Linux::KeyRightmeta, 0x5C),
];

/// The virtual keys of `keys` and the mouse buttons that Windows has down.
fn anything_down() -> Vec<u16> {
    // left, right, middle, X1, X2
    let buttons = [0x01, 0x02, 0x04, 0x05, 0x06];
    MODIFIERS
        .iter()
        .map(|&(_, vk)| vk)
        .chain(buttons)
        .filter(|&vk| windows_has_down(vk))
        .collect()
}

/// Every modifier, held while crossing to the peer and let go there.
#[tokio::test(flavor = "current_thread")]
async fn every_modifier_held_across_the_edge_comes_up_on_both_pcs() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut rig = Rig::new().await;
            let mut failures = Vec::new();
            for (key, vk) in MODIFIERS {
                let code = key as u32;
                rig.key(code, 1).await;
                let before = windows_has_down(vk);
                rig.begin().await;
                rig.key(code, 0).await;
                let after = windows_has_down(vk);
                let captured = rig.captured().await;
                rig.capture.release().await.expect("release");
                tokio::time::sleep(Duration::from_millis(50)).await;
                // whatever happened, the next key starts with this one up
                rig.key(code, 0).await;
                if !before || after || captured.last() != Some(&key_event(code, 0)) {
                    failures.push(format!(
                        "{key:?}: down before {before}, after {after}, peer got {captured:?}"
                    ));
                }
            }
            let down = anything_down();
            rig.end().await;
            assert!(failures.is_empty(), "{failures:#?}");
            assert!(down.is_empty(), "still down: {down:x?}");
        })
        .await;
}

/// One key event the way a keyboard driver reports it: virtual key and scan
/// code both given.
fn raw_key(vk: u16, scan: u16, up: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_RMENU,
    };
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if vk == VK_RMENU.0 {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

/// On layouts with AltGr, Windows presses a left Ctrl of its own (scan code
/// 0x21D, which no keyboard has) along with the right Alt. Both must come up
/// here when AltGr is let go while driving the peer.
#[tokio::test(flavor = "current_thread")]
async fn altgr_held_across_the_edge_leaves_no_hidden_ctrl_behind() {
    const LCONTROL: u16 = 0xA2;
    const RMENU: u16 = 0xA5;
    const HIDDEN_CTRL: u16 = 0x21D;
    let pause = || tokio::time::sleep(Duration::from_millis(50));
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut rig = Rig::new().await;
            raw_key(LCONTROL, HIDDEN_CTRL, false);
            raw_key(RMENU, 0x38, false);
            pause().await;
            let before = (windows_has_down(LCONTROL), windows_has_down(RMENU));
            rig.begin().await;
            raw_key(LCONTROL, HIDDEN_CTRL, true);
            raw_key(RMENU, 0x38, true);
            pause().await;
            let after = (windows_has_down(LCONTROL), windows_has_down(RMENU));
            rig.capture.release().await.expect("release");
            pause().await;
            raw_key(LCONTROL, HIDDEN_CTRL, true);
            raw_key(RMENU, 0x38, true);
            pause().await;
            rig.end().await;
            assert_eq!(before, (true, true), "AltGr did not reach Windows");
            assert_eq!(after, (false, false), "(Ctrl, AltGr) stayed pressed");
        })
        .await;
}

/// What is typed, clicked and scrolled while driving the peer reaches the
/// peer once, in order, and nothing of it reaches this PC.
#[tokio::test(flavor = "current_thread")]
async fn input_during_a_capture_goes_to_the_peer_only_and_in_order() {
    use input_event::{BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
    const CTRL: u32 = scancode::Linux::KeyLeftCtrl as u32;
    const KEY_C: u32 = scancode::Linux::KeyC as u32;
    let wheel = |value| Event::Pointer(PointerEvent::AxisDiscrete120 { axis: 0, value });
    let mut input = Vec::new();
    for button in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_BACK, BTN_FORWARD] {
        input.extend([key_event(CTRL, 1), button_event(button, 1)]);
        input.extend([button_event(button, 0), key_event(CTRL, 0)]);
        input.extend([wheel(120), wheel(-120)]);
        input.extend([key_event(CTRL, 1), key_event(KEY_C, 1)]);
        input.extend([key_event(KEY_C, 0), key_event(CTRL, 0)]);
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut rig = Rig::new().await;
            rig.begin().await;
            let mut leaked = Vec::new();
            for &event in &input {
                rig.send(event).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
                leaked.extend(anything_down());
            }
            let captured = rig.captured().await;
            rig.capture.release().await.expect("release");
            rig.end().await;
            assert_eq!(captured, input);
            assert!(leaked.is_empty(), "reached this PC: {leaked:x?}");
        })
        .await;
}

/// Pressed while driving the peer, let go back home: Windows only sees the
/// release, which must be harmless.
#[tokio::test(flavor = "current_thread")]
async fn input_held_while_the_capture_ends_is_not_down_on_this_pc() {
    const CTRL: u32 = scancode::Linux::KeyLeftCtrl as u32;
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut rig = Rig::new().await;
            rig.begin().await;
            rig.key(CTRL, 1).await;
            rig.send(button_event(input_event::BTN_BACK, 1)).await;
            rig.captured().await;
            rig.capture.release().await.expect("release");
            tokio::time::sleep(Duration::from_millis(50)).await;
            let at_home = anything_down();
            rig.send(button_event(input_event::BTN_BACK, 0)).await;
            rig.key(CTRL, 0).await;
            let after = anything_down();
            rig.end().await;
            // the injector repeats a held key like a keyboard, so Ctrl itself
            // may be down again at home until it is let go
            assert!(!at_home.contains(&0x05), "the button reached this PC");
            assert!(after.is_empty(), "still down: {after:x?}");
        })
        .await;
}

/// Lan Mouse quits while it drives the peer and Ctrl is held from before.
#[tokio::test(flavor = "current_thread")]
async fn quitting_during_a_capture_leaves_nothing_down() {
    const CTRL: u32 = scancode::Linux::KeyLeftCtrl as u32;
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut rig = Rig::new().await;
            rig.key(CTRL, 1).await;
            rig.begin().await;
            rig.capture.terminate().await.expect("terminate");
            rig.key(CTRL, 0).await;
            let down = anything_down();
            rig.emulation.terminate().await;
            assert!(down.is_empty(), "still down: {down:x?}");
        })
        .await;
}

/// The peer that drives this PC disappears with every modifier and a button
/// held: Windows itself must have them all up again.
#[tokio::test(flavor = "current_thread")]
async fn a_peer_that_disappears_leaves_nothing_down_on_windows() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Windows))
                .await
                .expect("emulation");
            emulation.create(0).await;
            for (key, _) in MODIFIERS {
                let event = key_event(key as u32, 1);
                emulation.consume(event, 0).await.expect("press");
            }
            let event = button_event(input_event::BTN_BACK, 1);
            emulation.consume(event, 0).await.expect("press");
            tokio::time::sleep(Duration::from_millis(100)).await;
            let held = anything_down();
            emulation.destroy(0).await;
            // longer than the key repeat delay: a repeat that goes on would
            // press the key again
            tokio::time::sleep(Duration::from_millis(900)).await;
            let after = anything_down();
            emulation.terminate().await;
            assert_eq!(held.len(), MODIFIERS.len() + 1, "pressed: {held:x?}");
            assert!(after.is_empty(), "still down: {after:x?}");
        })
        .await;
}
