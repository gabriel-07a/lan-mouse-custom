//! The X11 and Wayland clipboard backends against a real server, with real
//! applications on the other side (`xclip`, `wl-copy`, `wl-paste`).
//!
//! Run through `scripts/x11-headless.sh --test` (Xvfb) and
//! `scripts/sway-headless.sh --test` (sway): both start a throwaway server
//! and say so in the environment. Without them every test returns at once,
//! so `cargo test` never touches the developer's own clipboard.
#![cfg(all(unix, not(target_os = "macos")))]

use std::{
    io::Write,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use input_clipboard::{Clipboard, ClipboardSnapshot, Format, wayland, x11};

/// A copy reaches the backend (or an application) within this.
const ARRIVES: Duration = Duration::from_secs(10);
/// Nothing may arrive during this.
const QUIET: Duration = Duration::from_secs(1);

const BEFORE: &[u8] = b"before the start";
const HTML: &[u8] = b"<b>ol\xc3\xa1</b>";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff\x00 not a real picture";

#[derive(Clone, Copy, PartialEq)]
enum Server {
    X11,
    Wayland,
}

/// The server of this run, if there is one.
fn server() -> Option<Server> {
    let set = |name| std::env::var_os(name).is_some();
    if set("LAN_MOUSE_X11_HEADLESS") {
        Some(Server::X11)
    } else if set("LAN_MOUSE_WLROOTS_HEADLESS") {
        Some(Server::Wayland)
    } else {
        eprintln!("skipped: run through scripts/x11-headless.sh or scripts/sway-headless.sh");
        None
    }
}

impl Server {
    fn backend(self) -> Box<dyn Clipboard> {
        match self {
            Self::X11 => Box::new(x11::X11Clipboard::new().expect("X11 clipboard")),
            Self::Wayland => Box::new(wayland::WaylandClipboard::new().expect("Wayland clipboard")),
        }
    }

    /// How applications on this server call the text format.
    fn text(self) -> &'static str {
        match self {
            Self::X11 => "UTF8_STRING",
            Self::Wayland => "text/plain;charset=utf-8",
        }
    }

    /// Ctrl+C in another application.
    fn copy(self, target: &str, data: &[u8]) {
        let mut command = match self {
            Self::X11 => {
                let mut c = Command::new("xclip");
                c.args(["-selection", "clipboard", "-i", "-t", target]);
                c
            }
            Self::Wayland => {
                let mut c = Command::new("wl-copy");
                c.args(["--type", target]);
                c
            }
        };
        let mut app = command
            .stdin(Stdio::piped())
            // it stays in the background serving the copy
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start the copying application");
        app.stdin
            .take()
            .expect("piped")
            .write_all(data)
            .expect("hand over the copy");
        assert!(app.wait().expect("copy").success());
    }

    /// Ctrl+V in another application.
    fn paste(self, target: &str) -> Vec<u8> {
        let mut command = Command::new("timeout");
        command.arg("10");
        match self {
            Self::X11 => command.args(["xclip", "-selection", "clipboard", "-o", "-t", target]),
            Self::Wayland => command.args(["wl-paste", "--no-newline", "--type", target]),
        };
        command
            .output()
            .expect("run the pasting application")
            .stdout
    }
}

fn snapshot(items: &[(Format, &[u8])]) -> ClipboardSnapshot {
    ClipboardSnapshot::from_items(items.iter().map(|(f, d)| (*f, d.to_vec())))
}

async fn next(clipboard: &mut dyn Clipboard, what: &str) -> ClipboardSnapshot {
    tokio::time::timeout(ARRIVES, clipboard.changed())
        .await
        .unwrap_or_else(|_| panic!("{what}: the copy never arrived"))
        .expect("backend")
        .expect("backend is running")
}

/// A backend that has already reported the copy that was there before it.
async fn started(server: Server) -> Box<dyn Clipboard> {
    server.copy(server.text(), BEFORE);
    let mut clipboard = server.backend();
    let got = next(clipboard.as_mut(), "initial clipboard").await;
    assert_eq!(got.get(Format::Text), Some(BEFORE));
    clipboard
}

async fn nothing_arrives(clipboard: &mut dyn Clipboard, what: &str) {
    if let Ok(change) = tokio::time::timeout(QUIET, clipboard.changed()).await {
        let formats = change
            .expect("backend")
            .map(|s| s.formats().collect::<Vec<_>>());
        panic!("{what}: unexpected change {formats:?}");
    }
}

