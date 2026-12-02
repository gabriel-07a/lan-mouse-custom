use ashpd::{
    desktop::{
        PersistMode, Session,
        input_capture::{
            Activated, ActivatedBarrier, Barrier, BarrierID, Capabilities, CreateSession2Options,
            CreateSessionOptions, InputCapture, Region, ReleaseOptions, StartOptions, Zones,
        },
    },
    enumflags2::BitFlags,
};
use async_trait::async_trait;
use futures::{FutureExt, StreamExt};
use reis::{
    ei::{self, handshake::ContextType},
    event::{Connection, DeviceCapability, EiEvent},
    tokio::EiConvertEventStream,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    env, fs, io,
    num::NonZeroU32,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    sync::{
        Notify,
        mpsc::{self, Receiver, Sender},
    },
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use futures_core::Stream;

use input_event::Event;

use crate::CaptureEvent;

use super::{
    Capture as LanMouseInputCapture, Position,
    error::{CaptureError, LibeiCaptureCreationError},
};

/// How long to collect client registrations before creating a session.
const CLIENT_SET_SETTLE: Duration = Duration::from_millis(300);

/// Name of the InputCapture restore token file.
///
/// The token is the user's persisted consent. The portal invalidates it after
/// every successful `Start` and returns a replacement, so it is rewritten on
/// each start.
const CAPTURE_TOKEN_FILE: &str = "input-capture.token";

/// Capabilities requested from the input capture portal.
fn requested_capabilities() -> BitFlags<Capabilities> {
    Capabilities::Keyboard | Capabilities::Pointer | Capabilities::Touchscreen
}

/// Directory holding portal tokens: `$XDG_STATE_HOME/lan-mouse`, falling back
/// to `~/.local/state/lan-mouse`.
///
/// State, not cache: cache directories are routinely purged by cleanup tools
/// and losing the token makes the compositor ask for permission again.
fn token_dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))?;
    Some(base.join("lan-mouse"))
}

/// Token location used by builds that stored consent in the cache directory.
fn legacy_token_dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(base.join("lan-mouse"))
}

fn read_token_file(path: &Path) -> Option<String> {
    let token = fs::read_to_string(path).ok()?;
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// Read the saved consent token, migrating a token left in the legacy cache
/// directory so an already-granted consent survives the move.
fn read_token_from(state_dir: Option<&Path>, legacy_dir: Option<&Path>) -> Option<String> {
    let state_dir = state_dir?;
    let path = state_dir.join(CAPTURE_TOKEN_FILE);
    if let Some(token) = read_token_file(&path) {
        return Some(token);
    }
    let legacy_path = legacy_dir?.join(CAPTURE_TOKEN_FILE);
    let token = read_token_file(&legacy_path)?;
    log::info!(
        "migrating input capture restore token from {} to {}",
        legacy_path.display(),
        path.display()
    );
    if let Err(e) = write_token_to(state_dir, CAPTURE_TOKEN_FILE, &token) {
        log::warn!("could not migrate the input capture restore token: {e}");
    } else if let Err(e) = fs::remove_file(&legacy_path) {
        // Do not keep a world-readable copy of a bearer capability around.
        log::debug!("could not remove the legacy restore token: {e}");
    }
    Some(token)
}

fn read_token() -> Option<String> {
    read_token_from(token_dir().as_deref(), legacy_token_dir().as_deref())
}

/// Save the consent token atomically with owner-only permissions.
///
/// Tokens are bearer capabilities: whoever can read one can restore the
/// portal session without a permission dialog, hence 0600 for the file and
/// 0700 for the directory.
fn write_token(token: &str) -> io::Result<()> {
    let dir = token_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither XDG_STATE_HOME nor HOME is set",
        )
    })?;
    write_token_to(&dir, CAPTURE_TOKEN_FILE, token)
}

fn write_token_to(dir: &Path, name: &str, token: &str) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;

    let path = dir.join(name);
    // Write next to the destination and rename: a crash mid-write must not
    // leave a truncated token that would then be sent back to the portal.
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    // The mode above only applies when the file is created; tighten an
    // existing file as well.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// events that necessitate restarting the capture session
#[derive(Clone, Copy, Debug)]
enum LibeiNotifyEvent {
    Create(Position),
    Destroy(Position),
}

thread_local! {
    /// Return coordinate supplied by the peer for the next release.
    static RETURN_TARGET: RefCell<Option<(Position, f32)>> = const { RefCell::new(None) };
}

pub struct LibeiInputCapture {
    // The portal handle is owned by the capture task (shared as an `Arc`), so
    // the backend itself does not need to keep a raw pointer to it alive.
    capture_task: JoinHandle<Result<(), CaptureError>>,
    event_rx: Receiver<(Position, CaptureEvent)>,
    notify_capture: Sender<LibeiNotifyEvent>,
    notify_release: Arc<Notify>,
    cancellation_token: CancellationToken,
    terminated: bool,
    /// the capture task already reported its final state; polling a finished
    /// JoinHandle again would panic
    finished: bool,
    /// for asking the cursor extension which buttons are held
    session_bus: Option<ashpd::zbus::Connection>,
}

/// Mouse buttons held right now, from the Lan Mouse cursor extension: the
/// capture portal does not tell. `None` when the extension does not answer
/// (not installed, an older version, not GNOME), within a short timeout.
async fn held_buttons_from_extension(bus: &ashpd::zbus::Connection) -> Option<Vec<u32>> {
    let call = bus.call_method(
        Some("org.gnome.Shell"),
        "/dev/lanmouse/Cursor",
        Some("dev.lanmouse.Cursor"),
        "ButtonsHeld",
        &(),
    );
    let reply = tokio::time::timeout(Duration::from_millis(50), call)
        .await
        .ok()?
        .ok()?;
    let mask: u32 = reply.body().deserialize().ok()?;
    Some(buttons_in_clutter_mask(mask))
}

/// Linux `BTN_*` codes of the buttons set in a Clutter modifier mask
/// (`CLUTTER_BUTTON1_MASK` .. `CLUTTER_BUTTON5_MASK` are bits 8..12; 1 is
/// left, 2 middle, 3 right; 4/5 are the wheel and not held buttons).
fn buttons_in_clutter_mask(mask: u32) -> Vec<u32> {
    use input_event::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
    [
        (1 << 8, BTN_LEFT),
        (1 << 9, BTN_MIDDLE),
        (1 << 10, BTN_RIGHT),
    ]
    .into_iter()
    .filter(|(bit, _)| mask & bit != 0)
    .map(|(_, button)| button)
    .collect()
}

/// returns (start pos, end pos), inclusive
fn pos_to_barrier(r: &Region, pos: Position) -> (i32, i32, i32, i32) {
    barrier_position(
        r.x_offset(),
        r.y_offset(),
        r.width() as i32,
        r.height() as i32,
        pos,
    )
}

/// Pure geometry of a barrier for a region. Split from [`pos_to_barrier`] so
/// the exact 1-pixel activation boundary can be tested without a portal.
fn barrier_position(x: i32, y: i32, w: i32, h: i32, pos: Position) -> (i32, i32, i32, i32) {
    match pos {
        Position::Left => (x, y, x, y + h - 1),
        Position::Right => (x + w, y, x + w, y + h - 1),
        Position::Top => (x, y, x + w - 1, y),
        Position::Bottom => (x, y + h, x + w - 1, y + h),
    }
}

/// Ashpd does not expose fields
#[derive(Clone, Copy, Debug)]
struct ICBarrier {
    barrier_id: BarrierID,
    position: (i32, i32, i32, i32),
}

