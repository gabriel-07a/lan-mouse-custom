//! The X11 emulation backend against a real X server: what the server itself
//! believes is pressed while a peer types and clicks, and after it is gone.
//!
//! Run through `scripts/x11-headless.sh --test` (Xvfb); without it the tests
//! return at once, so `cargo test` never types on the developer's screen.
#![cfg(all(unix, feature = "x11", not(target_os = "macos")))]

use input_emulation::{Backend, InputEmulation};
use input_event::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent};
use std::ptr;
use x11::xlib;

/// Both Ctrl, Shift, Alt and Super keys, and a letter (Linux key codes).
const KEYS: [u32; 9] = [29, 97, 42, 54, 56, 100, 125, 126, 30];
const BUTTONS: [u32; 3] = [BTN_LEFT, BTN_MIDDLE, BTN_RIGHT];

/// A second client of the X server, which only looks.
struct Server(*mut xlib::Display);

impl Server {
    fn connect() -> Option<Self> {
        if std::env::var_os("LAN_MOUSE_X11_HEADLESS").is_none() {
            eprintln!("skipped: run through scripts/x11-headless.sh --test");
            return None;
        }
        let display = unsafe { xlib::XOpenDisplay(ptr::null()) };
        assert!(!display.is_null(), "no X server");
        Some(Self(display))
    }

    /// The Linux codes of the keys that are down.
    fn keys(&self) -> Vec<u32> {
        let mut map = [0; 32];
        unsafe { xlib::XQueryKeymap(self.0, map.as_mut_ptr()) };
        (8..256)
            .filter(|code| map[code / 8] as u8 & (1 << (code % 8)) != 0)
            .map(|code| code as u32 - 8)
            .collect()
    }

    /// How many of the first three mouse buttons are down.
    fn buttons(&self) -> u32 {
        let (mut root, mut child) = (0, 0);
        let (mut x, mut y, mut window_x, mut window_y, mut mask) = (0, 0, 0, 0, 0);
        unsafe {
            xlib::XQueryPointer(
                self.0,
                xlib::XDefaultRootWindow(self.0),
                &mut root,
                &mut child,
                &mut x,
                &mut y,
                &mut window_x,
                &mut window_y,
                &mut mask,
            )
        };
        (mask & (xlib::Button1Mask | xlib::Button2Mask | xlib::Button3Mask)).count_ones()
    }

    /// Wait until `keys` are down, no others, and `buttons` buttons.
    async fn expect(&self, what: &str, keys: &[u32], buttons: u32) {
        let mut keys = keys.to_vec();
        keys.sort_unstable();
        for _ in 0..100 {
            if (self.keys(), self.buttons()) == (keys.clone(), buttons) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "{what}: expected keys {keys:?} and {buttons} buttons, the server has {:?} and {}",
            self.keys(),
            self.buttons()
        );
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        unsafe { xlib::XCloseDisplay(self.0) };
    }
}

async fn emulation() -> InputEmulation {
    let mut emulation = InputEmulation::new(Some(Backend::X11))
        .await
        .expect("X11 emulation");
    emulation.create(0).await;
    emulation
}

fn key(key: u32, state: u8) -> Event {
    Event::Keyboard(KeyboardEvent::Key {
        time: 0,
        key,
        state,
    })
}

fn button(button: u32, state: u32) -> Event {
    Event::Pointer(PointerEvent::Button {
        time: 0,
        button,
        state,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn every_key_and_button_goes_down_and_comes_up() {
    let Some(server) = Server::connect() else {
        return;
    };
    let mut emulation = emulation().await;
    for code in KEYS {
        emulation.consume(key(code, 1), 0).await.expect("press");
        server.expect("pressed", &[code], 0).await;
        // the sender's keyboard repeats it
        emulation.consume(key(code, 1), 0).await.expect("repeat");
        emulation.consume(key(code, 0), 0).await.expect("release");
        server.expect("released", &[], 0).await;
    }
    for code in BUTTONS {
        emulation.consume(button(code, 1), 0).await.expect("press");
        server.expect("pressed", &[], 1).await;
        emulation
            .consume(button(code, 0), 0)
            .await
            .expect("release");
        server.expect("released", &[], 0).await;
    }
    emulation.terminate().await;
}

/// The peer disappears, or Lan Mouse quits, with everything held.
#[tokio::test(flavor = "current_thread")]
async fn a_peer_that_disappears_leaves_nothing_down_on_the_server() {
    let Some(server) = Server::connect() else {
        return;
    };
    for quits in [false, true] {
        let mut emulation = emulation().await;
        for code in KEYS {
            emulation.consume(key(code, 1), 0).await.expect("press");
        }
        for code in BUTTONS {
            emulation.consume(button(code, 1), 0).await.expect("press");
        }
        server.expect("all held", &KEYS, 3).await;
        if quits {
            emulation.terminate().await;
        } else {
            emulation.destroy(0).await;
        }
        server
            .expect(if quits { "after quitting" } else { "peer gone" }, &[], 0)
            .await;
    }
}
