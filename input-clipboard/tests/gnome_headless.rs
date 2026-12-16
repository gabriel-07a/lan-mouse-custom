//! The GNOME (portal) clipboard backend against the clipboard of a real
//! GNOME Shell.
//!
//! Run through `scripts/gnome-headless.sh --test`. Without that session
//! (`LAN_MOUSE_TEST_PROBE` unset) every test returns at once, so `cargo test`
//! never touches the developer's own clipboard.
//!
//! The real `xdg-desktop-portal` asks the user for consent, so the test
//! stands in for it: [`Portal`] answers the portal calls of the shipping
//! backend and passes every clipboard operation on to Mutter, as
//! `xdg-desktop-portal-gnome` does. The other application is a second Mutter
//! session with a clipboard of its own.
#![cfg(all(unix, not(target_os = "macos")))]

use std::{
    cell::Cell,
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_clipboard::{Clipboard, ClipboardSnapshot, Format, portal::PortalClipboard};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::unix::pipe,
    runtime::Runtime,
    task::JoinHandle,
};
use zbus::{
    Connection, Proxy, fdo, interface,
    message::Header,
    zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value},
};

const MUTTER: &str = "org.gnome.Mutter.RemoteDesktop";
const MUTTER_PATH: &str = "/org/gnome/Mutter/RemoteDesktop";
const MUTTER_SESSION: &str = "org.gnome.Mutter.RemoteDesktop.Session";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

const TEXT: &str = "text/plain;charset=utf-8";
const HTML: &[u8] = b"<b>ol\xc3\xa1</b>";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff\x00 not a real picture";
/// A copy reaches the backend (or an application) within this.
const ARRIVES: Duration = Duration::from_secs(10);
/// Nothing may arrive during this.
const QUIET: Duration = Duration::from_secs(1);

type Options = HashMap<String, OwnedValue>;

/// A started Mutter session that takes part in the clipboard.
async fn mutter_session(bus: &Connection) -> zbus::Result<Proxy<'static>> {
    let manager = Proxy::new(bus, MUTTER, MUTTER_PATH, MUTTER).await?;
    let path: OwnedObjectPath = manager.call("CreateSession", &()).await?;
    Proxy::new_owned(bus.clone(), MUTTER, path, MUTTER_SESSION).await
}

async fn start_with_clipboard(session: &Proxy<'_>) -> zbus::Result<()> {
    session.call::<_, _, ()>("Start", &()).await?;
    let none: HashMap<&str, Value> = HashMap::new();
    session.call("EnableClipboard", &(none,)).await
}

async fn set_selection(session: &Proxy<'_>, mimes: &[String]) -> zbus::Result<()> {
    let options = HashMap::from([("mime-types", Value::from(mimes.to_vec()))]);
    session.call("SetSelection", &(options,)).await
}

fn failed(e: zbus::Error) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

/// `org.freedesktop.portal.Desktop`, without the consent dialog.
#[derive(Clone, Default)]
struct Portal {
    /// portal session -> Mutter session
    sessions: Arc<Mutex<HashMap<String, Proxy<'static>>>>,
}