impl ICBarrier {
    fn new(barrier_id: BarrierID, position: (i32, i32, i32, i32)) -> Self {
        Self {
            barrier_id,
            position,
        }
    }
}

impl From<ICBarrier> for Barrier {
    fn from(barrier: ICBarrier) -> Self {
        Barrier::new(barrier.barrier_id, barrier.position)
    }
}

fn select_barriers(
    zones: &Zones,
    clients: &[Position],
    next_barrier_id: &mut NonZeroU32,
) -> (Vec<ICBarrier>, HashMap<BarrierID, Position>) {
    let mut pos_for_barrier = HashMap::new();
    let mut barriers: Vec<ICBarrier> = vec![];

    for pos in clients {
        let mut client_barriers = zones
            .regions()
            .iter()
            .map(|r| {
                let id = *next_barrier_id;
                *next_barrier_id = next_barrier_id
                    .checked_add(1)
                    .expect("barrier id out of range");
                let position = pos_to_barrier(r, *pos);
                pos_for_barrier.insert(id, *pos);
                ICBarrier::new(id, position)
            })
            .collect();
        barriers.append(&mut client_barriers);
    }
    (barriers, pos_for_barrier)
}

async fn update_barriers(
    input_capture: &InputCapture,
    session: &Session<InputCapture>,
    active_clients: &[Position],
    next_barrier_id: &mut NonZeroU32,
) -> Result<(Vec<ICBarrier>, HashMap<BarrierID, Position>), ashpd::Error> {
    let zones = input_capture
        .zones(session, Default::default())
        .await?
        .response()?;
    log::debug!("zones: {zones:?}");
    crate::publish_displays(zones.regions().iter().map(|r| crate::DisplayRect {
        x: r.x_offset(),
        y: r.y_offset(),
        width: r.width(),
        height: r.height(),
    }));

    let (barriers, id_map) = select_barriers(&zones, active_clients, next_barrier_id);
    log::debug!("barriers: {barriers:?}");
    log::debug!("client for barrier id: {id_map:?}");

    let ashpd_barriers: Vec<Barrier> = barriers.iter().copied().map(|b| b.into()).collect();
    let response = input_capture
        .set_pointer_barriers(
            session,
            &ashpd_barriers,
            zones.zone_set(),
            Default::default(),
        )
        .await?;
    let response = response.response()?;
    log::debug!("{response:?}");
    Ok((barriers, id_map))
}

/// Create (and, on portal v2, start) an input capture session.
///
/// The version 2 flow (`CreateSession2` + `Start`) is preferred because only
/// that flow carries `persist_mode`/`restore_token`: the token persists the
/// user's consent across session restarts instead of prompting again. Portals
/// that only implement version 1 (e.g. the GNOME backend as of GNOME 50)
/// reject the v2 calls with `RequiresVersion`; the legacy `CreateSession` is
/// started implicitly and cannot persist anything.
async fn create_session(
    input_capture: &InputCapture,
) -> std::result::Result<(Session<InputCapture>, BitFlags<Capabilities>), ashpd::Error> {
    log::debug!("creating input capture session");
    match input_capture
        .create_session2(CreateSession2Options::default())
        .await
    {
        Ok(session) => {
            let restore_token = read_token();
            log::debug!(
                "starting input capture session (restore token {})",
                if restore_token.is_some() {
                    "present"
                } else {
                    "missing"
                }
            );
            let options = StartOptions::default()
                .set_capabilities(requested_capabilities())
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(restore_token);
            let response = input_capture
                .start(&session, None, options)
                .await?
                .response()?;
            // The token is single-use: the portal invalidated the one that was
            // just used and returned a replacement, which has to be saved
            // again or the next start prompts.
            if let Some(token) = response.restore_token() {
                if let Err(e) = write_token(token) {
                    log::warn!("could not save the input capture restore token: {e}");
                }
            }
            Ok((session, response.capabilities()))
        }
        Err(ashpd::Error::RequiresVersion(required, current)) => {
            // The compositor implements the original InputCapture interface,
            // which has no way to remember consent: expect a dialog whenever
            // a capture session is created.
            log::debug!(
                "input capture portal v{current} < v{required}: restore tokens are \
                 unsupported, the compositor will ask for permission again whenever \
                 a capture session is created"
            );
            input_capture
                .create_session(
                    None,
                    CreateSessionOptions::default().set_capabilities(requested_capabilities()),
                )
                .await
        }
        Err(e) => Err(e),
    }
}

/// How long the shutdown path waits for one portal session call.
///
/// A hung portal must never delay the daemon past the launcher's shutdown
/// grace: the SIGKILL fallback skips the whole teardown, which is exactly what
/// can leave the compositor holding the pointer at the barrier after the app
/// is gone. Both calls are local D-Bus round-trips and return in milliseconds
/// on a healthy portal.
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_millis(750);

/// Whether a portal teardown error only means that the session object is
/// already gone.
///
/// The compositor/portal is allowed to destroy an input-capture session first
/// (desktop logout, compositor restart, or a session whose EIS client already
/// disconnected); `Disable`/`Close` then fail with "Object does not exist".
/// That is a successful cleanup from our point of view, not a failure worth a
/// warning.
fn portal_session_already_gone(error: &str) -> bool {
    let message = error.to_ascii_lowercase();
    message.contains("object does not exist")
        || message.contains("unknownsession")
        || message.contains("unknown session")
        || message.contains("no such session")
}

/// Best-effort, time-bounded teardown of the portal session.
///
/// Bounding both calls keeps a hung portal from delaying shutdown until the
/// launcher's SIGKILL fallback, and a session that the portal already destroyed
/// is handled gracefully instead of masking the cleanup with a warning.
async fn close_capture_session(input_capture: &InputCapture, session: &Session<InputCapture>) {
    match timeout(
        SESSION_CLOSE_TIMEOUT,
        input_capture.disable(session, Default::default()),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) if portal_session_already_gone(&error.to_string()) => {
            log::debug!("input capture session was already disabled: {error}");
        }
        Ok(Err(error)) => log::warn!("input_capture.disable(&session) {error}"),
        Err(_) => log::warn!("input_capture.disable(&session) timed out; closing anyway"),
    }
    match timeout(SESSION_CLOSE_TIMEOUT, session.close()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) if portal_session_already_gone(&error.to_string()) => {
            log::debug!("input capture session was already closed: {error}");
        }
        Ok(Err(error)) => log::warn!("session.close(): {error}"),
        Err(_) => log::warn!("session.close() timed out; continuing shutdown"),
    }
}

async fn connect_to_eis(
    input_capture: &InputCapture,
    session: &Session<InputCapture>,
) -> Result<(ei::Context, Connection, EiConvertEventStream), CaptureError> {
    log::debug!("connect_to_eis");
    let fd = input_capture
        .connect_to_eis(session, Default::default())
        .await?;

    // create unix stream from fd
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;

    // create ei context
    let context = ei::Context::new(stream)?;
    let (conn, event_stream) = context
        .handshake_tokio("de.feschber.LanMouse", ContextType::Receiver)
        .await?;

    Ok((context, conn, event_stream))
}

