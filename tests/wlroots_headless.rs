//! End-to-end test of the wlroots emulation and layer-shell capture backends
//! against a real wlroots compositor (headless sway).
//!
//! Run through `scripts/sway-headless.sh`, which starts a throwaway headless
//! sway and sets `LAN_MOUSE_WLROOTS_HEADLESS=1`; without it the test returns
//! immediately, so a plain `cargo test` stays hermetic.
//!
//! The emulation backend (virtual pointer) plays the local user walking the
//! pointer to the left edge, where the layer-shell capture backend has put
//! its barrier surface: capture must begin, and the motion that follows must
//! come out of the capture as input for the peer instead of moving the
//! local pointer.
#![cfg(all(
    target_os = "linux",
    feature = "layer_shell_capture",
    feature = "wlroots_emulation"
))]

use std::time::Duration;

use futures::StreamExt;
use input_capture::{Backend as CaptureBackend, CaptureEvent, InputCapture, Position};
use input_emulation::{Backend as EmulationBackend, InputEmulation};
use input_event::{BTN_LEFT, BTN_RIGHT, Event, KeyboardEvent, PointerEvent};

async fn motion(emulation: &mut InputEmulation, dx: f64, dy: f64) {
    emulation
        .consume(Event::Pointer(PointerEvent::Motion { time: 0, dx, dy }), 0)
        .await
        .expect("inject motion");
}

#[tokio::test(flavor = "current_thread")]
async fn the_pointer_walked_to_the_edge_starts_capture_and_is_forwarded() {
    if std::env::var_os("LAN_MOUSE_WLROOTS_HEADLESS").is_none() {
        eprintln!("skipped: run through scripts/sway-headless.sh");
        return;
    }
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut capture = InputCapture::new(Some(CaptureBackend::LayerShell))
                .await
                .expect("layer-shell capture on sway");
            capture
                .create(0, Position::Left)
                .await
                .expect("left barrier");
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Wlroots))
                .await
                .expect("wlroots emulation on sway");
            emulation.create(0).await;

            // Walk left until the barrier surface reports the crossing.
            let mut begun = false;
            for _ in 0..400 {
                motion(&mut emulation, -20.0, 0.0).await;
                match tokio::time::timeout(Duration::from_millis(10), capture.next()).await {
                    Ok(Some(Ok((0, CaptureEvent::Begin | CaptureEvent::BeginAt(_))))) => {
                        begun = true;
                        break;
                    }
                    Ok(Some(Err(e))) => panic!("capture error: {e}"),
                    Ok(None) => panic!("capture stream ended"),
                    _ => {}
                }
            }
            assert!(begun, "walking to the left edge never started capture");

            // While captured, local motion is input for the peer.
            let mut forwarded = false;
            for _ in 0..200 {
                motion(&mut emulation, -5.0, 3.0).await;
                if let Ok(Some(Ok((
                    0,
                    CaptureEvent::Input(Event::Pointer(PointerEvent::Motion { .. })),
                )))) = tokio::time::timeout(Duration::from_millis(10), capture.next()).await
                {
                    forwarded = true;
                    break;
                }
            }
            assert!(forwarded, "motion during capture was not forwarded");

            capture.release().await.expect("release");
            capture.terminate().await.expect("terminate capture");
            emulation.terminate().await;
        })
        .await;
}

/// Typing and clicks during a capture come out of the real
/// compositor once and in order: a release that gets lost here is a key that
/// stays down on the other PC.
#[tokio::test(flavor = "current_thread")]
async fn keys_and_clicks_during_a_capture_are_forwarded_in_order() {
    if std::env::var_os("LAN_MOUSE_WLROOTS_HEADLESS").is_none() {
        eprintln!("skipped: run through scripts/sway-headless.sh");
        return;
    }
    let _ = env_logger::builder().is_test(true).try_init();
    let key = |key, state| {
        Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key,
            state,
        })
    };
    let button = |button, state| {
        Event::Pointer(PointerEvent::Button {
            time: 0,
            button,
            state,
        })
    };
    const CTRL: u32 = 29;
    const SHIFT: u32 = 42;
    const KEY_C: u32 = 46;
    let mut input = Vec::new();
    for _ in 0..5 {
        for event in [
            key(CTRL, 1),
            key(KEY_C, 1),
            key(KEY_C, 0),
            key(CTRL, 0),
            key(SHIFT, 1),
            button(BTN_LEFT, 1),
            button(BTN_LEFT, 0),
            key(SHIFT, 0),
            button(BTN_RIGHT, 1),
            button(BTN_RIGHT, 0),
        ] {
            input.push(event);
        }
    }
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Wlroots))
                .await
                .expect("wlroots emulation on sway");
            emulation.create(0).await;
            let mut capture = InputCapture::new(Some(CaptureBackend::LayerShell))
                .await
                .expect("layer-shell capture on sway");
            // off the edge, so that the walk below crosses it
            motion(&mut emulation, 300.0, 100.0).await;
            capture
                .create(0, Position::Left)
                .await
                .expect("left barrier");
            let mut begun = false;
            for _ in 0..400 {
                motion(&mut emulation, -20.0, 0.0).await;
                if let Ok(Some(Ok((_, event)))) =
                    tokio::time::timeout(Duration::from_millis(10), capture.next()).await
                {
                    if event.is_begin() {
                        begun = true;
                        break;
                    }
                }
            }
            assert!(begun, "walking to the left edge never started capture");
            // the surface gets the keyboard a moment after the pointer
            tokio::time::sleep(Duration::from_millis(200)).await;

            for &event in &input {
                emulation.consume(event, 0).await.expect("inject");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let mut captured = Vec::new();
            while let Ok(Some(event)) =
                tokio::time::timeout(Duration::from_millis(500), capture.next()).await
            {
                match event.expect("capture").1 {
                    CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                        key: code,
                        state,
                        ..
                    })) => captured.push(key(code, state)),
                    CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
                        button: code,
                        state,
                        ..
                    })) => captured.push(button(code, state)),
                    _ => {}
                }
            }
            capture.release().await.expect("release");
            capture.terminate().await.expect("terminate capture");
            emulation.terminate().await;
            assert_eq!(captured, input);
        })
        .await;
}

/// This sway has no keyboard of its own, like a PC that is only driven by
/// another one. Typing there, or a peer leaving, used to end the compositor
/// connection: no keyboard and no mouse either until a restart.
#[tokio::test(flavor = "current_thread")]
async fn a_pc_without_a_keyboard_can_be_typed_on_and_left() {
    if std::env::var_os("LAN_MOUSE_WLROOTS_HEADLESS").is_none() {
        eprintln!("skipped: run through scripts/sway-headless.sh");
        return;
    }
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut emulation = InputEmulation::new(Some(EmulationBackend::Wlroots))
                .await
                .expect("wlroots emulation on sway");
            let key = |state| {
                Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: 30,
                    state,
                })
            };
            // one peer only moves the mouse, the next one types
            for types in [false, true, true] {
                emulation.create(0).await;
                motion(&mut emulation, 5.0, 0.0).await;
                if types {
                    emulation.consume(key(1), 0).await.expect("press");
                    emulation.consume(key(0), 0).await.expect("release");
                }
                emulation.destroy(0).await;
                // an error of the compositor takes a moment to arrive
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            emulation.create(0).await;
            motion(&mut emulation, 5.0, 0.0).await;
            emulation.terminate().await;
        })
        .await;
}