impl Portal {
    fn mutter(&self, session: &ObjectPath<'_>) -> fdo::Result<Proxy<'static>> {
        let sessions = self.sessions.lock().expect("lock");
        let session = sessions.get(session.as_str()).cloned();
        session.ok_or_else(|| fdo::Error::AccessDenied("Invalid session".into()))
    }

    /// The client went away.
    async fn stop_sessions(&self) {
        let sessions = std::mem::take(&mut *self.sessions.lock().expect("lock"));
        for session in sessions.into_values() {
            let _ = session.call::<_, _, ()>("Stop", &()).await;
        }
    }

    /// Answer a request the way the portal does: the method returns the
    /// request's path and the result comes as a signal on it.
    fn respond(
        bus: &Connection,
        header: &Header<'_>,
        options: &Options,
        results: HashMap<&'static str, Value<'static>>,
    ) -> OwnedObjectPath {
        let path = client_path(header, options, "request", "handle_token");
        let (bus, to) = (bus.clone(), path.clone());
        tokio::spawn(async move {
            // the caller subscribes while it calls
            tokio::time::sleep(Duration::from_millis(30)).await;
            bus.emit_signal(
                None::<&str>,
                &to,
                "org.freedesktop.portal.Request",
                "Response",
                &(0u32, results),
            )
            .await
            .expect("portal response");
        });
        path
    }
}

/// The path a portal object has for this caller and token.
fn client_path(header: &Header<'_>, options: &Options, kind: &str, key: &str) -> OwnedObjectPath {
    let sender = header.sender().expect("sender").as_str();
    let sender = sender.trim_start_matches(':').replace('.', "_");
    let token: &str = options[key].downcast_ref().expect("token");
    format!("{PORTAL_PATH}/{kind}/{sender}/{token}")
        .try_into()
        .expect("valid path")
}

struct RemoteDesktopPortal(Portal);

#[interface(name = "org.freedesktop.portal.RemoteDesktop")]
impl RemoteDesktopPortal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }

    async fn create_session(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
        options: Options,
    ) -> fdo::Result<OwnedObjectPath> {
        let handle = client_path(&header, &options, "session", "session_handle_token");
        let session = mutter_session(bus).await.map_err(failed)?;
        let mut sessions = self.0.sessions.lock().expect("lock");
        sessions.insert(handle.to_string(), session);
        let results = HashMap::from([("session_handle", Value::from(handle.to_string()))]);
        Ok(Portal::respond(bus, &header, &options, results))
    }

    async fn select_devices(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
        session: ObjectPath<'_>,
        options: Options,
    ) -> fdo::Result<OwnedObjectPath> {
        self.0.mutter(&session)?;
        Ok(Portal::respond(bus, &header, &options, HashMap::new()))
    }

    async fn start(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
        session: ObjectPath<'_>,
        _parent: String,
        options: Options,
    ) -> fdo::Result<OwnedObjectPath> {
        let mutter = self.0.mutter(&session)?;
        let client = header.sender().expect("sender").to_string();
        forward_signals(bus, client, session.to_owned().into(), &mutter)
            .await
            .map_err(failed)?;
        start_with_clipboard(&mutter).await.map_err(failed)?;
        let results = HashMap::from([
            ("devices", Value::from(3u32)),
            ("clipboard_enabled", Value::from(true)),
            ("restore_token", Value::from("a-token")),
        ]);
        Ok(Portal::respond(bus, &header, &options, results))
    }
}

/// Mutter's clipboard signals, under the portal's names, to its client only.
async fn forward_signals(
    bus: &Connection,
    client: String,
    handle: OwnedObjectPath,
    mutter: &Proxy<'static>,
) -> zbus::Result<()> {
    let mut signals = mutter.receive_all_signals().await?;
    let bus = bus.clone();
    tokio::spawn(async move {
        while let Some(message) = signals.next().await {
            let body = message.body();
            let name = message.header().member().map(|m| m.to_string());
            let sent = match name.as_deref() {
                Some("SelectionOwnerChanged") => {
                    let options: Options = body.deserialize().expect("owner change");
                    let owner = HashMap::from([
                        ("mime_types", Value::from(mime_types(&options))),
                        (
                            "session_is_owner",
                            Value::from(
                                options
                                    .get("session-is-owner")
                                    .is_some_and(|v| v.downcast_ref::<bool>().unwrap_or(false)),
                            ),
                        ),
                    ]);
                    bus.emit_signal(
                        Some(client.as_str()),
                        PORTAL_PATH,
                        CLIPBOARD,
                        "SelectionOwnerChanged",
                        &(&handle, owner),
                    )
                    .await
                }
                Some("SelectionTransfer") => {
                    let (mime, serial): (String, u32) = body.deserialize().expect("transfer");
                    let args = (&handle, mime, serial);
                    bus.emit_signal(
                        Some(client.as_str()),
                        PORTAL_PATH,
                        CLIPBOARD,
                        "SelectionTransfer",
                        &args,
                    )
                    .await
                }
                _ => Ok(()),
            };
            if sent.is_err() {
                return;
            }
        }
    });
    Ok(())
}