impl LibeiInputCapture {
    pub async fn new() -> std::result::Result<Self, LibeiCaptureCreationError> {
        let input_capture = Arc::new(InputCapture::new().await?);

        // No session is created here on purpose: creating one makes the
        // compositor show its input-capture permission dialog. Portals that
        // cannot persist consent (InputCapture v1, e.g. GNOME) would then ask
        // on every lan-mouse start, even when no client is configured for
        // outgoing input. `do_capture` creates the session lazily once a
        // capture is actually requested.

        // One slot made the reader task suspend on every single event; a
        // small queue lets it batch while still bounding memory.
        let (event_tx, event_rx) = mpsc::channel(256);
        let (notify_capture, notify_rx) = mpsc::channel(1);
        let notify_release = Arc::new(Notify::new());

        let cancellation_token = CancellationToken::new();

        let capture = do_capture(
            Arc::clone(&input_capture),
            notify_rx,
            notify_release.clone(),
            event_tx,
            cancellation_token.clone(),
        );
        let capture_task = tokio::task::spawn_local(capture);

        let producer = Self {
            event_rx,
            capture_task,
            notify_capture,
            notify_release,
            cancellation_token,
            terminated: false,
            finished: false,
            // Open the bus now: connecting on the first crossing put the
            // connection setup in front of that crossing's `Enter`.
            session_bus: ashpd::zbus::Connection::session().await.ok(),
        };

        Ok(producer)
    }
}

async fn do_capture(
    input_capture: Arc<InputCapture>,
    mut capture_event: Receiver<LibeiNotifyEvent>,
    notify_release: Arc<Notify>,
    event_tx: Sender<(Position, CaptureEvent)>,
    cancellation_token: CancellationToken,
) -> Result<(), CaptureError> {
    let input_capture: &InputCapture = &input_capture;
    let mut active_clients: Vec<Position> = vec![];
    let mut next_barrier_id = NonZeroU32::new(1).expect("id must be non-zero");

    // Portal calls can block indefinitely (a permission dialog the user never
    // answers). Shutdown must not wait for them, so the signal subscription and
    // every portal call below observe the token.
    let mut zones_changed = tokio::select! {
        zones = input_capture.receive_zones_changed() => zones?,
        _ = cancellation_token.cancelled() => return Ok(()),
    };

    let mut session_attempts = 0u32;
    loop {
        // Defer session creation until a client can actually capture: a machine
        // that only receives input never triggers the permission dialog.
        while active_clients.is_empty() {
            tokio::select! {
                _ = cancellation_token.cancelled() => return Ok(()),
                event = capture_event.recv() => match event {
                    Some(event) => apply_client_event(&mut active_clients, event),
                    None => return Ok(()),
                },
            }
        }
        // The service registers its clients one by one; collect them before
        // choosing the barrier set, so a start with two clients does not
        // create a session for the first and ask again for the second.
        let settle = tokio::time::sleep(CLIENT_SET_SETTLE);
        tokio::pin!(settle);
        loop {
            tokio::select! {
                _ = cancellation_token.cancelled() => return Ok(()),
                _ = &mut settle => break,
                event = capture_event.recv() => match event {
                    Some(event) => apply_client_event(&mut active_clients, event),
                    None => return Ok(()),
                },
            }
        }
        if active_clients.is_empty() {
            continue;
        }

        // ONE portal session for the whole run. Portals without persisted
        // consent (InputCapture v1, e.g. GNOME) present a permission dialog for
        // every CreateSession, so the session must survive capture->release
        // cycles and barrier updates instead of being recreated per hand-off.
        let mut session = tokio::select! {
            session = create_session(input_capture) => session?.0,
            _ = cancellation_token.cancelled() => {
                log::debug!("cancelled while creating the capture session");
                return Ok(());
            }
        };
        log::info!("input capture session ready; it is reused until shutdown");

        let result = do_capture_session(CaptureSessionCtx {
            input_capture,
            session: &mut session,
            event_tx: &event_tx,
            active_clients: &mut active_clients,
            next_barrier_id: &mut next_barrier_id,
            notify_release: &notify_release,
            zones_changed: &mut zones_changed,
            capture_event: &mut capture_event,
            cancellation_token: &cancellation_token,
        })
        .await;

        // Tear down only when this session cannot be used anymore: every client
        // was removed, shutdown was requested, or a portal/EIS error surfaced.
        log::debug!("closing input capture session");
        close_capture_session(input_capture, &session).await;
        match result {
            Ok(SessionEnd::Shutdown) => return Ok(()),
            Ok(SessionEnd::Rebuild) => session_attempts = 0,
            Err(e) => {
                if cancellation_token.is_cancelled() {
                    return Ok(());
                }
                session_attempts = session_attempts.saturating_add(1);
                if session_attempts >= 3 {
                    // A persistently failing portal is surfaced to the service
                    // so it can report the backend as unavailable instead of
                    // retrying forever.
                    return Err(e);
                }
                // Fall back to the previous behaviour: recreate the session.
                // Portals that cannot persist consent will ask again, but a
                // transient portal/EIS failure must not disable capture for the
                // rest of the session.
                log::warn!(
                    "input capture session failed ({e}); recreating it (attempt {session_attempts}/3)"
                );
                tokio::time::sleep(Duration::from_millis(300)).await;
                // Re-read the client set: the session may have failed after the
                // clients changed.
                while active_clients.is_empty() {
                    tokio::select! {
                        _ = cancellation_token.cancelled() => return Ok(()),
                        event = capture_event.recv() => match event {
                            Some(event) => apply_client_event(&mut active_clients, event),
                            None => return Ok(()),
                        },
                    }
                }
            }
        }
        // Session ended without shutdown: try again with a new session.
    }
}

/// Apply one client-set change sent by the capture front-end.
fn apply_client_event(active_clients: &mut Vec<Position>, event: LibeiNotifyEvent) {
    match event {
        LibeiNotifyEvent::Create(pos) => {
            if !active_clients.contains(&pos) {
                active_clients.push(pos);
            }
        }
        LibeiNotifyEvent::Destroy(pos) => active_clients.retain(|&p| p != pos),
    }
}

/// Everything the per-session capture loop needs. Grouped so the function
/// signature stays readable (and clippy-clean).
struct CaptureSessionCtx<'a, S> {
    input_capture: &'a InputCapture,
    session: &'a mut Session<InputCapture>,
    event_tx: &'a Sender<(Position, CaptureEvent)>,
    active_clients: &'a mut Vec<Position>,
    next_barrier_id: &'a mut NonZeroU32,
    notify_release: &'a Notify,
    zones_changed: &'a mut S,
    capture_event: &'a mut Receiver<LibeiNotifyEvent>,
    cancellation_token: &'a CancellationToken,
}

/// Why a capture session ended without an error.
#[derive(Debug, PartialEq, Eq)]
enum SessionEnd {
    /// shutdown was requested
    Shutdown,
    /// the portal refused to change the barriers of this session; a new
    /// session gets the current ones
    Rebuild,
}

/// The edges to install barriers for: the configured ones, in a fixed order.
fn barrier_positions(active_clients: &[Position]) -> Vec<Position> {
    [
        Position::Left,
        Position::Right,
        Position::Top,
        Position::Bottom,
    ]
    .into_iter()
    .filter(|pos| active_clients.contains(pos))
    .collect()
}

/// The barriers installed on a session.
struct Barriers {
    /// the edges they cover
    positions: Vec<Position>,
    barriers: Vec<ICBarrier>,
    ids: HashMap<BarrierID, Position>,
}