/// `write`, then wait until applications see it (X11 takes the selection on
/// another thread).
async fn write_and_wait(server: Server, clipboard: &mut dyn Clipboard, text: &[u8]) {
    clipboard
        .write(&snapshot(&[(Format::Text, text)]))
        .await
        .expect("write");
    let start = Instant::now();
    while server.paste(server.text()) != text {
        assert!(start.elapsed() < ARRIVES, "the written text never showed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Text that cannot survive a truncated, reordered or repeated chunk.
fn long_text(bytes: usize) -> Vec<u8> {
    let mut text = String::with_capacity(bytes + 16);
    let mut n = 0;
    while text.len() < bytes {
        text.push_str(&format!("{n} linha\n"));
        n += 1;
    }
    text.into_bytes()
}

fn assert_same(got: &[u8], expected: &[u8], what: &str) {
    assert!(
        got == expected,
        "{what}: got {} bytes, expected {}",
        got.len(),
        expected.len()
    );
}

#[tokio::test]
async fn every_format_copied_in_an_application_arrives() {
    let Some(server) = server() else { return };
    let mut clipboard = started(server).await;
    for (target, format, data) in [
        (server.text(), Format::Text, "olá, 世界 🎉".as_bytes()),
        ("text/html", Format::Html, HTML),
        ("image/png", Format::Png, PNG),
    ] {
        server.copy(target, data);
        let got = next(clipboard.as_mut(), target).await;
        assert_eq!(got.get(format), Some(data), "{target}");
        assert_eq!(clipboard.read().await.expect("read"), got);
    }
}

#[tokio::test]
async fn what_the_peer_sent_pastes_in_every_format_and_is_not_echoed() {
    let Some(server) = server() else { return };
    let mut clipboard = started(server).await;
    write_and_wait(server, clipboard.as_mut(), b"first").await;
    let sent = snapshot(&[
        (Format::Text, "olá 🎉".as_bytes()),
        (Format::Html, HTML),
        (Format::Png, PNG),
    ]);
    clipboard.write(&sent).await.expect("write");
    let start = Instant::now();
    while server.paste("image/png") != PNG {
        assert!(start.elapsed() < ARRIVES, "the image never showed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(server.paste(server.text()), "olá 🎉".as_bytes());
    assert_eq!(server.paste("text/html"), HTML);
    nothing_arrives(clipboard.as_mut(), "own write").await;
}

/// The peer's text is here, the user copies something else and then that
/// same text again: both copies are theirs and both have to reach the peer.
#[tokio::test]
async fn copying_the_peers_text_again_counts_as_a_copy() {
    let Some(server) = server() else { return };
    let mut clipboard = started(server).await;
    write_and_wait(server, clipboard.as_mut(), b"from the peer").await;
    nothing_arrives(clipboard.as_mut(), "own write").await;
    for text in ["something else", "from the peer"] {
        server.copy(server.text(), text.as_bytes());
        let got = next(clipboard.as_mut(), text).await;
        assert_eq!(got.get(Format::Text), Some(text.as_bytes()));
    }
}

#[tokio::test]
async fn a_large_copy_crosses_whole_both_ways() {
    let Some(server) = server() else { return };
    let mut clipboard = started(server).await;
    // below and above one X11 property, and several of the owner's chunks
    for size in [200 * 1024, 700 * 1024, 5 * 1024 * 1024] {
        let text = long_text(size);
        server.copy(server.text(), &text);
        let got = next(clipboard.as_mut(), &format!("{size} bytes")).await;
        assert_same(got.get(Format::Text).expect("text"), &text, "copied here");

        let text = long_text(size + 1000);
        clipboard
            .write(&snapshot(&[(Format::Text, &text)]))
            .await
            .expect("write");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_same(&server.paste(server.text()), &text, "pasted here");
    }
}

/// A clipboard manager reads the large text while the user pastes it, and a
/// new copy from the peer arrives in the middle.
#[tokio::test]
async fn a_large_text_is_served_to_several_applications_at_once() {
    let Some(server) = server() else { return };
    let mut clipboard = started(server).await;
    let text = long_text(5 * 1024 * 1024);
    write_and_wait(server, clipboard.as_mut(), &text).await;
    let pastes: Vec<_> = (0..3)
        .map(|_| std::thread::spawn(move || server.paste(server.text())))
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    write_and_wait(server, clipboard.as_mut(), b"newer").await;
    for paste in pastes {
        let got = paste.join().expect("paste");
        // one that asked late may already get the newer text, never a mix
        assert!(got == b"newer" || got == text, "got {} bytes", got.len());
    }
}

/// A copy over the limit is skipped, not cut, and the next one works.
#[tokio::test]
async fn a_copy_over_the_limit_is_skipped() {
    let Some(server) = server() else { return };
    let mut clipboard = started(server).await;
    server.copy(server.text(), &long_text(17 * 1024 * 1024));
    nothing_arrives(clipboard.as_mut(), "17 MiB").await;
    server.copy(server.text(), b"small");
    let got = next(clipboard.as_mut(), "after the large one").await;
    assert_eq!(got.get(Format::Text), Some(&b"small"[..]));
}

#[tokio::test]
async fn what_was_copied_before_the_start_is_there() {
    let Some(server) = server() else { return };
    // `started` waits for exactly that
    started(server).await;
}

/// A password manager marks its copies; those never leave this PC.
#[tokio::test]
async fn a_password_is_never_read() {
    let Some(server) = server() else { return };
    let mut clipboard = started(server).await;
    match server {
        Server::X11 => {
            let _owner = password_manager_x11();
            nothing_arrives(clipboard.as_mut(), "password").await;
        }
        Server::Wayland => {
            use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};
            let offer = |mime: &str, data: &[u8]| MimeSource {
                source: Source::Bytes(data.into()),
                mime_type: MimeType::Specific(mime.into()),
            };
            Options::new()
                .copy_multi(vec![
                    offer("text/plain;charset=utf-8", b"hunter2"),
                    offer("x-kde-passwordManagerHint", b"secret"),
                ])
                .expect("copy the password");
            nothing_arrives(clipboard.as_mut(), "password").await;
        }
    }
    let last = clipboard.read().await.expect("read");
    assert_eq!(last.get(Format::Text), Some(BEFORE));
}

/// Owns CLIPBOARD the way KeePassXC does on X11, until dropped.
fn password_manager_x11() -> impl Drop {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use x11rb::{
        CURRENT_TIME,
        connection::Connection,
        protocol::{
            Event,
            xproto::{
                AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
                SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, WindowClass,
            },
        },
        wrapper::ConnectionExt as _,
    };

    struct Owner(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
    impl Drop for Owner {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            let result = self.1.take().expect("running").join();
            if !std::thread::panicking() {
                result.expect("the password manager ran");
            }
        }
    }

    let (conn, screen) = x11rb::connect(None).expect("X server");
    let window = conn.generate_id().expect("id");
    let root = conn.setup().roots[screen].root;
    conn.create_window(
        0,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )
    .expect("window");
    let atom = |name: &str| {
        let cookie = conn.intern_atom(false, name.as_bytes()).expect("atom");
        cookie.reply().expect("atom").atom
    };
    let (clipboard, targets) = (atom("CLIPBOARD"), atom("TARGETS"));
    let (utf8, hint) = (atom("UTF8_STRING"), atom("x-kde-passwordManagerHint"));
    conn.set_selection_owner(window, clipboard, CURRENT_TIME)
        .expect("own")
        .check()
        .expect("own");

    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            let Some(event) = conn.poll_for_event().expect("event") else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let Event::SelectionRequest(request) = event else {
                continue;
            };
            let (to, property) = (request.requestor, request.property);
            if request.target == targets {
                let offered = [targets, utf8, hint];
                conn.change_property32(PropMode::REPLACE, to, property, AtomEnum::ATOM, &offered)
            } else {
                let data: &[u8] = if request.target == hint {
                    b"secret"
                } else {
                    b"hunter2"
                };
                conn.change_property8(PropMode::REPLACE, to, property, request.target, data)
            }
            .expect("answer");
            conn.send_event(
                false,
                to,
                EventMask::NO_EVENT,
                SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: to,
                    selection: request.selection,
                    target: request.target,
                    property,
                },
            )
            .expect("notify");
            conn.flush().expect("flush");
        }
    });
    Owner(stop, Some(thread))
}

/// Files copied in a file manager are known by their paths, and files that
/// came from the peer paste in one. (X11 shares no files.)
#[tokio::test]
async fn copied_files_travel_as_paths_on_wayland() {
    let Some(server @ Server::Wayland) = server() else {
        return;
    };
    let mut clipboard = started(server).await;
    let here = [std::path::PathBuf::from("/tmp/uma foto ç.png")];
    let item = input_clipboard::files::local_item(&here);
    server.copy("text/uri-list", &input_clipboard::files::uri_list(&here));
    let got = next(clipboard.as_mut(), "files").await;
    assert_eq!(got.get(Format::Files), Some(&item[..]));

    let there = [std::path::PathBuf::from("/tmp/recebido/a b.txt")];
    let item = input_clipboard::files::local_item(&there);
    clipboard
        .write(&snapshot(&[(Format::Files, &item)]))
        .await
        .expect("write");
    let start = Instant::now();
    while server.paste("text/uri-list") != input_clipboard::files::uri_list(&there) {
        assert!(start.elapsed() < ARRIVES, "the files never showed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        server.paste("x-special/gnome-copied-files"),
        input_clipboard::files::gnome_copied(&there)
    );
    nothing_arrives(clipboard.as_mut(), "own files").await;
}