const CLIPBOARD: &str = "org.freedesktop.portal.Clipboard";

/// Mutter wraps the list in a structure: `(as)`.
fn mime_types(options: &Options) -> Vec<String> {
    let Some(value) = options.get("mime-types") else {
        return Vec::new();
    };
    let value = value.try_clone().expect("no descriptors");
    match <(Vec<String>,)>::try_from(value) {
        Ok((mimes,)) => mimes,
        Err(_) => options["mime-types"]
            .try_clone()
            .expect("no descriptors")
            .try_into()
            .expect("a list of MIME types"),
    }
}

struct ClipboardPortal(Portal);

#[interface(name = "org.freedesktop.portal.Clipboard")]
impl ClipboardPortal {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }

    async fn request_clipboard(&self, session: ObjectPath<'_>, _o: Options) -> fdo::Result<()> {
        self.0.mutter(&session).map(drop)
    }

    async fn set_selection(&self, session: ObjectPath<'_>, options: Options) -> fdo::Result<()> {
        let mimes: Vec<String> = options["mime_types"]
            .try_clone()
            .expect("no descriptors")
            .try_into()
            .expect("a list of MIME types");
        let mutter = self.0.mutter(&session)?;
        set_selection(&mutter, &mimes).await.map_err(failed)
    }

    async fn selection_write(&self, session: ObjectPath<'_>, serial: u32) -> fdo::Result<OwnedFd> {
        let mutter = self.0.mutter(&session)?;
        let fd = mutter.call("SelectionWrite", &(serial,)).await;
        fd.map_err(failed)
    }

    async fn selection_write_done(
        &self,
        session: ObjectPath<'_>,
        serial: u32,
        success: bool,
    ) -> fdo::Result<()> {
        let mutter = self.0.mutter(&session)?;
        let done = mutter.call("SelectionWriteDone", &(serial, success)).await;
        done.map_err(failed)
    }

    async fn selection_read(&self, session: ObjectPath<'_>, mime: String) -> fdo::Result<OwnedFd> {
        let mutter = self.0.mutter(&session)?;
        let fd = mutter.call("SelectionRead", &(mime,)).await;
        fd.map_err(failed)
    }
}

/// Another application on the same desktop.
struct App {
    session: Proxy<'static>,
    /// serves the current copy
    serving: Cell<Option<JoinHandle<()>>>,
}

impl App {
    async fn start(bus: &Connection) -> Self {
        let session = mutter_session(bus).await.expect("Mutter session");
        start_with_clipboard(&session)
            .await
            .expect("Mutter clipboard");
        Self {
            session,
            serving: Cell::new(None),
        }
    }

    /// Ctrl+C: offers every format and serves each one when asked.
    async fn copy(&self, items: &[(&str, &[u8])]) {
        if let Some(previous) = self.serving.take() {
            previous.abort();
        }
        let items: HashMap<String, Vec<u8>> = items
            .iter()
            .map(|(mime, data)| (mime.to_string(), data.to_vec()))
            .collect();
        let mimes: Vec<String> = items.keys().cloned().collect();
        let mut transfers = self
            .session
            .receive_signal("SelectionTransfer")
            .await
            .expect("transfers");
        set_selection(&self.session, &mimes).await.expect("copy");
        let session = self.session.clone();
        self.serving.set(Some(tokio::spawn(async move {
            while let Some(message) = transfers.next().await {
                let (mime, serial): (String, u32) = message.body().deserialize().expect("transfer");
                let Some(data) = items.get(&mime).cloned() else {
                    let _ = session
                        .call::<_, _, ()>("SelectionWriteDone", &(serial, false))
                        .await;
                    continue;
                };
                // a later copy has its own server
                let Ok(fd) = session
                    .call::<_, _, OwnedFd>("SelectionWrite", &(serial,))
                    .await
                else {
                    continue;
                };
                let mut to = pipe::Sender::from_owned_fd(fd.into()).expect("a pipe");
                let written = to.write_all(&data).await;
                drop(to);
                let _ = session
                    .call::<_, _, ()>("SelectionWriteDone", &(serial, written.is_ok()))
                    .await;
            }
        })));
    }