impl Barriers {
    /// Install barriers for the configured edges on the current monitors.
    ///
    /// GNOME refuses barrier changes on an enabled session ("Session already
    /// enabled") but accepts them after `Disable`, and a disabled session can
    /// be enabled again (checked against Mutter 50.1's InputCapture API), so
    /// the layout changes without a new session and its consent dialog.
    async fn replace(
        &mut self,
        input_capture: &InputCapture,
        session: &Session<InputCapture>,
        active_clients: &[Position],
        next_barrier_id: &mut NonZeroU32,
    ) -> Result<(), ashpd::Error> {
        let positions = barrier_positions(active_clients);
        log::info!("capture edges: {:?} -> {positions:?}", self.positions);
        // a session without barriers is already disabled (see below)
        if !self.positions.is_empty() {
            input_capture.disable(session, Default::default()).await?;
        }
        if positions.is_empty() {
            // No client left: a disabled session has no barrier at all (the
            // dock and hot corners work), and it is enabled again with the
            // next client - no new session, no consent dialog. Whether the
            // portal accepts an enabled session without barriers is not
            // something to find out here.
            *self = Self {
                positions,
                barriers: Vec::new(),
                ids: HashMap::new(),
            };
            return Ok(());
        }
        let (barriers, ids) =
            update_barriers(input_capture, session, &positions, next_barrier_id).await?;
        input_capture.enable(session, Default::default()).await?;
        *self = Self {
            positions,
            barriers,
            ids,
        };
        Ok(())
    }
}

async fn do_capture_session<S>(ctx: CaptureSessionCtx<'_, S>) -> Result<SessionEnd, CaptureError>
where
    S: futures::Stream + Unpin,
{
    let CaptureSessionCtx {
        input_capture,
        session,
        event_tx,
        active_clients,
        next_barrier_id,
        notify_release,
        zones_changed,
        capture_event,
        cancellation_token,
    } = ctx;
    // The EIS connection persists across Enable()/Disable() cycles and across
    // activations; it is set up once per portal session (portal docs).
    let (context, _conn, mut ei_event_stream) = connect_to_eis(input_capture, session).await?;
    // Barriers only on the edges a client is configured for. A barrier on an
    // unused edge is not harmless: it catches the pointer before the
    // compositor's own edge barriers, so pushing into that edge never builds
    // pressure (the auto-hidden Ubuntu Dock at the bottom, hot corners) - with
    // the local mouse and with a peer driving this screen alike.
    //
    // When the configured edges or the monitors change, the barriers are
    // swapped in place (`Barriers::replace`); a new session, which asks for
    // consent again on portals that cannot persist it (GNOME), is only the
    // fallback when the portal refuses that.
    let positions = barrier_positions(active_clients);
    let (barriers, ids) =
        update_barriers(input_capture, session, &positions, next_barrier_id).await?;
    let mut installed = Barriers {
        positions,
        barriers,
        ids,
    };
    log::debug!("enabling session");
    input_capture.enable(session, Default::default()).await?;
    let mut activated = input_capture.receive_activated().await?;
    let current_pos = Rc::new(Cell::new(None));
    // the edges or monitors changed while the pointer was captured: swap the
    // barriers once it is released
    let mut barriers_stale = false;

    loop {
        tokio::select! {
            _ = cancellation_token.cancelled() => {
                // A barrier may have activated the session (and the compositor
                // may be holding the pointer) at the exact moment shutdown
                // landed. The activation is then still queued on the EIS
                // stream; returning without handing it back would leave the
                // pointer latched at the edge after the portal session closes
                // - the reported "cursor pinned at the top" after closing Lan
                // Mouse. Release every queued activation before tearing down.
                release_queued_activations(
                    input_capture,
                    session,
                    &mut activated,
                    &installed.barriers,
                    &installed.ids,
                )
                .await;
                return Ok(SessionEnd::Shutdown);
            }
            _ = notify_release.notified() => {
                // Not capturing right now; nothing to hand back, and a target
                // left for this release must not affect the next activation.
                let _ = RETURN_TARGET.with(|target| target.borrow_mut().take());
                log::debug!("release requested while no capture is active");
            }
            _ = zones_changed.next() => {
                // Monitors added, removed or rearranged: the barriers must
                // follow the new edges.
                log::debug!("zones changed; replacing the barriers");
                if let Err(e) = installed
                    .replace(input_capture, session, active_clients, next_barrier_id)
                    .await
                {
                    log::warn!("could not move the capture barriers to the new monitors ({e}); starting a new capture session");
                    return Ok(SessionEnd::Rebuild);
                }
            }
            event = capture_event.recv() => match event {
                Some(event) => {
                    apply_client_event(active_clients, event);
                    // Not capturing here (the capture loop below has its own
                    // arm): swap the barriers now if the edges changed.
                    if installed.positions != barrier_positions(active_clients) {
                        if let Err(e) = installed
                            .replace(input_capture, session, active_clients, next_barrier_id)
                            .await
                        {
                            log::warn!("could not change the capture barriers ({e}); starting a new capture session (the desktop may ask for permission again)");
                            return Ok(SessionEnd::Rebuild);
                        }
                    }
                }
                None => return Ok(SessionEnd::Shutdown),
            },
            activated_event = activated.next() => {
                let Some(activated_event) = activated_event else {
                    return Err(CaptureError::EndOfStream);
                };
                log::debug!("activated: {activated_event:?}");
                if active_clients.is_empty() {
                    // Stale barrier (all clients were disabled): give the
                    // compositor its capture back immediately and keep waiting.
                    log::debug!("activation without an enabled client; releasing");
                    release_capture(
                        input_capture,
                        session,
                        activated_event,
                        Position::Left,
                        None,
                        &installed.barriers,
                        &installed.ids,
                    )
                    .await?;
                    continue;
                }

                // The cursor position is optional in the protocol (KDE does not
                // report barrier ids, some compositors do not report the
                // position). An activation that cannot be mapped is dropped
                // instead of panicking inside the capture task.
                let Some(pos) = activation_position(&activated_event, &installed.barriers, &installed.ids)
                else {
                    continue;
                };
                // An edge keeps its barrier after its client went away (the
                // set is fixed per session); only the edges that belong to an
                // enabled client may capture. Release immediately for a
                // position that is not configured, keeping the cursor on this
                // screen.
                if !active_clients.contains(&pos) {
                    log::debug!("activation on unconfigured edge {pos:?}; releasing");
                    release_capture(
                        input_capture,
                        session,
                        activated_event,
                        pos,
                        None,
                        &installed.barriers,
                        &installed.ids,
                    )
                    .await?;
                    continue;
                }
                current_pos.replace(Some(pos));
                // Carry the exact crossing coordinate along the edge when the
                // portal reports it, so the peer can continue the pointer from
                // the same relative position.
                let begin = activated_event
                    .cursor_position()
                    .and_then(|point| {
                        barrier_edge_fraction(&installed.barriers, &installed.ids, pos, point)
                    })
                    .map(CaptureEvent::BeginAt)
                    .unwrap_or(CaptureEvent::Begin);
                // A release asked for before this activation belongs to the
                // previous one: drop its stored permit so it cannot end this
                // capture. Releases from here on are kept (`notify_one`).
                let _ = notify_release.notified().now_or_never();
                if event_tx.send((pos, begin)).await.is_err() {
                    return Err(CaptureError::EndOfStream);
                }

                // Feed EIS input to the service until this activation is released.
                let mut release_now = false;
                loop {
                    tokio::select! {
                        _ = notify_release.notified() => {
                            log::debug!("release session requested");
                            release_now = true;
                        }
                        _ = cancellation_token.cancelled() => {
                            release_now = true;
                        }
                        _ = zones_changed.next() => {
                            // replaced once this capture is released
                            barriers_stale = true;
                        }
                        event = capture_event.recv() => match event {
                            Some(event) => {
                                apply_client_event(active_clients, event);
                                if active_clients.is_empty()
                                    || !active_clients.contains(&pos)
                                {
                                    release_now = true;
                                }
                                if installed.positions != barrier_positions(active_clients) {
                                    barriers_stale = true;
                                }
                            }
                            None => release_now = true,
                        },
                        ei = ei_event_stream.next() => match ei {
                            Some(Ok(ei_event)) => {
                                log::trace!("from ei: {ei_event:?}");
                                handle_ei_event(
                                    ei_event,
                                    current_pos.get(),
                                    &context,
                                    event_tx,
                                )
                                .await?;
                            }
                            Some(Err(e)) => return Err(e.into()),
                            None => return Err(CaptureError::EndOfStream),
                        },
                    }
                    if release_now {
                        break;
                    }
                }

                let target = RETURN_TARGET.with(|target| target.borrow_mut().take());
                release_capture(
                    input_capture,
                    session,
                    activated_event,
                    pos,
                    target,
                    &installed.barriers,
                    &installed.ids,
                )
                .await?;
                // No client is being driven anymore: input events that arrive
                // before the next activation must not be forwarded with the
                // previous client's position.
                current_pos.replace(None);
                if cancellation_token.is_cancelled() {
                    return Ok(SessionEnd::Shutdown);
                }
                if std::mem::take(&mut barriers_stale) {
                    if let Err(e) = installed
                        .replace(input_capture, session, active_clients, next_barrier_id)
                        .await
                    {
                        log::warn!("could not change the capture barriers ({e}); starting a new capture session (the desktop may ask for permission again)");
                        return Ok(SessionEnd::Rebuild);
                    }
                }
            }
        }
    }
}

/// Resolve the local edge a barrier activation belongs to.
///
/// The barrier id is authoritative when the portal reported one we know; some
/// compositors (KDE) do not report barrier ids and others report an
/// `UnknownBarrier`, so fall back to the cursor position. `None` means the
/// activation cannot be attributed to an edge and can only be dropped — a
/// malformed/optional field must never take the capture task (and with it the
/// whole service) down.
fn activation_position(
    activated_event: &Activated,
    barriers: &[ICBarrier],
    pos_for_barrier_id: &HashMap<BarrierID, Position>,
) -> Option<Position> {
    let barrier_id = match activated_event.barrier_id() {
        Some(ActivatedBarrier::Barrier(id)) => Some(id),
        Some(ActivatedBarrier::UnknownBarrier) | None => None,
    };
    if let Some(barrier_id) = barrier_id {
        if let Some(pos) = pos_for_barrier_id.get(&barrier_id) {
            return Some(*pos);
        }
        log::warn!("INVALID BARRIER ID: Id {barrier_id} does not exist!");
    }
    let Some(cursor_position) = activated_event.cursor_position() else {
        log::warn!("ignoring activation without a barrier id or cursor position");
        return None;
    };
    let Some(id) = find_corresponding_client(barriers, cursor_position) else {
        log::warn!("activation does not match any registered barrier");
        return None;
    };
    match pos_for_barrier_id.get(&id) {
        Some(pos) => Some(*pos),
        None => {
            log::warn!("barrier {id} has no registered client");
            None
        }
    }
}

/// Upper bound on activations drained during shutdown: the compositor can only
/// have a handful queued, and the cap keeps a misbehaving portal from delaying
/// the exit indefinitely.
const MAX_SHUTDOWN_ACTIVATION_RELEASES: usize = 4;

/// Give back every activation the compositor already queued when shutdown was
/// requested.
///
/// An unreleased activation keeps the pointer grabbed by the compositor; when
/// the process closes the portal session right after, the pointer can stay
/// latched at the barrier (the reported "cursor pinned at the top after
/// closing the app"). Only already-queued events are drained (never blocks) and
/// failures are logged at debug level because the session is going away
/// anyway.
async fn release_queued_activations<S>(
    input_capture: &InputCapture,
    session: &Session<InputCapture>,
    activated: &mut S,
    barriers: &[ICBarrier],
    pos_for_barrier_id: &HashMap<BarrierID, Position>,
) where
    S: futures::Stream<Item = Activated> + Unpin,
{
    for _ in 0..MAX_SHUTDOWN_ACTIVATION_RELEASES {
        let Some(event) = activated.next().now_or_never().flatten() else {
            return;
        };
        let Some(pos) = activation_position(&event, barriers, pos_for_barrier_id) else {
            continue;
        };
        log::debug!("releasing queued capture activation on {pos:?} during shutdown");
        if let Err(error) = release_capture(
            input_capture,
            session,
            event,
            pos,
            None,
            barriers,
            pos_for_barrier_id,
        )
        .await
        {
            log::debug!("could not release a queued activation during shutdown: {error}");
        }
    }
}

/// Cursor position that hands a released barrier back to the compositor.
///
/// Releasing exactly on the barrier would activate the capture again
/// immediately (the old release/re-grab loop at the shared edge), so offset one
/// pixel into the screen the activation belongs to. `None` when the compositor
/// reported a non-finite position (optional, potentially corrupted field): the
/// portal then releases at the current position instead.
fn release_cursor_position(pos: Position, x: f32, y: f32) -> Option<(f64, f64)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let (dx, dy) = match pos {
        Position::Left => (1.0, 0.0),
        Position::Right => (-1.0, 0.0),
        Position::Top => (0.0, 1.0),
        Position::Bottom => (0.0, -1.0),
    };
    Some((f64::from(x) + dx, f64::from(y) + dy))
}

async fn release_capture(
    input_capture: &InputCapture,
    session: &Session<InputCapture>,
    activated: Activated,
    current_pos: Position,
    return_target: Option<(Position, f32)>,
    barriers: &[ICBarrier],
    pos_for_barrier_id: &HashMap<BarrierID, Position>,
) -> Result<(), CaptureError> {
    if let Some(activation_id) = activated.activation_id() {
        log::debug!("releasing input capture {activation_id}");
    }
    let mut release_options =
        ReleaseOptions::default().set_activation_id(activated.activation_id());
    // The cursor position is optional in the protocol. Without it the portal
    // releases the capture at the current position (the cursor may re-enter
    // once, which the next activation/release cycle handles) instead of
    // aborting the capture task with a panic.
    if let Some((target_pos, along)) = return_target {
        if let Some((x, y)) =
            point_for_edge_fraction(barriers, pos_for_barrier_id, target_pos, along)
        {
            log::debug!("returning cursor to ({x}, {y}) on {target_pos:?} (along {along:.3})");
            release_options = release_options.set_cursor_position(Some((x, y)));
        }
    } else {
        match activated.cursor_position() {
            Some((x, y)) => {
                log::debug!("client entered @ ({x}, {y})");
                // Offset the cursor one pixel into the screen so the release
                // does not immediately re-activate the barrier ("release 1px
                // to the right of the entered zone").
                let position = release_cursor_position(current_pos, x, y);
                if position.is_none() {
                    log::warn!(
                        "compositor reported a non-finite cursor position; releasing at the current position"
                    );
                }
                release_options = release_options.set_cursor_position(position);
            }
            None => {
                log::warn!("compositor did not report a cursor position for the capture release")
            }
        }
    }
    input_capture.release(session, release_options).await?;
    Ok(())
}