    /// Ctrl+V.
    async fn paste(&self, mime: &str) -> Vec<u8> {
        let read = self
            .session
            .call::<_, _, OwnedFd>("SelectionRead", &(mime,))
            .await;
        let Ok(fd) = read else { return Vec::new() };
        let mut from = pipe::Receiver::from_owned_fd(fd.into()).expect("a pipe");
        let mut data = Vec::new();
        tokio::time::timeout(ARRIVES, from.read_to_end(&mut data))
            .await
            .expect("the paste never ended")
            .expect("paste");
        data
    }

    async fn wait_paste(&self, mime: &str, expected: &[u8]) {
        let start = Instant::now();
        loop {
            let got = self.paste(mime).await;
            if got == expected {
                return;
            }
            assert!(
                start.elapsed() < ARRIVES,
                "{mime}: pasted {} bytes instead of {}",
                got.len(),
                expected.len()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Runs `test` with the shipping backend and another application. Every test
/// shares one runtime and one portal: the portal client library keeps a
/// single connection per process.
fn with_gnome<F: Future<Output = ()>>(test: impl FnOnce(PortalClipboard, App) -> F) {
    if std::env::var_os("LAN_MOUSE_TEST_PROBE").is_none() {
        eprintln!("skipped: run through scripts/gnome-headless.sh --test");
        return;
    }
    let _ = env_logger::builder().is_test(true).try_init();
    static PORTAL_STATE: OnceLock<Portal> = OnceLock::new();
    let portal = || PORTAL_STATE.get_or_init(Portal::default).clone();
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    static BUS: OnceLock<Connection> = OnceLock::new();
    let runtime = RUNTIME.get_or_init(|| Runtime::new().expect("runtime"));
    // a failing test drops its D-Bus objects outside of `block_on`
    let _context = runtime.enter();
    tokio::task::LocalSet::new().block_on(runtime, async {
        if BUS.get().is_none() {
            let bus = zbus::connection::Builder::session()
                .expect("session bus")
                .serve_at(PORTAL_PATH, RemoteDesktopPortal(portal()))
                .expect("serve")
                .serve_at(PORTAL_PATH, ClipboardPortal(portal()))
                .expect("serve")
                .name(PORTAL)
                .expect("name")
                .build()
                .await
                .expect("stand in for the portal");
            let _ = BUS.set(bus);
        }
        // left by a test that failed
        portal().stop_sessions().await;
        let app = App::start(BUS.get().expect("set above")).await;
        let clipboard = PortalClipboard::new().await.expect("portal clipboard");
        // its signal subscriptions are made in the background
        tokio::time::sleep(Duration::from_millis(300)).await;
        test(clipboard, app).await;
        portal().stop_sessions().await;
    });
}

fn snapshot(items: &[(Format, &[u8])]) -> ClipboardSnapshot {
    ClipboardSnapshot::from_items(items.iter().map(|(f, d)| (*f, d.to_vec())))
}

async fn next(clipboard: &mut PortalClipboard, what: &str) -> ClipboardSnapshot {
    tokio::time::timeout(ARRIVES, clipboard.changed())
        .await
        .unwrap_or_else(|_| panic!("{what}: the copy never arrived"))
        .expect("backend")
        .expect("backend is running")
}

/// Text that cannot survive a truncated, reordered or repeated chunk.
fn long_text(bytes: usize) -> Vec<u8> {
    (0..)
        .flat_map(|n: u32| format!("{n} linha\n").into_bytes())
        .take(bytes)
        .collect()
}

#[test]
fn every_format_copied_in_gnome_arrives() {
    with_gnome(|mut clipboard, app| async move {
        for (mime, format, data) in [
            (TEXT, Format::Text, "olá, 世界 🎉".as_bytes()),
            ("text/html", Format::Html, HTML),
            ("image/png", Format::Png, PNG),
        ] {
            app.copy(&[(mime, data)]).await;
            let got = next(&mut clipboard, mime).await;
            assert_eq!(got.get(format), Some(data), "{mime}");
            assert_eq!(clipboard.read().await.expect("read"), got);
        }
        // a browser offers several at once
        app.copy(&[(TEXT, b"ola"), ("text/html", HTML), ("image/png", PNG)])
            .await;
        let got = next(&mut clipboard, "all at once").await;
        assert_eq!(got.get(Format::Text), Some(&b"ola"[..]));
        assert_eq!(got.get(Format::Html), Some(HTML));
        assert_eq!(got.get(Format::Png), Some(PNG));
    });
}

#[test]
fn what_the_peer_sent_pastes_in_gnome_in_every_format() {
    with_gnome(|mut clipboard, app| async move {
        let text = "olá 🎉".as_bytes();
        clipboard
            .write(&snapshot(&[
                (Format::Text, text),
                (Format::Html, HTML),
                (Format::Png, PNG),
            ]))
            .await
            .expect("write");
        app.wait_paste(TEXT, text).await;
        app.wait_paste("text/plain", text).await;
        app.wait_paste("text/html", HTML).await;
        app.wait_paste("image/png", PNG).await;
    });
}

/// The peer's text is here, the user copies something else and then that
/// same text again: both copies are theirs and both have to reach the peer.
#[test]
fn copying_in_gnome_after_a_paste_from_the_peer_is_noticed() {
    with_gnome(|mut clipboard, app| async move {
        clipboard
            .write(&snapshot(&[(Format::Text, b"from the peer")]))
            .await
            .expect("write");
        app.wait_paste(TEXT, b"from the peer").await;
        for text in ["something else", "from the peer"] {
            app.copy(&[(TEXT, text.as_bytes())]).await;
            let got = next(&mut clipboard, text).await;
            assert_eq!(got.get(Format::Text), Some(text.as_bytes()));
        }
        // and the peer can take the clipboard back
        clipboard
            .write(&snapshot(&[(Format::Text, b"the peer again")]))
            .await
            .expect("write");
        app.wait_paste(TEXT, b"the peer again").await;
    });
}

#[test]
fn a_large_copy_crosses_gnome_whole_both_ways() {
    with_gnome(|mut clipboard, app| async move {
        // around one pipe buffer, and many of them
        for size in [64 * 1024, 64 * 1024 + 1, 5 * 1024 * 1024] {
            let text = long_text(size);
            app.copy(&[(TEXT, &text)]).await;
            let got = next(&mut clipboard, &format!("{size} bytes")).await;
            let got = got.get(Format::Text).expect("text");
            assert!(
                got == text,
                "copied {size} bytes, {} arrived ({} of them right)",
                got.len(),
                got.iter().zip(&text).take_while(|(a, b)| a == b).count()
            );

            let text = long_text(size + 1000);
            clipboard
                .write(&snapshot(&[(Format::Text, &text)]))
                .await
                .expect("write");
            app.wait_paste(TEXT, &text).await;
        }
    });
}

/// A password manager marks its copies; those never leave this PC, and the
/// next normal copy does.
#[test]
fn a_password_copied_in_gnome_is_never_shared() {
    with_gnome(|mut clipboard, app| async move {
        app.copy(&[(TEXT, b"hunter2"), ("x-kde-passwordManagerHint", b"secret")])
            .await;
        if let Ok(change) = tokio::time::timeout(QUIET, clipboard.changed()).await {
            let formats = change
                .expect("backend")
                .map(|s| s.formats().collect::<Vec<_>>());
            panic!("the password was read: {formats:?}");
        }
        // what a peer that connects now is offered
        let current = clipboard.read().await.expect("read");
        assert_eq!(current.get(Format::Text), None, "the password was offered");
        app.copy(&[(TEXT, b"not secret")]).await;
        let got = next(&mut clipboard, "after the password").await;
        assert_eq!(got.get(Format::Text), Some(&b"not secret"[..]));
    });
}

/// The same for a password that was already there when the service started.
#[test]
fn a_password_copied_before_the_start_is_never_shared() {
    with_gnome(|clipboard, app| async move {
        drop(clipboard);
        app.copy(&[(TEXT, b"hunter2"), ("x-kde-passwordManagerHint", b"secret")])
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let mut clipboard = PortalClipboard::new().await.expect("portal clipboard");
        for _ in 0..2 {
            let current = clipboard.read().await.expect("read");
            assert_eq!(current.get(Format::Text), None, "the password was offered");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    });
}

/// An application that pastes something large and reads it slowly does not
/// stop the service, which moves the mouse from the same thread.
#[test]
fn a_slow_paste_of_something_large_does_not_stop_the_service() {
    with_gnome(|mut clipboard, app| async move {
        let text = long_text(3 * 1024 * 1024);
        clipboard
            .write(&snapshot(&[(Format::Text, &text)]))
            .await
            .expect("write");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let fd: OwnedFd = app
            .session
            .call("SelectionRead", &(TEXT,))
            .await
            .expect("start to paste");
        // the application reads nothing yet
        let mut longest = Duration::ZERO;
        for _ in 0..50 {
            let tick = Instant::now();
            tokio::time::sleep(Duration::from_millis(10)).await;
            longest = longest.max(tick.elapsed());
        }
        assert!(
            longest < Duration::from_millis(300),
            "stopped for {longest:?}"
        );
        let mut from = pipe::Receiver::from_owned_fd(fd.into()).expect("a pipe");
        let mut got = Vec::new();
        from.read_to_end(&mut got).await.expect("paste");
        assert!(got == text, "pasted {} of {}", got.len(), text.len());
    });
}

/// Files copied in the file manager are known by their paths, and files that
/// came from the peer paste in it.
#[test]
fn copied_files_travel_as_paths_in_gnome() {
    with_gnome(|mut clipboard, app| async move {
        let here = [std::path::PathBuf::from("/tmp/uma foto ç.png")];
        let item = input_clipboard::files::local_item(&here);
        app.copy(&[("text/uri-list", &input_clipboard::files::uri_list(&here))])
            .await;
        let got = next(&mut clipboard, "files").await;
        assert_eq!(got.get(Format::Files), Some(&item[..]));

        let there = [std::path::PathBuf::from("/tmp/recebido/a b.txt")];
        let item = input_clipboard::files::local_item(&there);
        clipboard
            .write(&snapshot(&[(Format::Files, &item)]))
            .await
            .expect("write");
        app.wait_paste("text/uri-list", &input_clipboard::files::uri_list(&there))
            .await;
        app.wait_paste(
            "x-special/gnome-copied-files",
            &input_clipboard::files::gnome_copied(&there),
        )
        .await;
    });
}

/// An application that offers a copy and then never delivers it does not
/// stop the next one.
#[test]
fn an_application_that_never_delivers_does_not_block_the_clipboard() {
    with_gnome(|mut clipboard, app| async move {
        let stuck = App::start(app.session.connection()).await;
        let mimes = [TEXT.to_string()];
        set_selection(&stuck.session, &mimes).await.expect("offer");
        tokio::time::sleep(Duration::from_millis(300)).await;
        app.copy(&[(TEXT, b"works")]).await;
        let got = next(&mut clipboard, "after the stuck application").await;
        assert_eq!(got.get(Format::Text), Some(&b"works"[..]));
    });
}