/// Map a normalised return coordinate back to a point on the outer edge.
/// Barriers are per-region edge segments; use their bounding span along the
/// requested edge.
fn point_for_edge_fraction(
    barriers: &[ICBarrier],
    pos_for_barrier_id: &HashMap<BarrierID, Position>,
    pos: Position,
    along: f32,
) -> Option<(f64, f64)> {
    let mut points = barriers
        .iter()
        .filter(|barrier| pos_for_barrier_id.get(&barrier.barrier_id) == Some(&pos));
    let first = points.next()?;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (
        first.position.0,
        first.position.1,
        first.position.2,
        first.position.3,
    );
    for barrier in points {
        min_x = min_x.min(barrier.position.0);
        min_y = min_y.min(barrier.position.1);
        max_x = max_x.max(barrier.position.2);
        max_y = max_y.max(barrier.position.3);
    }
    let along = f64::from(along.clamp(0.0, 1.0));
    Some(match pos {
        Position::Left | Position::Right => {
            // Barriers sit just outside the region (right/bottom include the
            // edge coordinate); keep the restored cursor on the last pixel
            // that is actually inside the layout.
            let x = if pos == Position::Left {
                min_x
            } else {
                max_x.saturating_sub(1)
            };
            let y0 = f64::from(min_y);
            let y1 = f64::from(max_y);
            (f64::from(x), y0 + along * (y1 - y0))
        }
        Position::Top | Position::Bottom => {
            let y = if pos == Position::Top {
                min_y
            } else {
                max_y.saturating_sub(1)
            };
            let x0 = f64::from(min_x);
            let x1 = f64::from(max_x);
            (x0 + along * (x1 - x0), f64::from(y))
        }
    })
}

/// Normalised position of `point` along the layout edge `pos`, using the
/// barrier segments installed for that edge as the layout span.
///
/// Multiple monitors on the same edge are ordered along it; a point in a gap
/// snaps to `0..=1`. Returns `None` when the edge has no usable span.
fn barrier_edge_fraction(
    barriers: &[ICBarrier],
    pos_for_barrier_id: &HashMap<BarrierID, Position>,
    pos: Position,
    point: (f32, f32),
) -> Option<f32> {
    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for barrier in barriers {
        if pos_for_barrier_id.get(&barrier.barrier_id) != Some(&pos) {
            continue;
        }
        let (x1, y1, x2, y2) = barrier.position;
        let (lo, hi) = match pos {
            Position::Left | Position::Right => (y1 as f32, y2 as f32),
            Position::Top | Position::Bottom => (x1 as f32, x2 as f32),
        };
        min = min.min(lo);
        max = max.max(hi);
    }
    if max <= min {
        return None;
    }
    let value = match pos {
        Position::Left | Position::Right => point.1,
        Position::Top | Position::Bottom => point.0,
    };
    Some(((value - min) / (max - min)).clamp(0.0, 1.0))
}

fn find_corresponding_client(barriers: &[ICBarrier], pos: (f32, f32)) -> Option<BarrierID> {
    barriers
        .iter()
        .copied()
        .min_by_key(|b| {
            let (x1, y1, x2, y2) = b.position;
            let (x1, y1, x2, y2) = (x1 as f32, y1 as f32, x2 as f32, y2 as f32);
            distance_to_line(((x1, y1), (x2, y2)), pos) as i32
        })
        .map(|b| b.barrier_id)
}

fn distance_to_line(line: ((f32, f32), (f32, f32)), p: (f32, f32)) -> f32 {
    let ((x1, y1), (x2, y2)) = line;
    let (x0, y0) = p;
    /*
     * we use the fact that for the triangle spanned by the line and p,
     * the height of the triangle is the desired distance and can be calculated by
     * h = 2A / b with b being the line_length and
     */
    let double_triangle_area = ((y2 - y1) * x0 - (x2 - x1) * y0 + x2 * y1 - y2 * x1).abs();
    let line_length = ((y2 - y1).powf(2.0) + (x2 - x1).powf(2.0)).sqrt();
    if line_length == 0.0 {
        // Degenerate barrier (a portal is free to report empty regions): fall
        // back to the distance from the point instead of dividing by zero.
        return ((x0 - x1).powf(2.0) + (y0 - y1).powf(2.0)).sqrt();
    }
    let distance = double_triangle_area / line_length;
    log::debug!("distance to line({line:?}, {p:?}) = {distance}");
    distance
}

async fn handle_ei_event(
    ei_event: EiEvent,
    current_client: Option<Position>,
    context: &ei::Context,
    event_tx: &Sender<(Position, CaptureEvent)>,
) -> Result<(), CaptureError> {
    let all_capabilities = DeviceCapability::Pointer
        | DeviceCapability::PointerAbsolute
        | DeviceCapability::Keyboard
        | DeviceCapability::Touch
        | DeviceCapability::Scroll
        | DeviceCapability::Button;
    match ei_event {
        EiEvent::SeatAdded(s) => {
            s.seat.bind_capabilities(all_capabilities);
            context.flush().map_err(|e| io::Error::new(e.kind(), e))?;
        }
        EiEvent::SeatRemoved(_) | EiEvent::DeviceRemoved(_) => {
            // The portal session and the EIS connection are kept for the whole
            // run: restarting them would make portals without persisted consent
            // ask the user again. Device churn is handled by the EIS protocol.
            log::debug!("ignoring device/seat change: {ei_event:?}");
        }
        EiEvent::DevicePaused(_) | EiEvent::DeviceResumed(_) => {}
        EiEvent::DeviceStartEmulating(_) => log::debug!("START EMULATING"),
        EiEvent::DeviceStopEmulating(_) => log::debug!("STOP EMULATING"),
        EiEvent::Disconnected(d) => {
            return Err(CaptureError::Disconnected(format!("{:?}", d.reason)));
        }
        _ => {
            if let Some(pos) = current_client {
                for event in Event::from_ei_event(ei_event) {
                    if event_tx
                        .send((pos, CaptureEvent::Input(event)))
                        .await
                        .is_err()
                    {
                        // the consumer is gone (capture being torn down)
                        return Err(CaptureError::EndOfStream);
                    }
                }
            }
        }
    }
    Ok(())
}

#[async_trait]
impl LanMouseInputCapture for LibeiInputCapture {
    async fn held_buttons(&mut self) -> Option<Vec<u32>> {
        if self.session_bus.is_none() {
            self.session_bus = ashpd::zbus::Connection::session().await.ok();
        }
        held_buttons_from_extension(self.session_bus.as_ref()?).await
    }

    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        let _ = self
            .notify_capture
            .send(LibeiNotifyEvent::Create(pos))
            .await;
        Ok(())
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        let _ = self
            .notify_capture
            .send(LibeiNotifyEvent::Destroy(pos))
            .await;
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        // `notify_one` keeps a permit when the capture loop is busy in an
        // await (e.g. a full event channel) instead of losing the release
        // and leaving the pointer grabbed.
        self.notify_release.notify_one();
        Ok(())
    }

    async fn release_at(&mut self, pos: Position, along: f32) -> Result<(), CaptureError> {
        RETURN_TARGET.with(|target| *target.borrow_mut() = Some((pos, along)));
        self.notify_release.notify_one();
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        self.cancellation_token.cancel();
        log::debug!("waiting for capture to terminate...");
        // Never propagate a panic out of the task: `terminate` runs on error
        // and shutdown paths, where unwinding would abort the process (the
        // release profile uses panic = "abort") while the capture is dropped.
        let res = if self.capture_task.is_finished() {
            Ok(())
        } else {
            match (&mut self.capture_task).await {
                Ok(res) => res,
                Err(e) => Err(CaptureError::Io(io::Error::other(format!(
                    "libei capture task failed: {e}"
                )))),
            }
        };
        self.terminated = true;
        log::debug!("done!");
        res
    }
}

impl Drop for LibeiInputCapture {
    fn drop(&mut self) {
        if !self.terminated {
            // This is a bug in the owner (terminate() must be awaited), but
            // panicking in Drop turns it into a process abort, including
            // during unwinding. Cancel and abort the task instead; the task
            // owns its own Rc of the portal handle, so it cannot dangle.
            log::error!(
                "LibeiInputCapture dropped without being terminated; aborting the capture task"
            );
            self.cancellation_token.cancel();
            self.capture_task.abort();
        }
    }
}

impl Stream for LibeiInputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Option<Self::Item>> {
        if self.finished {
            return Poll::Ready(None);
        }
        let polled = match self.capture_task.poll_unpin(cx) {
            Poll::Ready(Ok(Ok(()))) => Poll::Ready(None),
            Poll::Ready(Ok(Err(e))) => Poll::Ready(Some(Err(e))),
            // A panic inside the task is reported as an error instead of
            // panicking the whole process from the stream poll.
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(CaptureError::Io(io::Error::other(
                format!("libei capture task failed: {e}"),
            ))))),
            Poll::Pending => return self.event_rx.poll_recv(cx).map(|e| e.map(Result::Ok)),
        };
        self.finished = true;
        polled
    }
}

#[cfg(test)]
mod token_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "lan-mouse-capture-token-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn tokens_are_written_atomically_with_owner_only_permissions() {
        let dir = scratch_dir("write");
        write_token_to(&dir, CAPTURE_TOKEN_FILE, "token-value").unwrap();

        let path = dir.join(CAPTURE_TOKEN_FILE);
        assert_eq!(read_token_file(&path).as_deref(), Some("token-value"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        // The temporary file is renamed, not left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_tokens_are_treated_as_missing() {
        let dir = scratch_dir("empty");
        write_token_to(&dir, CAPTURE_TOKEN_FILE, " \n\t").unwrap();
        assert_eq!(read_token_file(&dir.join(CAPTURE_TOKEN_FILE)), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn closest_barrier_wins_over_the_others() {
        let barrier = |id, position| ICBarrier::new(BarrierID::new(id).expect("id"), position);
        let barriers = [
            barrier(1, (0, 0, 0, 100)),     // left edge
            barrier(2, (100, 0, 100, 100)), // right edge
            barrier(3, (0, 0, 100, 0)),     // top edge
        ];

        assert_eq!(
            find_corresponding_client(&barriers, (-5.0, 50.0)),
            Some(BarrierID::new(1).expect("id"))
        );
        assert_eq!(
            find_corresponding_client(&barriers, (105.0, 50.0)),
            Some(BarrierID::new(2).expect("id"))
        );
        assert_eq!(
            find_corresponding_client(&barriers, (50.0, -5.0)),
            Some(BarrierID::new(3).expect("id"))
        );
    }

    #[test]
    fn barrier_selection_without_barriers_is_none() {
        assert_eq!(find_corresponding_client(&[], (3.0, 4.0)), None);
    }

    #[test]
    fn degenerate_barrier_does_not_divide_by_zero() {
        let distance = distance_to_line(((5.0, 5.0), (5.0, 5.0)), (5.0, 5.0));
        assert_eq!(distance, 0.0);
        let distance = distance_to_line(((5.0, 5.0), (5.0, 5.0)), (8.0, 9.0));
        assert_eq!(distance, 5.0);
    }

    #[test]
    fn legacy_cache_token_is_migrated_once() {
        let state = scratch_dir("state");
        let legacy = scratch_dir("legacy");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join(CAPTURE_TOKEN_FILE), "legacy-token").unwrap();

        assert_eq!(
            read_token_from(Some(&state), Some(&legacy)).as_deref(),
            Some("legacy-token")
        );
        assert_eq!(
            read_token_file(&state.join(CAPTURE_TOKEN_FILE)).as_deref(),
            Some("legacy-token")
        );
        // The legacy copy is removed once migration succeeded.
        assert!(!legacy.join(CAPTURE_TOKEN_FILE).exists());

        // The migrated (state) token wins over a stale legacy one.
        fs::write(state.join(CAPTURE_TOKEN_FILE), "current-token").unwrap();
        fs::write(legacy.join(CAPTURE_TOKEN_FILE), "legacy-token").unwrap();
        assert_eq!(
            read_token_from(Some(&state), Some(&legacy)).as_deref(),
            Some("current-token")
        );

        fs::remove_dir_all(&state).unwrap();
        fs::remove_dir_all(&legacy).unwrap();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn held_buttons_are_read_from_the_clutter_mask() {
        use input_event::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
        assert!(buttons_in_clutter_mask(0).is_empty());
        // shift (bit 0) and a wheel bit (11) are not held buttons
        assert!(buttons_in_clutter_mask(1 | 1 << 11).is_empty());
        assert_eq!(buttons_in_clutter_mask(1 << 8), vec![BTN_LEFT]);
        assert_eq!(
            buttons_in_clutter_mask(1 << 8 | 1 << 9 | 1 << 10),
            vec![BTN_LEFT, BTN_MIDDLE, BTN_RIGHT]
        );
    }

    use super::*;

    #[test]
    fn client_events_update_the_capture_set_without_duplicates() {
        let mut clients = Vec::new();
        apply_client_event(&mut clients, LibeiNotifyEvent::Create(Position::Left));
        apply_client_event(&mut clients, LibeiNotifyEvent::Create(Position::Right));
        apply_client_event(&mut clients, LibeiNotifyEvent::Create(Position::Left));
        assert_eq!(clients, vec![Position::Left, Position::Right]);

        apply_client_event(&mut clients, LibeiNotifyEvent::Destroy(Position::Left));
        assert_eq!(clients, vec![Position::Right]);
        apply_client_event(&mut clients, LibeiNotifyEvent::Destroy(Position::Left));
        assert_eq!(clients, vec![Position::Right]);
        apply_client_event(&mut clients, LibeiNotifyEvent::Destroy(Position::Right));
        assert!(clients.is_empty());
    }
}

#[cfg(test)]
mod portal_barrier_geometry_tests {
    use super::*;

    #[test]
    fn pointer_barriers_sit_exactly_at_the_screen_edge() {
        assert_eq!(
            barrier_position(0, 0, 1920, 1080, Position::Left),
            (0, 0, 0, 1079)
        );
        assert_eq!(
            barrier_position(0, 0, 1920, 1080, Position::Right),
            (1920, 0, 1920, 1079),
            "one pixel past the region; no dead zone before activation"
        );
        assert_eq!(
            barrier_position(0, 0, 1920, 1080, Position::Top),
            (0, 0, 1919, 0)
        );
        assert_eq!(
            barrier_position(0, 0, 1920, 1080, Position::Bottom),
            (0, 1080, 1919, 1080)
        );
    }
}

#[cfg(test)]
mod libei_return_coordinate_tests {
    use super::*;
    use std::num::NonZeroU32;

    #[test]
    fn return_point_uses_the_edge_span() {
        let barriers = [
            ICBarrier::new(NonZeroU32::new(1).expect("id"), (0, 0, 0, 1079)),
            ICBarrier::new(NonZeroU32::new(2).expect("id"), (1920, 0, 1920, 1079)),
        ];
        let mut mapping = HashMap::new();
        mapping.insert(NonZeroU32::new(1).expect("id"), Position::Left);
        mapping.insert(NonZeroU32::new(2).expect("id"), Position::Right);
        assert_eq!(
            point_for_edge_fraction(&barriers, &mapping, Position::Left, 0.0),
            Some((0.0, 0.0))
        );
        assert_eq!(
            point_for_edge_fraction(&barriers, &mapping, Position::Right, 0.5),
            Some((1919.0, 539.5))
        );
        assert_eq!(
            point_for_edge_fraction(&barriers, &mapping, Position::Right, 1.0),
            Some((1919.0, 1079.0))
        );
    }
}

#[cfg(test)]
mod barrier_edge_fraction_tests {
    use super::*;
    use std::num::NonZeroU32;

    fn barrier(id: u32, position: (i32, i32, i32, i32)) -> ICBarrier {
        ICBarrier::new(NonZeroU32::new(id).expect("non-zero id"), position)
    }

    fn mapping(edges: &[(u32, Position)]) -> HashMap<BarrierID, Position> {
        edges
            .iter()
            .map(|(id, pos)| (NonZeroU32::new(*id).expect("id"), *pos))
            .collect()
    }

    #[test]
    fn left_and_right_edges_use_the_vertical_span() {
        let barriers = [barrier(1, (0, 0, 0, 999)), barrier(2, (0, 1000, 0, 1999))];
        let edges = mapping(&[(1, Position::Left), (2, Position::Left)]);
        let fraction = barrier_edge_fraction(&barriers, &edges, Position::Left, (0.0, 1500.0))
            .expect("left fraction");
        assert!((fraction - 1500.0 / 1999.0).abs() < 1e-6);

        let right = [barrier(3, (1920, 0, 1920, 1079))];
        let edges = mapping(&[(3, Position::Right)]);
        let fraction = barrier_edge_fraction(&right, &edges, Position::Right, (1920.0, 540.0))
            .expect("right fraction");
        assert!((fraction - 540.0 / 1079.0).abs() < 1e-6);
    }

    #[test]
    fn top_edge_uses_the_horizontal_span_across_monitors() {
        let barriers = [barrier(1, (0, 0, 1919, 0)), barrier(2, (1920, 0, 3839, 0))];
        let edges = mapping(&[(1, Position::Top), (2, Position::Top)]);
        let fraction = barrier_edge_fraction(&barriers, &edges, Position::Top, (2880.0, 0.0))
            .expect("top fraction");
        assert!((fraction - 2880.0 / 3839.0).abs() < 1e-6);
    }

    #[test]
    fn fractions_are_clamped_and_missing_edges_are_none() {
        let barriers = [barrier(1, (0, 0, 0, 999))];
        let edges = mapping(&[(1, Position::Left)]);
        assert_eq!(
            barrier_edge_fraction(&barriers, &edges, Position::Left, (0.0, -10.0)),
            Some(0.0)
        );
        assert_eq!(
            barrier_edge_fraction(&barriers, &edges, Position::Left, (0.0, 5000.0)),
            Some(1.0)
        );
        assert_eq!(
            barrier_edge_fraction(&barriers, &edges, Position::Right, (0.0, 500.0)),
            None
        );
        assert_eq!(
            barrier_edge_fraction(&[], &HashMap::new(), Position::Left, (0.0, 0.0)),
            None
        );
    }
}

#[cfg(test)]
mod shutdown_cleanup_tests {
    use super::*;

    /// The reported shutdown failure was a portal session that the compositor
    /// had already destroyed ("Object does not exist at path ..."). Tearing it
    /// down again must be treated as success (debug log), not as a warning
    /// that masks the actual cleanup.
    #[test]
    fn a_session_the_portal_already_destroyed_is_treated_as_closed() {
        let reported = "Portal request failed: org.freedesktop.zbus.Error: \
                        Object does not exist at path \u{201c}/org/freedesktop/portal/\
                        desktop/session/1_175/ashpd_FdZFDtozBz\u{201d}";
        assert!(portal_session_already_gone(reported));
        assert!(portal_session_already_gone(
            "org.freedesktop.portal.Error.UnknownSession"
        ));
        assert!(portal_session_already_gone("no such session"));
        // Genuine failures must still be surfaced.
        assert!(!portal_session_already_gone(
            "Portal request failed: timeout"
        ));
        assert!(!portal_session_already_gone("Access denied"));
    }

    /// Shutdown must stay inside the launcher's grace (`src/main.rs` SIGKILLs a
    /// daemon that overstays it): a skipped teardown is exactly what can leave
    /// the compositor pointer latched at the barrier.
    #[test]
    fn session_teardown_is_bounded_below_the_launcher_grace() {
        assert!(SESSION_CLOSE_TIMEOUT > Duration::ZERO);
        // disable + close together must fit comfortably in the 3 s grace.
        assert!(SESSION_CLOSE_TIMEOUT * 2 < Duration::from_secs(3));
    }

    /// Releasing exactly on the barrier re-triggers the capture (release/
    /// re-grab loop at the edge), so the cursor goes one pixel into the screen
    /// the activation belongs to.
    #[test]
    fn the_release_position_moves_one_pixel_into_the_screen() {
        assert_eq!(
            release_cursor_position(Position::Left, 0.0, 500.0),
            Some((1.0, 500.0))
        );
        assert_eq!(
            release_cursor_position(Position::Right, 1919.0, 500.0),
            Some((1918.0, 500.0))
        );
        assert_eq!(
            release_cursor_position(Position::Top, 800.0, 0.0),
            Some((800.0, 1.0))
        );
        assert_eq!(
            release_cursor_position(Position::Bottom, 800.0, 1079.0),
            Some((800.0, 1078.0))
        );
    }

    /// The portal cursor position is an optional field: a corrupted value must
    /// fall back to releasing at the current position, never move the pointer
    /// to a non-finite coordinate.
    #[test]
    fn a_non_finite_cursor_position_is_not_used_for_the_release() {
        assert_eq!(release_cursor_position(Position::Top, f32::NAN, 0.0), None);
        assert_eq!(
            release_cursor_position(Position::Top, 0.0, f32::INFINITY),
            None
        );
        assert_eq!(
            release_cursor_position(Position::Left, f32::NEG_INFINITY, 4.0),
            None
        );
    }

    /// The queued-activation drain runs on the shutdown path: it must cover a
    /// normal barrier set (at most one activation per edge) but stay bounded so
    /// a misbehaving portal cannot delay the exit.
    #[test]
    fn the_queued_activation_drain_is_bounded() {
        // At most one activation per screen edge can be queued, so the drain
        // must cover a normal barrier set while staying small enough that a
        // misbehaving portal cannot delay shutdown.
        const {
            assert!(MAX_SHUTDOWN_ACTIVATION_RELEASES >= 4);
            assert!(MAX_SHUTDOWN_ACTIVATION_RELEASES <= 16);
        }
    }
}

#[cfg(test)]
mod barrier_set_tests {
    use super::*;

    /// Regression: barriers on all four edges caught the pointer at the
    /// bottom before the Ubuntu Dock's pressure barrier, so with a peer only
    /// on the left/right the dock stopped opening once capture had started.
    #[test]
    fn only_configured_edges_get_a_barrier() {
        assert_eq!(barrier_positions(&[Position::Right]), vec![Position::Right]);
        assert_eq!(
            barrier_positions(&[Position::Right, Position::Left]),
            vec![Position::Left, Position::Right],
            "fixed order, no duplicates"
        );
        assert!(!barrier_positions(&[Position::Left, Position::Right]).contains(&Position::Bottom));
    }

    /// The installed set is compared with this to decide whether to swap the
    /// barriers: a client moved or removed changes it, a reconnect on the
    /// same edge does not.
    #[test]
    fn the_barrier_set_follows_the_configured_edges() {
        let installed = barrier_positions(&[Position::Left, Position::Right]);
        assert_eq!(
            barrier_positions(&[Position::Right, Position::Left]),
            installed
        );
        assert_ne!(
            barrier_positions(&[Position::Right]),
            installed,
            "a client removed"
        );
        assert_ne!(
            barrier_positions(&[Position::Right, Position::Top]),
            installed,
            "a client moved to the top"
        );
        assert!(barrier_positions(&[]).is_empty());
    }
}
