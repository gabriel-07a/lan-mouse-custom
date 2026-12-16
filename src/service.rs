use crate::cursor_hide::CursorHide;
use crate::{
    audit::{AuditLog, AuditRecord},
    capture::{Capture, CaptureFactory, CaptureType, ICaptureEvent},
    client::ClientManager,
    config::{Config, ConfigClient},
    connect::LanMouseConnection,
    crypto,
    devices::{Device, DeviceSource, DeviceStore, PolicyBundle},
    discovery,
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent, EmulationFactory},
    listen::{LanMouseListener, ListenerCreationError, PairingWindow},
    service_core::{
        BidirectionalAction, ConnectionAttemptNotifier, bidirectional_action,
        duplicate_reverse_clients, return_targets,
    },
};
use futures::StreamExt;
use lan_mouse_ipc::{
    AddressRuleView, AsyncFrontendListener, ClientConfig, ClientHandle, ClientState,
    ClipboardStatus, DeviceView, Diagnostics, DirectionPolicy, DiscoveredDevice, FrontendEvent,
    FrontendRequest, HistoryEntry, IpcError, IpcListenerCreationError, PendingView, Position,
    Status,
};
use lan_mouse_proto::{CAPABILITIES, PROTO_VERSION, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender};
use log;
use std::{
    cell::Cell,
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::{process::Command, signal, sync::Notify, task::spawn_local};
use tokio_util::sync::CancellationToken;

/// Background network discovery results.
#[derive(Debug)]
enum DiscoveryEvent {
    Scan(Vec<DiscoveredDevice>),
    Probe {
        ip: IpAddr,
        lan_mouse: bool,
    },
    /// the pairing window closed
    Pairing(bool),
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

/// Overrides that let a service run inside a test process next to another
/// one (desk simulator). `Default` is the production behaviour.
#[derive(Default)]
pub(crate) struct ServiceOptions {
    /// frontend IPC socket instead of the per-user default (Unix only)
    pub(crate) ipc_socket: Option<PathBuf>,
    /// audit log instead of the per-user default
    pub(crate) audit_path: Option<PathBuf>,
    /// no UDP discovery beacon (it announces on the real LAN) and no GNOME
    /// cursor-hide state file (it would hide the developer's real cursor)
    pub(crate) isolated: bool,
    /// capture backend replacing the configured one
    pub(crate) capture_backend: Option<CaptureFactory>,
    /// emulation backend replacing the configured one
    pub(crate) emulation_backend: Option<EmulationFactory>,
    /// clipboard backend replacing the OS one (portal/Wayland/X11/Windows)
    pub(crate) clipboard_backend: Option<crate::clipboard::ClipboardFactory>,
    /// where received copied files are extracted (default: the user cache)
    pub(crate) clipboard_received_dir: Option<std::path::PathBuf>,
    /// answer discovery probes even when `isolated` (never announces)
    pub(crate) discovery_beacon: bool,
    /// keyboard lock state source replacing the OS one
    pub(crate) lock_reader: Option<LockReader>,
    /// system sleep notices replacing the OS watcher (logind on Linux)
    pub(crate) sleep_events: Option<crate::sleep_watch::SleepEvents>,
}

/// Reads this machine's keyboard lock state (see [`crate::lock_sync`]).
pub(crate) type LockReader = Rc<dyn Fn() -> Option<crate::lock_sync::Locks>>;

pub struct Service {
    /// configuration
    config: Config,
    /// input capture
    capture: Capture,
    /// input emulation
    emulation: Emulation,
    /// clipboard synchronization
    clipboard: crate::clipboard::ClipboardTask,
    /// user-controlled clipboard toggle (shared with the clipboard task)
    clipboard_enabled: Rc<Cell<bool>>,
    /// clipboard size limits (shared with the clipboard task)
    clipboard_limits: Rc<Cell<input_clipboard::Limits>>,
    /// latest clipboard status reported by the task
    clipboard_status: ClipboardStatus,
    /// clipboard status updates from the task
    clipboard_status_rx: Receiver<ClipboardStatus>,
    /// clipboard peer disconnects from the emulation task
    clipboard_peer_events: local_channel::mpsc::Sender<std::net::SocketAddr>,
    /// whether the clipboard status channel is still open
    clipboard_status_open: bool,
    /// dns resolver
    resolver: DnsResolver,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// append-only audit log for grants, revokes, pairing and sessions
    audit: AuditLog,
    /// known devices, their policies and pending requests (shared with the listener)
    devices: Arc<RwLock<DeviceStore>>,
    /// authorized public key sha256 fingerprints (derived from `devices`)
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// generation counter for the pairing window; stale timers compare it so
    /// opening the window twice cannot close the new window early
    pairing_generation: Rc<Cell<u64>>,
    /// fingerprints learned from outgoing connections (TOFU), so a change can
    /// be persisted without writing the config on every state update
    learned_fingerprints: HashMap<ClientHandle, String>,
    /// clients the service added on its own for an incoming device. They are
    /// merged into the user-configured client once its certificate fingerprint
    /// is learned, so one logical peer never shows up as two devices.
    auto_reverse_clients: HashSet<ClientHandle>,
    /// clients the service activated on its own because an incoming session
    /// arrived (the peer controls this machine). The frontend hides the
    /// controls that only affect motion sent to the peer (per-client
    /// sensitivity) on such cards: the outgoing link is just the reverse half
    /// of the peer's session, not a link the user asked to drive. An explicit
    /// activation, deactivation or removal drops the entry.
    auto_activated_clients: HashSet<ClientHandle>,
    /// devices authorized with [`FrontendRequest::AuthorizeDevice`] whose
    /// reverse client entry must be created once their address is known
    pending_reverse: HashMap<String, (String, Position)>,
    /// the peer this PC's keyboard and mouse are driving right now
    /// (between `ClientEntered` and `ClientLeft`)
    driving: Option<ClientHandle>,
    /// prompt cooldown per fingerprint (see [`ConnectionAttemptNotifier`])
    connection_attempt_notifier: ConnectionAttemptNotifier,
    /// results of network scans / probes, produced by background tasks
    discovery_rx: Receiver<DiscoveryEvent>,
    discovery_tx: Sender<DiscoveryEvent>,
    /// devices announced by peers between scans
    announced_rx: Receiver<discovery::Announced>,
    announced_tx: Sender<discovery::Announced>,
    /// peers heard on a direct cable, and wired link changes
    wired_rx: Receiver<discovery::WiredEvent>,
    wired_tx: Sender<discovery::WiredEvent>,
    /// interfaces where a known peer was heard, for the NetworkManager
    /// direct-cable helper (Linux)
    #[cfg(target_os = "linux")]
    cable_peer_tx: Option<Sender<String>>,
    /// scope ids of the current wired links
    wired_scopes: std::collections::HashSet<u32>,
    /// last known devices, keyed by address
    discovered: HashMap<IpAddr, DiscoveredDevice>,
    /// cancels the background discovery listener
    discovery_cancel: CancellationToken,
    /// address rules that may connect without a prompt, carrying permissions;
    /// shared with the listener so policy changes apply to new handshakes
    trusted_nets: Arc<RwLock<Vec<crate::trusted::AddressRule>>>,
    /// whether incoming connections are accepted (kiosk mode shares this with
    /// the listener)
    accept_incoming: Arc<RwLock<bool>>,
    /// open pairing window: the first device accepted inside it gets its
    /// configured permissions
    pairing_until: Arc<RwLock<Option<PairingWindow>>>,
    /// fingerprints adopted during the current/previous pairing window, for
    /// the post-pairing review
    pairing_adopted: Vec<String>,
    /// certificate used for explicit Lan Mouse probes
    cert: webrtc_dtls::crypto::Certificate,
    /// (outgoing) client information
    client_manager: ClientManager,
    /// notifications when an outgoing connection changes live state (addr, alive, rtt, hello)
    conn_state_rx: Receiver<ClientHandle>,
    /// current port
    port: u16,
    /// Why the DTLS port is not bound (the listener keeps retrying it); shown
    /// to every frontend until the port is bound.
    port_error: Option<String>,
    /// UDP discovery/announcement port
    discovery_port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// GNOME Wayland cursor-hide heartbeat state file
    cursor_hide: CursorHide,
    /// Caps Lock / Num Lock sync with connected machines
    lock_sync: crate::lock_sync::LockSync,
    /// this desktop's monitors as last reported by the capture backend
    local_displays: Vec<lan_mouse_ipc::DisplayRect>,
    /// bumped whenever [`Self::local_displays`] changes
    display_generation: u8,
    /// monitor layouts being received from peers
    peer_layouts: HashMap<ClientHandle, crate::edge_map::LayoutParts>,
    /// diagnostic logs exchanged with peers
    log_share: crate::log_share::LogShare,
    log_out_tx: Sender<(crate::log_share::Route, Vec<u8>)>,
    log_from_connection: Receiver<(ClientHandle, lan_mouse_proto::clipboard::ClipboardFrame)>,
    log_request_serial: u32,
    /// links up at the last check, for `link.up` / `link.down` records
    logged_links: HashSet<ClientHandle>,
    /// monotonic and wall clock at the last link snapshot: the wall clock
    /// running ahead means the PC was suspended in between
    last_link_log: Option<(Instant, std::time::SystemTime)>,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// the emulation backend ran (or tried to) and stopped
    emulation_stopped: bool,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// Capabilities advertised by incoming peers (from Hello), used to gate
    /// the LeaveAt return-coordinate extension and shared with the clipboard
    /// task so peers that dialed us can receive the current clipboard.
    incoming_peer_caps: Arc<RwLock<HashMap<SocketAddr, u32>>>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    next_trigger_handle: u64,
    /// Return hand-offs whose `Leave` has not been confirmed by the peer yet.
    return_requests: ReturnHandoff,
    /// Monotonic serial for return hand-off requests (non-zero).
    return_serial: u32,
    /// Last permission bits announced by each peer, so identical AuthRequests
    /// do not produce an audit record (or a state broadcast) every ping round.
    peer_permissions_seen: HashMap<String, (u8, u8)>,
    /// A frontend asked the service to shut down (CLI/installer upgrade path).
    /// The run loop breaks and the regular teardown runs once.
    shutdown_requested: bool,
    /// see [`ServiceOptions::isolated`]
    isolated: bool,
    /// see [`ServiceOptions::discovery_beacon`]
    discovery_beacon: bool,
    /// see [`ServiceOptions::lock_reader`]
    lock_reader: Option<LockReader>,
    /// see [`ServiceOptions::sleep_events`]
    sleep_events: Option<crate::sleep_watch::SleepEvents>,
    /// notices a suspend nobody announced, on waking
    wake_detector: crate::sleep_watch::WakeDetector,
    /// clients linked at the last wake check: after an unannounced sleep
    /// their links are already gone, but their redials must be refused
    linked_at_last_check: HashSet<ClientHandle>,
}

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        Self::with_options(config, ServiceOptions::default()).await
    }

    pub(crate) async fn with_options(
        config: Config,
        options: ServiceOptions,
    ) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // The connection log is process-wide: an isolated service (tests)
        // must never write into the user's state directory.
        crate::conn_log::init((!options.isolated).then(crate::conn_log::default_path));
        crate::conn_log::record(
            "service.start",
            serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "commit": String::from_utf8_lossy(&crate::config::local_commit()).trim_matches('\0'),
                "os": std::env::consts::OS,
            }),
        );

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);

        // create frontend communication adapter, exit if already running
        let frontend_listener = match options.ipc_socket {
            #[cfg(unix)]
            Some(path) => AsyncFrontendListener::new_at(path).await?,
            _ => AsyncFrontendListener::new().await?,
        };

        let mut device_store = DeviceStore::default();
        device_store.seed(config.devices(), config.denied_devices());
        let devices = Arc::new(RwLock::new(device_store));
        let authorized_keys = Arc::new(RwLock::new(Self::authorized_map(&devices)));
        let trusted_nets = Arc::new(RwLock::new(config.address_rules()));
        let pairing_until: Arc<RwLock<Option<PairingWindow>>> = Default::default();
        let accept_incoming = Arc::new(RwLock::new(config.accept_incoming()));
        // listener + connection
        let listener = LanMouseListener::new(
            config.port(),
            cert.clone(),
            authorized_keys.clone(),
            trusted_nets.clone(),
            pairing_until.clone(),
            devices.clone(),
            accept_incoming.clone(),
        )
        .await?;
        let port_error = listener.bind_error();
        let mut conn = LanMouseConnection::new(
            cert.clone(),
            client_manager.clone(),
            config.connect_grace_ms(),
        );
        conn.set_device_store(devices.clone());
        let clipboard_sender = conn.sender();
        let log_sender = conn.sender();
        let log_from_connection = conn.take_log_rx().expect("log frame receiver");
        let clipboard_from_connection = conn.take_clipboard_rx();
        let conn_state_rx = conn.take_state_rx().expect("connection state receiver");

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let capture = Capture::with_factory(
            capture_backend,
            options.capture_backend,
            conn,
            config.release_bind(),
            config.motion_batch_ms(),
            config.connect_grace_ms(),
        );
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        let (clipboard_from_listener_tx, clipboard_from_listener_rx) =
            local_channel::mpsc::channel();
        let emulation = Emulation::with_factory(
            emulation_backend,
            options.emulation_backend,
            listener,
            clipboard_from_listener_tx,
            Some(devices.clone()),
            capture.last_injected(),
        );
        emulation.set_absolute_sensitivity(config.absolute_pointer_sensitivity());
        emulation.set_drag_holds(config.drag_across() == lan_mouse_ipc::DragAcross::Hold);
        capture.set_drag_across(config.drag_across());
        input_capture::set_windows_os_acceleration(config.windows_pointer_acceleration());
        crate::latency::set_keep_awake(config.keep_wifi_awake());
        let clipboard_enabled_initial = config.clipboard_enabled();
        let clipboard_enabled = Rc::new(Cell::new(clipboard_enabled_initial));
        let clipboard_limits = Rc::new(Cell::new(config.clipboard_limits()));
        let (clipboard_status_tx, clipboard_status_rx) = local_channel::mpsc::channel();
        let (clipboard_peer_tx, clipboard_peer_rx) = local_channel::mpsc::channel();
        // Populated from each incoming peer's Hello; the clipboard task reads
        // it to register peers that dialed us but have no outgoing link.
        let incoming_peer_caps: Arc<RwLock<HashMap<SocketAddr, u32>>> = Default::default();
        // Log frames go out through their own task: sending is async, the
        // service handlers are not.
        let (log_out_tx, mut log_out_rx) =
            local_channel::mpsc::channel::<(crate::log_share::Route, Vec<u8>)>();
        {
            let replies = emulation.reply_handle();
            tokio::task::spawn_local(async move {
                while let Some((route, bytes)) = log_out_rx.recv().await {
                    match route {
                        crate::log_share::Route::Outgoing(handle) => {
                            if let Err(e) = log_sender.send_raw(handle, &bytes).await {
                                log::debug!("logs: cannot send to client {handle}: {e}");
                            }
                        }
                        crate::log_share::Route::Incoming(addr) => {
                            let _ =
                                replies.send(crate::listen::ListenerCommand::Reply(addr, bytes));
                        }
                    }
                }
            });
        }
        let clipboard = crate::clipboard::ClipboardTask::new(
            client_manager.clone(),
            clipboard_sender,
            emulation.reply_handle(),
            clipboard_from_listener_rx,
            clipboard_from_connection.expect("clipboard receiver"),
            clipboard_peer_rx,
            incoming_peer_caps.clone(),
            clipboard_limits.clone(),
            clipboard_enabled.clone(),
            clipboard_status_tx,
            devices.clone(),
            options.clipboard_backend,
            options.clipboard_received_dir,
        );

        // create dns resolver
        let resolver = DnsResolver::new()?;

        let (discovery_tx, discovery_rx) = local_channel::mpsc::channel();
        let (announced_tx, announced_rx) = local_channel::mpsc::channel();
        let (wired_tx, wired_rx) = local_channel::mpsc::channel();
        let port = config.port();
        let discovery_port = config.discovery_port();
        let lock_sync_mask = config.lock_sync_mask();
        let service = Self {
            config,
            capture,
            clipboard,
            clipboard_enabled,
            clipboard_limits,
            clipboard_status: ClipboardStatus {
                enabled: clipboard_enabled_initial,
                ..Default::default()
            },
            clipboard_status_rx,
            clipboard_peer_events: clipboard_peer_tx,
            clipboard_status_open: true,
            emulation,
            frontend_listener,
            resolver,
            audit: AuditLog::new(options.audit_path.unwrap_or_else(AuditLog::default_path)),
            devices,
            authorized_keys,
            pairing_generation: Default::default(),
            learned_fingerprints: Default::default(),
            auto_reverse_clients: Default::default(),
            auto_activated_clients: Default::default(),
            pending_reverse: Default::default(),
            driving: None,
            connection_attempt_notifier: Default::default(),
            discovery_rx,
            discovery_tx,
            announced_rx,
            announced_tx,
            wired_rx,
            wired_tx,
            #[cfg(target_os = "linux")]
            cable_peer_tx: None,
            wired_scopes: Default::default(),
            discovered: Default::default(),
            discovery_cancel: CancellationToken::new(),
            trusted_nets,
            accept_incoming,
            pairing_until,
            pairing_adopted: Default::default(),
            cert: cert.clone(),
            public_key_fingerprint,
            client_manager,
            conn_state_rx,
            frontend_event_pending: Default::default(),
            port,
            port_error,
            discovery_port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            lock_sync: crate::lock_sync::LockSync::new(lock_sync_mask),
            local_displays: Vec::new(),
            display_generation: 0,
            peer_layouts: HashMap::new(),
            logged_links: HashSet::new(),
            log_share: Default::default(),
            log_out_tx,
            log_from_connection,
            log_request_serial: 0,
            last_link_log: None,
            cursor_hide: if options.isolated {
                CursorHide::with_path(None)
            } else {
                CursorHide::new()
            },
            emulation_status: Default::default(),
            emulation_stopped: false,
            incoming_conn_info: Default::default(),
            incoming_conns: Default::default(),
            incoming_peer_caps,
            next_trigger_handle: 0,
            return_requests: Default::default(),
            return_serial: 0,
            peer_permissions_seen: Default::default(),
            shutdown_requested: false,
            isolated: options.isolated,
            discovery_beacon: options.discovery_beacon,
            lock_reader: options.lock_reader,
            sleep_events: options.sleep_events,
            wake_detector: Default::default(),
            linked_at_last_check: Default::default(),
        };
        Ok(service)
    }

    /// Shared handle to the client table (desk simulator observes link state).
    /// The simulator is Unix-only; Windows test builds do not call it.
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn client_manager(&self) -> ClientManager {
        self.client_manager.clone()
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        crate::net_tuning::init_process();
        let loop_lag = tokio::task::spawn_local(crate::latency::watch_loop_lag());
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        // Answer discovery beacons for the whole session. Active subnet
        // scanning is user-triggered (`ScanNetwork`) so a large/VPN-heavy
        // network does not get probed every time the service starts.
        if !self.isolated || self.discovery_beacon {
            spawn_local(discovery::beacon_task(
                self.port,
                self.discovery_port,
                self.discovery_cancel.clone(),
                self.public_key_fingerprint.clone(),
                self.announced_tx.clone(),
                !self.isolated,
            ));
        }

        // Direct cable support (see `crate::wired`). Production only: it
        // announces on the real network and, on Linux, may bring a cable up
        // through NetworkManager.
        if !self.isolated {
            #[cfg(target_os = "linux")]
            crate::wired::nm_direct::prime();
            spawn_local(discovery::wired_beacon_task(
                self.port,
                self.discovery_port,
                self.discovery_cancel.clone(),
                self.public_key_fingerprint.clone(),
                self.wired_tx.clone(),
            ));
            #[cfg(target_os = "linux")]
            {
                let (tx, rx) = local_channel::mpsc::channel();
                self.cable_peer_tx = Some(tx);
                spawn_local(crate::wired::nm_direct::direct_cable_task(
                    self.discovery_cancel.clone(),
                    rx,
                ));
            }
        }

        // Production only: an isolated (test) service must not react to the
        // developer's laptop sleeping.
        if self.sleep_events.is_none() && !self.isolated {
            self.sleep_events = crate::sleep_watch::watch();
        }

        // Retry unanswered return hand-offs: DTLS application data is not
        // retransmitted, so a single lost `Leave` must not be able to latch the
        // remote-control state forever.
        let mut lock_tick = tokio::time::interval(crate::lock_sync::POLL_INTERVAL);
        lock_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut log_share_tick = tokio::time::interval(Duration::from_millis(20));
        log_share_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut link_log_tick = tokio::time::interval(LINK_LOG_INTERVAL);
        link_log_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut display_tick = tokio::time::interval(DISPLAY_SHARE_INTERVAL);
        display_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut wired_prune_tick = tokio::time::interval(WIRED_PRUNE_INTERVAL);
        wired_prune_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut wake_tick = tokio::time::interval(crate::sleep_watch::WAKE_CHECK_INTERVAL);
        wake_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut cursor_hide_tick = tokio::time::interval(crate::cursor_hide::HEARTBEAT_INTERVAL);
        cursor_hide_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // systemd `stop`, desktop logout and the Windows service wrapper use
        // SIGTERM; without this the process died without releasing keys or
        // tearing the backends down.
        #[cfg(unix)]
        let mut sigterm = {
            use tokio::signal::unix::{SignalKind, signal};
            match signal(SignalKind::terminate()) {
                Ok(signal) => Some(signal),
                Err(e) => {
                    log::warn!("could not install the SIGTERM handler: {e}");
                    None
                }
            }
        };

        loop {
            // Retries of an unconfirmed return hand-off: armed only while a
            // request waits for its confirmation.
            let return_due = self.return_requests.next_due();
            tokio::select! {
                request = self.frontend_listener.next() => {
                    self.handle_frontend_request(request);
                    if self.shutdown_requested {
                        break;
                    }
                }
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event),
                event = self.capture.event() => self.handle_capture_event(event),
                _ = cursor_hide_tick.tick() => self.cursor_hide.tick(),
                _ = lock_tick.tick() => self.poll_locks(),
                _ = display_tick.tick() => self.share_displays(),
                _ = link_log_tick.tick() => self.log_links(),
                notice = crate::sleep_watch::next(&mut self.sleep_events) => match notice {
                    crate::sleep_watch::SleepNotice::GoingToSleep(event) => {
                        self.disconnect_for_sleep();
                        event.done();
                    }
                    // Like a suspend: the peer shows this PC disconnected
                    // instead of dialing it while it is off.
                    crate::sleep_watch::SleepNotice::ShuttingDown(event) => {
                        self.disconnect_for_sleep();
                        event.done();
                    }
                    crate::sleep_watch::SleepNotice::WokeUnannounced => {
                        self.disconnect_after_wake(None);
                    }
                },
                _ = wake_tick.tick(), if !self.isolated => self.check_wake(),
                _ = wired_prune_tick.tick(), if !self.isolated => self.prune_wired(),
                event = self.wired_rx.recv() => {
                    if let Some(event) = event {
                        self.handle_wired_event(event);
                    }
                }
                _ = log_share_tick.tick(), if self.log_share.busy() => {
                    let out = self.log_share.poll(Instant::now());
                    self.send_log_frames(out);
                }
                frame = self.log_from_connection.recv() => {
                    if let Some((handle, frame)) = frame {
                        self.on_log_frame(crate::log_share::Route::Outgoing(handle), frame);
                    }
                }
                event = self.resolver.event() => self.handle_resolver_event(event),
                event = self.discovery_rx.recv() => self.handle_discovery_event(event),
                event = self.announced_rx.recv() => {
                    if let Some(mut announced) = event {
                        self.apply_discovered_hostname(&announced.device);
                        self.annotate_discovered(&mut announced.device);
                        self.discovered.insert(announced.ip, announced.device);
                        self.broadcast_network();
                    }
                }
                handle = self.conn_state_rx.recv() => {
                    if let Some(handle) = handle {
                        self.enforce_peer_compatibility(handle);
                        self.broadcast_client(handle);
                        self.note_link_changes();
                        // Radio tuning only while a peer link is up, and
                        // never from an isolated service (tests): it changes
                        // the machine's network settings.
                        if !self.isolated {
                            crate::net_tuning::set_link_active(
                                self.client_manager.clients().iter().any(|(_, state)| {
                                    state.active_addr.is_some() || state.incoming_addr.is_some()
                                }),
                            );
                        }
                        if crate::net_tuning::take_changed() {
                            let diagnostics = self.diagnostics();
                            log::info!(
                                "network tuning: {}",
                                diagnostics.network_tuning.as_deref().unwrap_or("-")
                            );
                            self.notify_frontend(FrontendEvent::Diagnostics(diagnostics));
                        }
                        // A peer's AuthRevoke deactivates the client in the
                        // connection layer only. Drop the matching outgoing
                        // capture barrier here too, otherwise the local pointer
                        // keeps retrying a link that the user already closed
                        // (release/re-grab loop at the screen edge).
                        if !self.client_manager.is_active(handle) {
                            self.capture.destroy(handle);
                            self.cursor_hide.leave(handle);
                        }
                        self.release_if_driving_a_lost_link(handle);
                        // A successful outgoing connection with an unpinned
                        // client learns the peer certificate (TOFU) and pins
                        // it, so later connections cannot be impersonated.
                        if let Some(fingerprint) = self.client_manager.fingerprint(handle) {
                            if self.learned_fingerprints.get(&handle) != Some(&fingerprint) {
                                let name = self
                                    .client_manager
                                    .get_state(handle)
                                    .and_then(|(config, _)| config.hostname)
                                    .unwrap_or_else(|| fingerprint.clone());
                                // The user chose to connect to this peer, so it
                                // is a trusted identity. Register it with the
                                // bidirectional defaults: otherwise the peer's
                                // reverse connection would raise a second
                                // permission prompt on this machine ("accept
                                // once" should mean both directions).
                                self.audit.event(
                                    "cert_learned",
                                    Some(&fingerprint),
                                    Some(&name),
                                    None,
                                    Some("source=tofu"),
                                );
                                self.ensure_device(
                                    &fingerprint,
                                    name,
                                    DeviceSource::Legacy,
                                    DirectionPolicy::allow_all(),
                                    DirectionPolicy::allow_all(),
                                );
                                self.learned_fingerprints.insert(handle, fingerprint.clone());
                                // The incoming session may have been adopted by
                                // an auto-added reverse client before this
                                // certificate was known; merge it now that the
                                // configured client and the peer are linked.
                                self.merge_auto_reverse_client(handle, &fingerprint);
                                self.refresh_maps();
                                self.save_config();
                                self.broadcast_devices();
                            }
                            self.apply_outgoing_policy(&fingerprint);
                        }
                    }
                }
                status = self.clipboard_status_rx.recv(), if self.clipboard_status_open => {
                    match status {
                        Some(status) => self.handle_clipboard_status(status),
                        None => self.clipboard_status_open = false,
                    }
                },
                _ = self.config.changed() => self.handle_config_change(),
                _ = async {
                    match return_due {
                        Some(at) => tokio::time::sleep_until(at.into()).await,
                        None => std::future::pending::<()>().await,
                    }
                } => self.retry_return_requests(),
                _ = async {
                    // SIGTERM (systemd stop / graphical session logout). On
                    // platforms without it this branch never completes.
                    #[cfg(unix)]
                    wait_for_sigterm(&mut sigterm).await;
                    #[cfg(not(unix))]
                    std::future::pending::<()>().await;
                } => break,
                r = signal::ctrl_c() => break r.expect("failed to wait for CTRL+C"),
            }
        }

        log::info!("terminating service ...");
        self.discovery_cancel.cancel();
        // Cursor/portal shutdown ordering. Two failure modes made closing Lan
        // Mouse leave the Ubuntu/GNOME pointer latched at the top edge:
        //
        // 1. the cursor-hide heartbeat AND the parked-cursor marker must not
        //    outlive the process — the bundled extension hides the pointer for
        //    either file and has nothing left to restore it after we exit;
        // 2. an armed capture/remote-control session must be disarmed *before*
        //    its portal session is torn down, otherwise the compositor keeps
        //    the pointer at the last barrier/absolute position.
        //
        // The cursor markers are removed first so a slow or failing portal
        // teardown below cannot leave the extension hiding the cursor.
        let plan = shutdown_plan(
            self.incoming_conns.len(),
            self.cursor_hide.is_outgoing_active(),
        );
        if plan.clear_cursor_state {
            self.cursor_hide.clear();
        }
        if plan.end_remote_control {
            // A peer may still be driving this machine: drop the absolute
            // pointer tracker and remote-control state before the emulation
            // portal session is closed.
            self.emulation.remote_leave();
        }
        if plan.release_outgoing_capture {
            // Hand the compositor its pointer back at the barrier while the
            // transport is still alive. `capture.terminate` repeats this
            // defensively for a capture that is still marked active.
            self.capture.release();
        }
        if !self.isolated {
            crate::net_tuning::set_link_active(false);
        }
        loop_lag.abort();
        log::debug!("terminating capture ...");
        self.capture.terminate().await;
        log::debug!("terminating clipboard ...");
        self.clipboard.terminate().await;
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;
        // Backends are down; make the on-disk cursor state removal
        // unconditional and final (idempotent, also runs from `CursorHide`'s
        // destructor for error paths).
        self.cursor_hide.shutdown();

        Ok(())
    }

    fn handle_frontend_request(&mut self, request: Option<Result<FrontendRequest, IpcError>>) {
        let request = match request.expect("frontend listener closed") {
            Ok(r) => r,
            Err(e) => return log::error!("error receiving request: {e}"),
        };
        match request {
            FrontendRequest::Hello { ipc_version } => {
                if ipc_version != lan_mouse_ipc::IPC_VERSION {
                    log::warn!(
                        "frontend speaks IPC v{ipc_version}, service speaks v{}",
                        lan_mouse_ipc::IPC_VERSION
                    );
                }
                self.notify_frontend(FrontendEvent::Hello {
                    ipc_version: lan_mouse_ipc::IPC_VERSION,
                });
            }
            FrontendRequest::ListDevices => self.broadcast_devices(),
            FrontendRequest::ListPending => self.broadcast_pending(),
            FrontendRequest::SetDevicePolicy {
                fingerprint,
                incoming,
                outgoing,
            } => self.set_device_policy(fingerprint, incoming, outgoing),
            FrontendRequest::RenameDevice { fingerprint, name } => {
                self.rename_device(fingerprint, name)
            }
            FrontendRequest::RevokeDevice {
                fingerprint,
                disconnect,
            } => self.revoke_device(fingerprint, disconnect),
            FrontendRequest::RespondPending {
                fingerprint,
                accept,
                name,
                position,
                incoming,
                outgoing,
            } => self.respond_pending(fingerprint, accept, name, position, incoming, outgoing),
            FrontendRequest::Activate(handle, active) => {
                // An explicit user action replaces the service's automatic
                // reverse-link activation: if this machine is now meant to
                // control the peer, the outgoing controls become meaningful
                // again.
                self.auto_activated_clients.remove(&handle);
                if active {
                    // A person asked: this dial may ask the other PC to
                    // approve this one (see `listen::ConnectIntents`).
                    self.client_manager.note_user_connect(handle);
                }
                self.set_client_active(handle, active);
                self.save_config();
                // Connecting again must fix a stuck PC, not only redial: a
                // backend that stopped (a portal session lost across a
                // suspend) is started again as well.
                if active {
                    // Only a backend that ran and stopped: one that never
                    // started waits for the first input, so a click here
                    // does not open the portal dialog before it is needed.
                    if self.emulation_stopped {
                        log::info!("connect requested: restarting input emulation");
                        self.emulation.reenable();
                    }
                    if self.capture_status == Status::Disabled {
                        log::info!("connect requested: restarting input capture");
                        self.capture.reenable();
                    }
                }
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::AuthorizeDevice {
                fingerprint,
                name,
                position,
            } => match crypto::normalize_fingerprint(&fingerprint) {
                Some(fingerprint) => {
                    self.add_authorized_key(name.clone(), fingerprint.clone());
                    self.pending_reverse.insert(fingerprint, (name, position));
                    self.save_config();
                }
                None => self.notify_frontend(FrontendEvent::Error(format!(
                    "invalid fingerprint: {fingerprint}"
                ))),
            },
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::AddClient {
                hostname,
                fix_ips,
                port,
                position,
                fingerprint,
            } => {
                let fingerprint = match fingerprint {
                    Some(fingerprint) => match crypto::normalize_fingerprint(&fingerprint) {
                        Some(fingerprint) => Some(fingerprint),
                        None => {
                            self.notify_frontend(FrontendEvent::Error(format!(
                                "invalid fingerprint: {fingerprint}"
                            )));
                            None
                        }
                    },
                    None => None,
                };
                // Adding by address (Network page, `cli add-client --ips`)
                // carries no name; use the one the device's discovery beacon
                // announced, as saved clients already do, instead of showing
                // the new entry as "unknown".
                let hostname = hostname
                    .filter(|name| !name.trim().is_empty())
                    .or_else(|| discovered_hostname(&self.discovered, &fix_ips));
                let handle = self.client_manager.add_client();
                let config = lan_mouse_ipc::ClientConfig {
                    hostname,
                    fix_ips,
                    port,
                    pos: position,
                    fingerprint,
                    ..Default::default()
                };
                self.client_manager.set_config(handle, config);
                let (config, state) = self
                    .client_manager
                    .get_state(handle)
                    .expect("newly added client must exist");
                log::info!("added client {handle} atomically");
                self.notify_frontend(FrontendEvent::Created(handle, config, state));
                // Adding a device is asking to connect to it.
                self.client_manager.note_user_connect(handle);
                self.activate_client(handle);
                self.save_config();
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                self.update_pos(handle, pos);
                self.placement_changed(handle);
                self.save_config();
            }
            FrontendRequest::UpdateEdgeMapping(handle, mapping) => {
                if self.client_manager.set_edge_mapping(handle, mapping) {
                    log::info!("client {handle}: crossing mapping {mapping:?}");
                    self.refresh_edge_map(handle);
                }
                self.placement_changed(handle);
                self.save_config();
                self.broadcast_client(handle);
            }
            FrontendRequest::UpdateSensitivity(handle, sensitivity) => {
                self.update_sensitivity(handle, sensitivity);
                self.save_config();
            }
            FrontendRequest::SetAbsoluteSensitivity(percent) => {
                self.set_absolute_sensitivity(percent);
                self.save_config();
            }
            FrontendRequest::SetWindowsPointerAcceleration(on) => {
                self.config.set_windows_pointer_acceleration(on);
                // read by the Windows capture when the next capture begins
                input_capture::set_windows_os_acceleration(on);
                self.save_config();
                self.notify_frontend(FrontendEvent::WindowsPointerAcceleration(on));
            }
            FrontendRequest::SetKeepWifiAwake(on) => {
                self.config.set_keep_wifi_awake(on);
                crate::latency::set_keep_awake(on);
                log::info!("keep Wi-Fi awake: {on}");
                crate::conn_log::record("setting", serde_json::json!({ "keep_wifi_awake": on }));
                self.save_config();
                self.notify_frontend(FrontendEvent::KeepWifiAwake(on));
            }
            FrontendRequest::CollectLogs => self.collect_logs(),
            FrontendRequest::CreateDiagnosticReport => match self.diagnostic_report() {
                Ok(path) => {
                    log::info!("diagnostic report written to {}", path.display());
                    self.notify_frontend(FrontendEvent::DiagnosticReport(
                        path.display().to_string(),
                    ));
                }
                Err(e) => self.notify_frontend(FrontendEvent::Error(format!(
                    "could not write the diagnostic report: {e}"
                ))),
            },
            FrontendRequest::SetDragAcross(policy) => {
                self.config.set_drag_across(policy);
                self.capture.set_drag_across(policy);
                self.emulation
                    .set_drag_holds(policy == lan_mouse_ipc::DragAcross::Hold);
                self.save_config();
                self.notify_frontend(FrontendEvent::DragAcross(policy));
            }
            FrontendRequest::UpdateFingerprint(handle, fingerprint) => {
                let fingerprint = match fingerprint {
                    None => None,
                    Some(fp) => match crypto::normalize_fingerprint(&fp) {
                        Some(normalized) => Some(normalized),
                        None => {
                            // Keep the pin: clearing it here would let any
                            // certificate in after a typo.
                            return self.notify_frontend(FrontendEvent::Error(format!(
                                "invalid fingerprint: {fp}"
                            )));
                        }
                    },
                };
                if self.client_manager.set_fingerprint(handle, fingerprint) {
                    self.broadcast_client(handle);
                    self.save_config();
                }
            }
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook);
                self.save_config();
            }
            FrontendRequest::UpdateLeaveHook(handle, leave_hook) => {
                self.update_leave_hook(handle, leave_hook);
                self.save_config();
            }
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::SetClipboardEnabled(enabled) => self.set_clipboard_enabled(enabled),
            FrontendRequest::GoTo(target) => self.go_to(target),
            FrontendRequest::ScanNetwork => self.start_scan(),
            FrontendRequest::ProbeDevice { ip, port } => self.start_probe(ip, port),
            FrontendRequest::TrustAddress(entry) => {
                self.trust_address(entry);
                self.save_config();
            }
            FrontendRequest::AddAddressRule {
                address,
                incoming,
                outgoing,
            } => {
                self.add_address_rule(address, incoming, outgoing);
                self.save_config();
            }
            FrontendRequest::ListAddressRules => self.broadcast_address_rules(),
            FrontendRequest::ListHistory { limit } => self.broadcast_history(limit),
            FrontendRequest::ExportPolicy => self.export_policy(),
            FrontendRequest::ImportPolicy { json } => self.import_policy(json),
            FrontendRequest::DenyDevice {
                fingerprint,
                expires_in,
            } => self.deny_device(fingerprint, expires_in),
            FrontendRequest::GrantSession {
                fingerprint,
                name,
                position,
                incoming,
            } => self.grant_session(fingerprint, name, position, incoming),
            FrontendRequest::UntrustAddress(entry) => {
                self.untrust_address(&entry);
                self.save_config();
            }
            FrontendRequest::StartPairing(seconds) => self.start_pairing(
                seconds,
                DirectionPolicy::allow_all(),
                DirectionPolicy::allow_all(),
            ),
            FrontendRequest::StartPairingScoped {
                seconds,
                incoming,
                outgoing,
            } => self.start_pairing(seconds, incoming, outgoing),
            // Graceful shutdown requested over IPC (installer upgrade /
            // `lan-mouse cli shutdown`). The flag is consumed by the run loop,
            // so this is idempotent with SIGINT/SIGTERM: whichever arrives
            // first breaks the loop and the teardown below runs exactly once.
            FrontendRequest::Shutdown => {
                log::info!("shutdown requested over the frontend IPC");
                self.shutdown_requested = true;
            }
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        // Never persist the runtime active state: only an explicit
        // activate_on_startup flag from the config file may reconnect on the
        // next start. Otherwise quitting/crashing while connected made the app
        // reconnect to the peer by itself - which must never happen.
        let startup_flags: Vec<bool> = clients
            .iter()
            .map(|(c, _)| {
                let ips: HashSet<_> = c.fix_ips.iter().copied().collect();
                self.config.activate_on_startup_for(
                    c.fingerprint.as_deref(),
                    c.hostname.as_deref(),
                    &ips,
                )
            })
            .collect();
        let clients = clients
            .into_iter()
            .zip(startup_flags)
            .map(|((c, _s), startup)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                active: startup,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
                sensitivity: c.sensitivity,
                fingerprint: c.fingerprint,
                edge_mapping: c.edge_mapping,
                placement_changed_at: c.placement_changed_at,
            })
            .collect();
        self.config.set_clients(clients);
        let rules = self.trusted_nets.read().expect("lock").clone();
        self.config.set_address_rules(rules);
        let devices = self
            .devices
            .read()
            .expect("lock")
            .persistent_devices()
            .cloned()
            .collect::<Vec<_>>();
        self.config.set_devices(devices);
        // Kept for older versions, which read only this list and grant full
        // access to everyone on it: a session grant must not end up here.
        let authorized_keys = self
            .devices
            .read()
            .expect("lock")
            .persistent_devices()
            .filter(|device| device.incoming.allowed)
            .map(|device| (device.fingerprint.clone(), device.name.clone()))
            .collect();
        self.config.set_authorized_keys(authorized_keys);
        self.config
            .set_denied_devices(self.devices.read().expect("lock").denied());
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    fn handle_config_change(&mut self) {
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            if s.active {
                self.client_manager.deactivate_client(handle);
                self.activate_client(handle);
            }
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        // Rebuild the device store from disk. Policies edited by hand in the
        // config file take effect immediately.
        let before = self.authorized_keys.read().expect("lock").clone();
        let mut store = DeviceStore::default();
        store.seed(self.config.devices(), self.config.denied_devices());
        *self.devices.write().expect("lock") = store;
        *self.trusted_nets.write().expect("lock") = self.config.address_rules();
        *self.accept_incoming.write().expect("lock") = self.config.accept_incoming();
        self.refresh_maps();
        self.enforce_replaced_policy(before.into_keys());

        // Size limits can change at runtime. The enabled toggle is owned by
        // the frontend/CLI, so an external config edit only takes effect on
        // the next start.
        self.clipboard_limits.set(self.config.clipboard_limits());
        // The sensitivity can be edited in config.toml while the service runs.
        self.emulation
            .set_absolute_sensitivity(self.config.absolute_pointer_sensitivity());
        self.sync_frontend();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::ConnectionAttempt { addr, fingerprint } => {
                // A revoked device must not keep producing permission dialogs
                // (and pending entries) just because it keeps retrying. The
                // listener already rejects it; drop the event here as well so
                // the frontend is not asked again.
                if self.devices.read().expect("lock").is_denied(&fingerprint) {
                    log::debug!("ignoring connection request from denied device {fingerprint}");
                    return;
                }
                // Track the request so it can be reviewed later (also from the
                // CLI or after a GUI restart) instead of showing a one-shot
                // dialog.
                let name = self.peer_display_name(addr.ip(), &fingerprint);
                let sas = crypto::sas_code(&self.public_key_fingerprint, &fingerprint);

                // A certificate change looks like a new device at an address
                // that used to have another certificate, or a new fingerprint
                // reusing the display name of a known device.
                let previous_fingerprint = self
                    .client_with_ip(addr.ip())
                    .and_then(|handle| self.client_manager.fingerprint(handle))
                    .filter(|previous| previous != &fingerprint)
                    .or_else(|| {
                        let trimmed = name.trim();
                        if trimmed.is_empty() || trimmed.parse::<IpAddr>().is_ok() {
                            return None;
                        }
                        self.devices
                            .read()
                            .expect("lock")
                            .devices()
                            .find(|device| {
                                device.fingerprint != fingerprint
                                    && device.name.eq_ignore_ascii_case(trimmed)
                            })
                            .map(|device| device.fingerprint.clone())
                    });
                if let Some(previous) = &previous_fingerprint {
                    self.audit.event(
                        "cert_changed",
                        Some(&fingerprint),
                        Some(&name),
                        Some(&addr.to_string()),
                        Some(&format!("previous={previous}")),
                    );
                    self.notify_frontend(FrontendEvent::CertificateChanged {
                        old_fingerprint: previous.clone(),
                        new_fingerprint: fingerprint.clone(),
                        name: name.clone(),
                        addr,
                        sas: sas.clone(),
                    });
                }

                let is_new = self.devices.write().expect("lock").pending_upsert(
                    &fingerprint,
                    addr,
                    Some(name.clone()),
                    previous_fingerprint.clone(),
                );
                if is_new {
                    log::info!("connection request from {addr} ({fingerprint})");
                }
                // Reopen the approval dialog for a new request, a changed
                // identity, or after a cooldown. Re-emitting on every 2 s
                // handshake retry made the modal reopen continuously; never
                // reopening it left a dismissed request invisible forever, so
                // clicking Connect on the other PC appeared to send nothing.
                if self.connection_attempt_notifier.should_notify(
                    &fingerprint,
                    is_new,
                    previous_fingerprint.is_some(),
                    Instant::now(),
                    CONNECTION_ATTEMPT_PROMPT_COOLDOWN,
                ) {
                    self.notify_frontend(FrontendEvent::ConnectionAttempt {
                        addr,
                        fingerprint: fingerprint.clone(),
                        sas,
                        previous_fingerprint,
                    });
                }
                self.broadcast_pending();
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
            } => {
                // A peer is about to drive this machine: make sure the
                // (lazily created) emulation backend exists so input can be
                // injected and the capability is advertised back to the peer.
                // The absolute-pointer tracker is armed by the listener before
                // the `Ack` (and before any queued input), with the exact
                // crossing coordinate; arming it here again would warp the
                // cursor after the first motion had already been injected.
                self.emulation.warm_up();
                // The peer is driving this machine: local barrier detection
                // must not react to the injected pointer motion (ping-pong at
                // the shared border). Knowing *which* edge the peer entered
                // through also lets the capture side still detect the return
                // hand-off at exactly that edge.
                self.capture.set_remote_peer(Some(pos));
                // The peer drives this screen now: make the local cursor
                // visible for the remote pointer (it may have been parked at
                // the border after the previous return hand-off).
                self.cursor_hide.unpark();
                // Resolve the client entry before the fingerprint is moved
                // into the session registry below.
                let handle = self.client_for_peer(addr, &fingerprint);
                // Defense in depth: one identity must never keep two capture
                // zones. A transport switch (IPv4 <-> IPv6, reconnect) ends the
                // old session before the new one is registered.
                if let Some(stale) = self.incoming_addr_for_fingerprint(&fingerprint) {
                    if stale != addr {
                        if let Some(stale) = self.remove_incoming(stale) {
                            self.notify_frontend(FrontendEvent::IncomingDisconnected(stale));
                        }
                    }
                }
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone());
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint);
                }
                if let Some(handle) = handle {
                    self.attach_incoming(handle, addr);
                }
            }
            EmulationEvent::Disconnected { addr, gone } => {
                self.incoming_peer_caps.write().expect("lock").remove(&addr);
                self.return_requests.forget(addr);
                if let Some(fingerprint) = gone {
                    self.expire_session_grant(addr, &fingerprint);
                }
                let _ = self.clipboard_peer_events.send(addr);
                if let Some(handle) = self.client_for_incoming(addr) {
                    // The transport went away without an explicit disconnect
                    // (that one arrives as `AuthRevoke` and deactivates the
                    // client there): the other PC restarted, crashed or the
                    // network dropped. Keep the outgoing link active so it
                    // redials; once the peer is back it accepts and turns its
                    // own side on again. Deactivating here left both PCs
                    // waiting for a click after every restart or Wi-Fi drop.
                    if self.client_manager.is_active(handle) {
                        log::info!(
                            "incoming session from {addr} ended without a disconnect: reconnecting client {handle}"
                        );
                        // The outgoing transport to the same PC is most likely
                        // dead too (restart, network drop) but its ping
                        // watchdog needs a few rounds to tell: reconnect now
                        // instead of sending the next hand-off into it.
                        self.capture.drop_transport(handle);
                    }
                    if self.client_manager.incoming_addr(handle).is_some() {
                        self.client_manager.set_incoming_addr(handle, None);
                        self.broadcast_client(handle);
                    }
                }
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
                if self.incoming_conns.is_empty() {
                    self.release_after_incoming_session();
                }
            }
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    self.port = port;
                    self.port_error = None;
                    // Persist the runtime port change: peers dial the port
                    // they were configured with, so after a restart the
                    // service must come back on the same port (P2-09).
                    self.config.set_port(port);
                    self.save_config();
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.emulation_stopped = true;
                self.notify_frontend(FrontendEvent::AbsoluteSensitivity(
                    self.config.absolute_pointer_sensitivity(),
                ));
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled => {
                self.emulation_status = Status::Enabled;
                self.emulation_stopped = false;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::ReleaseNotify => {
                // Release the local capture, but keep the remote-peer
                // suppression latched: it is cleared by the return hand-off
                // (PeerLeft) or by the session ending. Clearing it here opened
                // a window where injected motion was accepted as local input,
                // which is what made both machines enter/leave/enter at the
                // shared edge.
                self.capture.release();
            }
            EmulationEvent::EdgeReturn { pos, along } => {
                log::debug!("handoff: return requested through {pos:?} along {along:?}");
                // The remote pointer just left this screen: hide the parked
                // local cursor immediately, before the host confirms the
                // return (PeerLeft arrives a round-trip later).
                if !self.cursor_hide.is_outgoing_active() {
                    self.cursor_hide.park();
                }
                self.request_return(pos, along);
            }
            EmulationEvent::PeerLeft { addr, fingerprint } => {
                // The peer confirmed it released its capture: the retried
                // return hand-off is complete.
                log::debug!("handoff: peer {addr} released, local control returned");
                self.return_requests.confirmed(addr);
                // The listener already disarmed the backend in wire order
                // (a later `Enter` may have re-armed it by now).
                self.peer_released(addr, &fingerprint);
            }
            EmulationEvent::AutoAuthorized {
                addr,
                fingerprint,
                from_pairing,
                incoming,
                outgoing,
            } => {
                self.emulation.warm_up();
                // The listener trusted the certificate (allowlisted address
                // or open pairing window). It only inserted the fingerprint
                // after the handshake succeeded; persist it here so the next
                // connection matches by certificate instead of by address.
                let name = self.peer_display_name(addr.ip(), &fingerprint);
                let source = if from_pairing {
                    DeviceSource::Pairing
                } else {
                    DeviceSource::AddressRule
                };
                self.ensure_device(&fingerprint, name.clone(), source, incoming, outgoing);
                self.refresh_maps();
                if from_pairing {
                    // Close the single-use window. The review it sends lists
                    // registered devices, so this comes after ensure_device.
                    self.pairing_adopted.push(fingerprint.clone());
                    self.end_pairing();
                }
                self.audit.event(
                    "grant_created",
                    Some(&fingerprint),
                    Some(&name),
                    Some(&addr.to_string()),
                    Some(if from_pairing {
                        "source=pairing"
                    } else {
                        "source=address_rule"
                    }),
                );
                log::info!("auto-authorized {addr} ({fingerprint})");
                if let Some(handle) = self.client_with_fingerprint(&fingerprint) {
                    // One logical peer = one client entry. An incoming
                    // connection must reconnect to the configured client
                    // instead of becoming a second "reverse" device.
                    self.attach_incoming(handle, addr);
                } else if self
                    .devices
                    .read()
                    .expect("lock")
                    .outgoing(&fingerprint)
                    .grants_anything()
                {
                    self.add_reverse_client(
                        name,
                        addr.ip(),
                        Position::Left,
                        Some(fingerprint.clone()),
                    );
                    if let Some(handle) = self.client_with_fingerprint(&fingerprint) {
                        self.attach_incoming(handle, addr);
                    }
                }
                self.save_config();
                self.broadcast_devices();
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::Connected { addr, fingerprint } => {
                // Pre-warm for a peer that may drive this machine next.
                self.emulation.warm_up();
                // The peer that was just authorized also becomes a configured
                // client, so it can control this device too.
                let name = self.peer_display_name(addr.ip(), &fingerprint);
                self.ensure_device(
                    &fingerprint,
                    name,
                    DeviceSource::Manual,
                    DirectionPolicy::allow_all(),
                    DirectionPolicy::allow_all(),
                );
                self.refresh_maps();
                let outgoing = self.devices.read().expect("lock").outgoing(&fingerprint);
                // The user approved (or authorized) this device here: the
                // link back to it is asked for by a person too.
                let approved_here = self.pending_reverse.contains_key(&fingerprint);
                if let Some((name, _position)) = self.pending_reverse.remove(&fingerprint) {
                    // The user picked a position while authorizing the device.
                    // When the peer is already a configured client the existing
                    // entry (and its position) is kept: changing it here was
                    // what duplicated/deactivated the configured row.
                    if let Some(handle) = self.client_with_fingerprint(&fingerprint) {
                        let resolved_name = if name.trim().is_empty() {
                            self.peer_display_name(addr.ip(), &fingerprint)
                        } else {
                            name
                        };
                        let _ = self
                            .client_manager
                            .upgrade_hostname_from_discovery(handle, &resolved_name);
                        self.attach_incoming(handle, addr);
                    } else if outgoing.grants_anything() {
                        let resolved_name = if name.trim().is_empty() {
                            self.peer_display_name(addr.ip(), &fingerprint)
                        } else {
                            name
                        };
                        self.add_reverse_client(
                            resolved_name,
                            addr.ip(),
                            _position,
                            Some(fingerprint.clone()),
                        );
                        if let Some(handle) = self.client_with_fingerprint(&fingerprint) {
                            self.attach_incoming(handle, addr);
                        }
                    }
                } else if let Some(handle) = self.client_with_fingerprint(&fingerprint) {
                    self.attach_incoming(handle, addr);
                } else if outgoing.grants_anything() {
                    let name = self.peer_display_name(addr.ip(), &fingerprint);
                    self.add_reverse_client(
                        name,
                        addr.ip(),
                        Position::Left,
                        Some(fingerprint.clone()),
                    );
                    if let Some(handle) = self.client_with_fingerprint(&fingerprint) {
                        self.attach_incoming(handle, addr);
                    }
                }
                if approved_here {
                    if let Some(handle) = self.client_with_fingerprint(&fingerprint) {
                        self.client_manager.note_user_connect(handle);
                    }
                }
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerPermissions {
                addr,
                fingerprint,
                incoming_caps,
                outgoing_caps,
            } => {
                // AuthRequest is repeated by every peer ping round; only a
                // real change of the announced bits is worth an audit record
                // (and a blocking file open) or a full client state broadcast.
                // The user's live audit log was 4148/4189 identical
                // peer_permissions records produced this way.
                let caps = (incoming_caps, outgoing_caps);
                if self.peer_permissions_seen.get(&fingerprint) == Some(&caps) {
                    return;
                }
                self.peer_permissions_seen.insert(fingerprint.clone(), caps);
                // Belt and braces: the source-level dedupe above already limits
                // this to real changes, and the audit helper suppresses the same
                // key inside a short window even if two changes race in.
                self.audit.event_state_change(
                    &format!("peer_permissions:{fingerprint}:{incoming_caps:x}:{outgoing_caps:x}"),
                    Duration::from_secs(10),
                    "peer_permissions",
                    Some(&fingerprint),
                    None,
                    Some(&addr.to_string()),
                    Some(&format!(
                        "peer_incoming={incoming_caps:#x} peer_outgoing={outgoing_caps:#x}"
                    )),
                );
                if let Some(handle) = self.client_for_peer(addr, &fingerprint) {
                    self.client_manager.set_peer_permissions(
                        handle,
                        Some(incoming_caps),
                        Some(outgoing_caps),
                    );
                    self.broadcast_client(handle);
                }
            }
            EmulationEvent::PeerAuthRevoked { addr, reason } => {
                self.audit.event(
                    "peer_auth_revoked",
                    None,
                    None,
                    Some(&addr.to_string()),
                    Some(&format!("reason={reason}")),
                );
                let fingerprint = self
                    .incoming_conn_info
                    .values()
                    .find(|incoming| incoming.addr == addr)
                    .map(|incoming| incoming.fingerprint.clone());
                if let Some(handle) = self.client_for_incoming(addr) {
                    self.client_manager
                        .set_peer_permissions(handle, Some(0), Some(0));
                    self.broadcast_client(handle);
                }
                if let Some(fingerprint) = fingerprint {
                    log::info!(
                        "peer at {addr} explicitly disconnected; deactivating client(s) for {fingerprint}"
                    );
                    self.deactivate_fingerprint(&fingerprint);
                }
            }
            EmulationEvent::RemoteLocks { addr, locks } => {
                self.apply_remote_locks(locks, &addr.to_string());
            }
            EmulationEvent::LogRequest { addr, serial } => {
                log::info!("{addr} asked for this PC's logs (request {serial})");
                self.send_logs(crate::log_share::Route::Incoming(addr));
            }
            EmulationEvent::LogFrame { addr, frame } => {
                self.on_log_frame(crate::log_share::Route::Incoming(addr), frame);
            }
            EmulationEvent::RemotePlacement { addr, placement } => {
                if let Some(handle) = self.client_for_incoming(addr) {
                    self.apply_peer_placement(handle, placement);
                }
            }
            EmulationEvent::RemoteDisplay { addr, part } => {
                if let Some(handle) = self.client_for_incoming(addr) {
                    self.add_peer_display(handle, part);
                }
            }
            EmulationEvent::InputCadence {
                addr,
                p50_us,
                p99_us,
            } => {
                if let Some(handle) = self.client_for_incoming(addr) {
                    let changed = self.client_manager.update_latency(handle, |latency| {
                        latency.recv_gap_p50_us = p50_us;
                        latency.recv_gap_p99_us = p99_us;
                    });
                    if changed {
                        self.broadcast_client(handle);
                    }
                }
            }
            EmulationEvent::PeerHello {
                addr,
                commit,
                proto_version,
                capabilities,
                app_version,
            } => {
                self.incoming_peer_caps
                    .write()
                    .expect("lock")
                    .insert(addr, capabilities);
                // Map the peer's source addr back to its client handle
                // and stamp the version.
                if let Some(handle) = self.client_for_incoming(addr) {
                    self.client_manager.set_peer_hello(
                        handle,
                        Some(commit),
                        proto_version,
                        capabilities,
                        app_version,
                    );
                    self.enforce_peer_compatibility(handle);
                    self.broadcast_client(handle);
                }
            }
        }
    }

    /// Hard-block a peer whose protocol/major version is incompatible.
    /// Warning-level differences (different build, minor version) remain
    /// visible to the user but do not tear down the link.
    fn enforce_peer_compatibility(&mut self, handle: ClientHandle) {
        let compatibility = self.client_manager.peer_compatibility(handle);
        if let lan_mouse_ipc::PeerCompatibility::Incompatible { reason } = compatibility {
            log::warn!("client {handle} is incompatible: {reason}");
            self.notify_frontend(FrontendEvent::Error(format!(
                "peer version is incompatible: {reason}"
            )));
            self.deactivate_client_and_peer(handle, false);
        }
    }

    fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle, along) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released. The
                // crossing coordinate travels with the request (R-27): this
                // path can win the race against the emulation's EdgeReturn,
                // and without it the peer restored its cursor at the old
                // entry anchor.
                if let Some(addr) = self
                    .incoming_conn_info
                    .get(&handle)
                    .map(|incoming| incoming.addr)
                {
                    self.request_handoff(addr, along);
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.cursor_hide.clear();
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::Switch { target, from } => {
                let order = self.client_manager.active_clients();
                match switch_destination(&order, from, target) {
                    Some(destination) => self.go_to(destination),
                    None => log::info!("switch hotkey {target:?}: no such PC"),
                }
            }
            ICaptureEvent::ReleaseLocalButtons(buttons) => {
                log::info!("a drag reached the edge: letting go of {buttons:?} on this PC");
                self.emulation.release_buttons_locally(buttons);
            }
            ICaptureEvent::PushPointer(handle, pos) => {
                log::debug!("walking the pointer into the {pos} edge for client {handle}");
                self.emulation.push_pointer(pos);
            }
            ICaptureEvent::ClientEntered(handle) => {
                self.driving = Some(handle);
                // A pointer push that started this entry is done.
                self.emulation.stop_pointer_push();
                log::info!("entering client {handle} ...");
                // `enter` also unparks, after the heartbeat exists.
                self.cursor_hide.enter(handle);
                // The keyboard the user types on wins the hand-off.
                if let Some(locks) = self.lock_sync.for_handoff() {
                    self.send_locks_to(handle, locks);
                }
                self.spawn_hook_command(handle, HookKind::Enter);
            }
            ICaptureEvent::RemoteLocks(handle, locks) => {
                self.apply_remote_locks(locks, &format!("client {handle}"));
            }
            ICaptureEvent::RemoteDisplay(handle, part) => self.add_peer_display(handle, part),
            ICaptureEvent::LogRequest(handle, serial) => {
                log::info!("client {handle} asked for this PC's logs (request {serial})");
                self.send_logs(crate::log_share::Route::Outgoing(handle));
            }
            ICaptureEvent::RemotePlacement(handle, placement) => {
                self.apply_peer_placement(handle, placement)
            }
            ICaptureEvent::ClientLeft(handle) => {
                if self.driving == Some(handle) {
                    self.driving = None;
                }
                log::info!("leaving client {handle} ...");
                self.cursor_hide.leave(handle);
                self.spawn_hook_command(handle, HookKind::Leave);
            }
        }
    }

    /// The link to the PC being driven is gone (network drop, the other PC
    /// quit, crashed or rebooted): give the keyboard and mouse back to this
    /// PC. Sending over a dead link raises no error (UDP), so without this
    /// the pointer stayed captured and hidden, with no cursor on either
    /// screen, until the release chord.
    fn release_if_driving_a_lost_link(&mut self, handle: ClientHandle) {
        if self.driving != Some(handle) {
            return;
        }
        let linked = self
            .client_manager
            .get_state(handle)
            .is_some_and(|(_, state)| state.active_addr.is_some());
        if !linked {
            log::warn!("link to client {handle} lost while driving it: the mouse comes back here");
            self.driving = None;
            self.emulation.stop_pointer_push();
            self.capture.release();
        }
    }

    /// Move the keyboard and mouse to `target` (`None`: back to this PC).
    fn go_to(&mut self, target: Option<ClientHandle>) {
        match target {
            None => {
                log::info!("bringing the keyboard and mouse back to this PC");
                self.emulation.stop_pointer_push();
                self.capture.release();
            }
            Some(handle) if self.client_manager.is_active(handle) => self.capture.enter(handle),
            Some(handle) => log::info!("not moving to client {handle}: it is not enabled"),
        }
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                if let Err(e) = &ips {
                    log::warn!("could not resolve {hostname}: {e}");
                }
                let ips = ips.unwrap_or_default();
                self.client_manager.set_dns_ips(handle, ips);
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    fn sync_frontend(&mut self) {
        self.enumerate();
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::PortChanged(
            self.port,
            self.port_error.clone(),
        ));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
        self.notify_frontend(FrontendEvent::TrustedAddresses(
            self.trusted_address_strings(),
        ));
        self.notify_frontend(FrontendEvent::AddressRules(self.address_rule_views()));
        self.notify_frontend(FrontendEvent::ClipboardStatus(
            self.clipboard_status.clone(),
        ));
        let diagnostics = self.diagnostics();
        self.notify_frontend(FrontendEvent::Diagnostics(diagnostics));
        let pairing_active = self
            .pairing_until
            .read()
            .expect("lock")
            .as_ref()
            .is_some_and(PairingWindow::is_open);
        self.notify_frontend(FrontendEvent::PairingActive(pairing_active));
        self.notify_frontend(FrontendEvent::DragAcross(self.config.drag_across()));
        self.notify_frontend(FrontendEvent::LocalDisplays(self.local_displays.clone()));
        self.notify_frontend(FrontendEvent::KeepWifiAwake(self.config.keep_wifi_awake()));
        self.notify_frontend(FrontendEvent::WindowsPointerAcceleration(
            self.config.windows_pointer_acceleration(),
        ));
        self.broadcast_devices();
        self.broadcast_pending();
    }

    fn handle_clipboard_status(&mut self, status: ClipboardStatus) {
        merge_clipboard_status(
            &mut self.clipboard_status,
            status,
            self.clipboard_enabled.get(),
        );
        self.notify_frontend(FrontendEvent::ClipboardStatus(
            self.clipboard_status.clone(),
        ));
    }

    fn set_clipboard_enabled(&mut self, enabled: bool) {
        self.clipboard_enabled.set(enabled);
        self.clipboard_status.enabled = enabled;
        if !enabled {
            self.clipboard_status.last_error = None;
        }
        self.config.set_clipboard_enabled(enabled);
        self.notify_frontend(FrontendEvent::ClipboardStatus(
            self.clipboard_status.clone(),
        ));
        self.save_config();
    }

    /// Runtime information used by the frontend and `lan-mouse doctor`.
    /// Read the local lock state and tell the peers when the user changed it.
    fn poll_locks(&mut self) {
        let observed = match &self.lock_reader {
            Some(reader) => reader(),
            None => crate::lock_sync::read_local(),
        };
        let Some(observed) = observed else {
            return;
        };
        if let Some(locks) = self.lock_sync.observe_local(observed, Instant::now()) {
            log::info!(
                "keyboard locks changed locally (caps={}, num={}); syncing peers",
                locks.on & lan_mouse_proto::lock_bits::CAPS != 0,
                locks.on & lan_mouse_proto::lock_bits::NUM != 0
            );
            for handle in self.client_manager.registered_clients() {
                self.send_locks_to(handle, locks);
            }
        }
    }

    /// Send the lock state to one peer, over the outgoing connection when
    /// there is one, otherwise as a reply on its incoming session. Peers that
    /// did not advertise lock sync are skipped (legacy peers close the
    /// connection on an unknown event).
    fn send_locks_to(&self, handle: ClientHandle, locks: crate::lock_sync::Locks) {
        let Some((_, state)) = self.client_manager.get_state(handle) else {
            return;
        };
        if state.active_addr.is_some() {
            self.capture.send_locks(handle, locks);
            return;
        }
        let Some(addr) = state.incoming_addr else {
            return;
        };
        let supported = self
            .incoming_peer_caps
            .read()
            .expect("lock")
            .get(&addr)
            .is_some_and(|caps| caps & lan_mouse_proto::capabilities::LOCK_SYNC != 0);
        if supported {
            self.emulation.send_locks(addr, locks);
        }
    }

    /// A peer is connected when either half of its link is up.
    fn connected_links(&self) -> HashSet<ClientHandle> {
        self.client_manager
            .get_client_states()
            .into_iter()
            .filter(|(_, _, state)| state.active_addr.is_some() || state.incoming_addr.is_some())
            .map(|(handle, _, _)| handle)
            .collect()
    }

    fn link_fields(&self, handle: ClientHandle) -> serde_json::Value {
        let Some((config, state)) = self.client_manager.get_state(handle) else {
            return serde_json::json!({ "client": handle });
        };
        serde_json::json!({
            "client": handle,
            "peer": config.hostname,
            "outgoing": state.active_addr.map(|a| a.to_string()),
            "incoming": state.incoming_addr.map(|a| a.to_string()),
            "peer_version": state.peer_app_version.map(|v| v.to_string()),
        })
    }

    /// Record links coming up and going down.
    fn note_link_changes(&mut self) {
        let now = self.connected_links();
        for &handle in now.difference(&self.logged_links) {
            crate::conn_log::record("link.up", self.link_fields(handle));
        }
        for &handle in self.logged_links.difference(&now) {
            crate::conn_log::record("link.down", self.link_fields(handle));
        }
        self.logged_links = now;
    }

    /// Snapshot of every live link (latency, loss, input cadence) and of this
    /// PC's network (Wi-Fi signal, tuning), while any link is up; and a
    /// `clock.jump` when the PC slept since the last snapshot.
    fn log_links(&mut self) {
        let (mono, wall) = (Instant::now(), std::time::SystemTime::now());
        if let Some((last_mono, last_wall)) = self.last_link_log {
            let mono_s = mono.saturating_duration_since(last_mono).as_secs_f64();
            let wall_s = wall
                .duration_since(last_wall)
                .map_or(0.0, |d| d.as_secs_f64());
            if wall_s - mono_s > 5.0 {
                crate::conn_log::record(
                    "clock.jump",
                    serde_json::json!({ "slept_s": (wall_s - mono_s).round() }),
                );
            }
        }
        self.last_link_log = Some((mono, wall));
        self.note_link_changes();
        if self.logged_links.is_empty() {
            return;
        }
        crate::conn_log::record(
            "host",
            serde_json::json!({
                "wifi": crate::net_tuning::wifi_snapshot(),
                "tuning": crate::net_tuning::summary(),
                "keep_wifi_awake": crate::latency::keep_awake(),
                "capture": format!("{:?}", self.capture_status),
                "emulation": format!("{:?}", self.emulation_status),
            }),
        );
        for handle in self.logged_links.clone() {
            let Some((_, state)) = self.client_manager.get_state(handle) else {
                continue;
            };
            let mut fields = self.link_fields(handle);
            fields["rtt_ms"] = serde_json::json!(state.rtt_ms);
            fields["jitter_ms"] = serde_json::json!(state.jitter_ms);
            fields["loss_percent"] = serde_json::json!(state.loss_percent);
            fields["latency"] = serde_json::to_value(state.latency).unwrap_or_default();
            crate::conn_log::record("link", fields);
        }
    }

    /// Pick up a new local monitor layout and send the layout to the peers.
    ///
    /// Sent on every tick, not only on change: a peer that connects later (or
    /// lost a datagram) gets it within one interval, and it is a few dozen
    /// bytes.
    fn share_displays(&mut self) {
        let displays = crate::edge_map::local_displays();
        if displays != self.local_displays {
            self.local_displays = displays;
            self.display_generation = self.display_generation.wrapping_add(1);
            self.notify_frontend(FrontendEvent::LocalDisplays(self.local_displays.clone()));
            for handle in self.client_manager.registered_clients() {
                self.refresh_edge_map(handle);
            }
        }
        let displays =
            crate::edge_map::display_events(self.display_generation, &self.local_displays);
        for handle in self.client_manager.registered_clients() {
            if !displays.is_empty() {
                self.send_extension(
                    handle,
                    lan_mouse_proto::capabilities::DISPLAY_LAYOUT,
                    displays.clone(),
                );
            }
            // Repeated like the layout, so a peer that was offline when the
            // user moved it catches up once it connects.
            if let Some(placement) = self.placement(handle) {
                self.send_extension(
                    handle,
                    lan_mouse_proto::capabilities::PLACEMENT_SYNC,
                    vec![placement.to_event()],
                );
            }
        }
    }

    /// Send extension events to a peer that advertised `capability`, over
    /// the outgoing connection when there is one, otherwise as replies on
    /// its incoming session.
    fn send_extension(&self, handle: ClientHandle, capability: u32, events: Vec<ProtoEvent>) {
        let Some((_, state)) = self.client_manager.get_state(handle) else {
            return;
        };
        if state.active_addr.is_some() {
            self.capture.send_events(handle, capability, events);
            return;
        }
        let Some(addr) = state.incoming_addr else {
            return;
        };
        let supported = self
            .incoming_peer_caps
            .read()
            .expect("lock")
            .get(&addr)
            .is_some_and(|caps| caps & capability != 0);
        if supported {
            self.emulation.send_events(addr, events);
        }
    }

    /// Where this PC placed `handle`, when the user ever set it.
    fn placement(&self, handle: ClientHandle) -> Option<crate::edge_map::Placement> {
        let (config, _) = self.client_manager.get_state(handle)?;
        Some(crate::edge_map::Placement {
            pos: config.pos,
            mapping: config.edge_mapping,
            changed_at: config.placement_changed_at?,
        })
    }

    /// The user just placed `handle`: stamp it, so this placement wins over
    /// the peer's older one, and tell the peer right away.
    fn placement_changed(&mut self, handle: ClientHandle) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        self.client_manager
            .set_placement_changed_at(handle, Some(now));
        if let Some(placement) = self.placement(handle) {
            self.send_extension(
                handle,
                lan_mouse_proto::capabilities::PLACEMENT_SYNC,
                vec![placement.to_event()],
            );
        }
    }

    /// The peer said where it placed this PC. When that is newer than our
    /// own placement of it, adopt it mirrored (the opposite side), so the two
    /// PCs always complement each other.
    fn apply_peer_placement(
        &mut self,
        handle: ClientHandle,
        placement: crate::edge_map::Placement,
    ) {
        let mirrored = placement.mirrored();
        let handles = match self.client_manager.fingerprint(handle) {
            Some(fingerprint) => self
                .client_manager
                .all_handles_for_fingerprint(&fingerprint),
            None => vec![handle],
        };
        let mut changed = false;
        for h in handles {
            let Some((config, _)) = self.client_manager.get_state(h) else {
                continue;
            };
            if config
                .placement_changed_at
                .is_some_and(|ours| ours >= placement.changed_at)
            {
                continue;
            }
            log::info!(
                "client {h}: the other PC placed this one {}; placing it {} ({:?})",
                placement.pos,
                mirrored.pos,
                mirrored.mapping
            );
            self.client_manager
                .set_placement_changed_at(h, Some(placement.changed_at));
            self.client_manager.set_edge_mapping(h, mirrored.mapping);
            if config.pos != mirrored.pos {
                self.update_pos(h, mirrored.pos);
            }
            self.refresh_edge_map(h);
            self.broadcast_client(h);
            changed = true;
        }
        if changed {
            self.save_config();
        }
    }

    /// A part of a peer's monitor layout arrived. The layout belongs to the
    /// PC, so every client entry of the same certificate gets it.
    fn add_peer_display(&mut self, handle: ClientHandle, part: crate::edge_map::DisplayPart) {
        let Some(displays) = self.peer_layouts.entry(handle).or_default().add(part) else {
            return;
        };
        let handles = match self.client_manager.fingerprint(handle) {
            Some(fingerprint) => self
                .client_manager
                .all_handles_for_fingerprint(&fingerprint),
            None => vec![handle],
        };
        for h in handles {
            if self.client_manager.set_peer_displays(h, displays.clone()) {
                log::info!("client {h}: peer desktop layout {displays:?}");
                self.refresh_edge_map(h);
                self.broadcast_client(h);
            }
        }
    }

    /// Tell the capture how crossings towards `handle` map onto its edge.
    fn refresh_edge_map(&self, handle: ClientHandle) {
        let Some((config, state)) = self.client_manager.get_state(handle) else {
            return;
        };
        let map = crate::edge_map::LiteralEdge::new(
            config.edge_mapping,
            config.pos,
            &self.local_displays,
            &state.peer_displays,
        );
        self.capture.set_edge_map(handle, map);
    }

    /// A peer reported its lock state: toggle the local locks that differ.
    fn apply_remote_locks(&mut self, locks: crate::lock_sync::Locks, from: &str) {
        // Compare with the state of right now. On GNOME a captured lock key
        // toggles the controlling PC too, so this PC gets the key and then the
        // new state: against a reading from before the key it would toggle
        // twice.
        self.poll_locks();
        let now = Instant::now();
        let keys = self.lock_sync.on_remote(locks, now);
        if keys.is_empty() {
            return;
        }
        log::info!("syncing keyboard locks from {from}: injecting keys {keys:?}");
        // The capture must not forward the injected key back to the peer. The
        // Windows hook recognizes the injected key itself: there the window
        // would only lose a lock key the user really pressed.
        if !cfg!(windows) {
            self.capture
                .suppress_lock_keys(now + crate::lock_sync::INJECTED_KEY_SUPPRESS);
        }
        self.emulation.tap_keys(keys);
    }

    /// Write a diagnostic report of this PC next to the audit log.
    fn diagnostic_report(&self) -> std::io::Result<std::path::PathBuf> {
        let (text, stamp) = self.diagnostic_report_text();
        crate::diagnostic_report::write(&self.reports_dir(), &stamp, &text)
    }

    /// Where reports (this PC's and the ones fetched from peers) are saved.
    fn reports_dir(&self) -> std::path::PathBuf {
        self.audit
            .path()
            .parent()
            .map(|parent| parent.join("reports"))
            .unwrap_or_else(|| std::env::temp_dir().join("lan-mouse-reports"))
    }

    /// This PC's diagnostic report and the stamp for its file name.
    fn diagnostic_report_text(&self) -> (String, String) {
        use crate::diagnostic_report::{ReportInput, build, utc_stamp};
        fn json<T: serde::Serialize>(value: &T) -> String {
            serde_json::to_string_pretty(value).unwrap_or_else(|e| format!("<{e}>"))
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let (generated_at, file_stamp) = utc_stamp(now);
        let links = self
            .client_manager
            .get_client_states()
            .into_iter()
            .map(|(handle, config, state)| {
                format!(
                    "client {handle}\nconfig: {}\nstate: {}",
                    json(&config),
                    json(&state)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        // only Linux adds the cursor extension's section below
        #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
        let mut sections = vec![
            ("Service".to_string(), json(&self.diagnostics())),
            ("Links".to_string(), links),
            ("Devices".to_string(), json(&self.device_snapshot())),
            (
                "Address rules".to_string(),
                json(&self.address_rule_views()),
            ),
            (
                "Configuration".to_string(),
                std::fs::read_to_string(self.config.config_path())
                    .unwrap_or_else(|e| format!("could not read the config file: {e}")),
            ),
            (
                format!(
                    "Connection log (end, {})",
                    crate::conn_log::path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "off".into())
                ),
                crate::conn_log::tail(REPORT_CONN_LOG_BYTES),
            ),
            (
                format!(
                    "Service log (end, {})",
                    crate::service_log::path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "off".into())
                ),
                crate::service_log::tail(REPORT_SERVICE_LOG_BYTES),
            ),
        ];
        #[cfg(target_os = "linux")]
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let dir = std::path::PathBuf::from(runtime).join("lan-mouse");
            let read =
                |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_else(|_| "-".into());
            sections.push((
                "GNOME cursor extension".to_string(),
                format!(
                    "loaded version: {}\nstatus: {}",
                    read("cursor-extension-loaded").trim(),
                    read("cursor-extension-status").trim()
                ),
            ));
        }
        let input = ReportInput {
            generated_at,
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            commit: String::from_utf8_lossy(&crate::config::local_commit()).into_owned(),
            os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            host: hostname::get()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_default(),
            sections,
            tails: vec![
                ReportInput::trace_tail(crate::handoff_trace::trace_path()),
                ReportInput::audit_tail(self.audit.path().to_path_buf()),
            ],
        };
        (build(&input), file_stamp)
    }

    /// Write this PC's report and ask every connected PC that supports it
    /// for its logs; each answer arrives as a `PeerReport`.
    fn collect_logs(&mut self) {
        match self.diagnostic_report() {
            Ok(path) => {
                log::info!("diagnostic report written to {}", path.display());
                self.notify_frontend(FrontendEvent::DiagnosticReport(path.display().to_string()));
            }
            Err(e) => self.notify_frontend(FrontendEvent::Error(format!(
                "could not write the diagnostic report: {e}"
            ))),
        }
        self.log_request_serial = self.log_request_serial.wrapping_add(1);
        let request = ProtoEvent::LogRequest {
            serial: self.log_request_serial,
        };
        for handle in self.connected_links() {
            log::info!("asking client {handle} for its logs");
            self.send_extension(
                handle,
                lan_mouse_proto::capabilities::LOG_SHARE,
                vec![request],
            );
        }
    }

    /// Answer a log request: this PC's report and connection log, back the
    /// way the request came.
    fn send_logs(&mut self, route: crate::log_share::Route) {
        let (text, _) = self.diagnostic_report_text();
        let out = self.log_share.send(route, &text, Instant::now());
        self.send_log_frames(out);
    }

    fn send_log_frames(&self, out: crate::log_share::Outbox) {
        for item in out {
            self.log_out_tx.send(item).ok().unwrap_or_default();
        }
    }

    fn on_log_frame(
        &mut self,
        route: crate::log_share::Route,
        frame: lan_mouse_proto::clipboard::ClipboardFrame,
    ) {
        let (out, done) = self.log_share.on_frame(route, frame, Instant::now());
        self.send_log_frames(out);
        let Some(text) = done else {
            return;
        };
        let handle = match route {
            crate::log_share::Route::Outgoing(handle) => Some(handle),
            crate::log_share::Route::Incoming(addr) => self.client_for_incoming(addr),
        };
        let peer = handle
            .and_then(|h| self.client_manager.get_hostname(h))
            .unwrap_or_else(|| "peer".to_string());
        let safe: String = peer
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let (_, stamp) = crate::diagnostic_report::utc_stamp(now);
        let dir = self.reports_dir();
        let path = dir.join(format!("lan-mouse-peer-{safe}-{stamp}.txt"));
        match std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, text)) {
            Ok(()) => {
                log::info!("logs of {peer} saved to {}", path.display());
                self.notify_frontend(FrontendEvent::PeerReport {
                    peer,
                    path: path.display().to_string(),
                });
            }
            Err(e) => self.notify_frontend(FrontendEvent::Error(format!(
                "could not save the logs of {peer}: {e}"
            ))),
        }
    }

    pub(crate) fn diagnostics(&self) -> Diagnostics {
        Diagnostics {
            capture_backend: self.capture.backend().map(|b| b.to_string()),
            emulation_backend: self.emulation.backend().map(|b| b.to_string()),
            session_type: std::env::var("XDG_SESSION_TYPE").ok(),
            desktop: std::env::var("XDG_CURRENT_DESKTOP").ok(),
            port: self.port,
            proto_version: PROTO_VERSION,
            capabilities: CAPABILITIES,
            clipboard_backend: self.clipboard_status.backend.clone(),
            clipboard_enabled: self.clipboard_status.enabled,
            last_connection_error: self
                .client_manager
                .get_client_states()
                .iter()
                .find_map(|(_, _, state)| state.last_error.clone()),
            network_tuning: Some(crate::net_tuning::summary()),
        }
    }

    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    /// Ask the peer that is driving us to release its capture because the
    /// remote pointer was pushed past `pos` (the edge it originally entered
    /// through). This is the return hand-off: without it the peer keeps the
    /// local pointer grabbed on its side of the shared edge.
    fn request_return(&mut self, pos: Position, along: Option<f32>) {
        let incoming: Vec<(SocketAddr, Position)> = self
            .incoming_conn_info
            .values()
            .map(|incoming| (incoming.addr, incoming.pos))
            .collect();
        let targets = return_targets(&incoming, pos);
        if let Some(addr) = targets.fallback {
            log::warn!(
                "return hand-off through {pos:?} did not match the live edge; using the only incoming session {addr}"
            );
            log::info!("handing control back: remote pointer left through {pos:?} ({addr})");
            self.request_handoff(addr, along);
            return;
        }
        if targets.matching.is_empty() {
            log::debug!("return hand-off through {pos:?}, but no incoming session matches it");
            return;
        }
        for addr in targets.matching {
            log::info!("handing control back: remote pointer left through {pos:?} ({addr})");
            self.request_handoff(addr, along);
        }
    }

    /// Ask the peer at addr to release its capture, retrying until it
    /// confirms with Leave (see ReturnHandoff).
    fn request_handoff(&mut self, addr: SocketAddr, along: Option<f32>) {
        let caps = self
            .incoming_peer_caps
            .read()
            .expect("lock")
            .get(&addr)
            .copied();
        let supported =
            caps.is_some_and(|caps| caps & lan_mouse_proto::capabilities::RETURN_COORDINATE != 0);
        let along = supported.then_some(along).flatten();
        log::info!(
            "handoff: return request to {addr}: supported={supported} along={along:?} caps={caps:?}"
        );
        let serial = self.next_return_serial();
        self.return_requests
            .request(addr, serial, along, Instant::now());
        // DTLS application data is not retransmitted, so a single lost request
        // stalls the hand-off until the retry timer. Send the first request
        // twice: the peer answers both copies with the same `Leave(serial)`
        // confirmation (the serial makes the request idempotent), so an
        // isolated packet loss costs nothing visible.
        self.emulation.send_leave_request(addr, serial, along);
        self.emulation.send_leave_request(addr, serial, along);
    }

    fn next_return_serial(&mut self) -> u32 {
        // 0 is reserved for "plain release confirmation" (what peers have always
        // sent); a non-zero serial marks a retried request.
        self.return_serial = self.return_serial.wrapping_add(1);
        if self.return_serial == 0 {
            self.return_serial = 1;
        }
        self.return_serial
    }

    /// Retry return hand-offs that the peer has not confirmed yet, and clean up
    /// the ones that exhausted their retry budget.
    fn retry_return_requests(&mut self) {
        let due = self.return_requests.due(Instant::now());
        for (addr, serial, along) in due {
            if !self.incoming_conns.contains(&addr) {
                self.return_requests.forget(addr);
                continue;
            }
            log::debug!("retrying return hand-off request to {addr} (serial {serial})");
            self.emulation.send_leave_request(addr, serial, along);
        }
        for addr in self.return_requests.take_exhausted() {
            self.abort_return_handoff(addr);
        }
    }

    /// Stop a return hand-off that the peer never confirmed.
    ///
    /// A v0.2.4 peer only sends `Leave` while it still holds an active capture,
    /// so if its single `Leave(0)` confirmation was lost it cannot answer a
    /// retried request. Retry exhaustion must not leave the remote-control
    /// suppression latched (stuck cursor): terminate the relationship the same
    /// way the silence timeout does, by closing the incoming session so the
    /// peer's watchdog resets its capture. The resulting `Disconnected` event
    /// repeats this cleanup idempotently.
    ///
    /// Deliberately not just `set_remote_peer(None)`: re-enabling local capture
    /// while the peer might still hold the grab is the documented feedback-loop
    /// risk.
    fn abort_return_handoff(&mut self, addr: SocketAddr) {
        log::warn!(
            "return hand-off to {addr} unanswered after {RETURN_MAX_ATTEMPTS} tries; \
             closing the incoming session to avoid a stuck cursor"
        );
        // Close the incoming session WITHOUT the explicit-disconnect signal:
        // a forced "user disconnect" (AuthRevoke) makes the peer deactivate the
        // device until someone re-enables it manually, which is far worse than
        // the stuck-cursor case this recovers from. The peer's own watchdog
        // resets its capture when the session goes away.
        self.emulation.close_session(addr);
        // The emulation backend must stop absolute tracking for this peer too,
        // otherwise a stale tracker could keep firing return requests.
        self.emulation.remote_leave();
        // Do not depend on the asynchronous Closed/Disconnected round-trip
        // for the local suppression: if that event were lost too, the cursor
        // would stay stuck, which is exactly the bug being fixed here.
        if self.remove_incoming(addr).is_some() {
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
        }
        if self.incoming_conns.is_empty() {
            self.capture.set_remote_peer(None);
        }
    }

    /// The peer released its capture (``ProtoEvent::Leave``).
    ///
    /// Drop its incoming capture zone(s) and clear the remote-control
    /// suppression once no connection is driving this machine. Keeping the
    /// zone around used to leave the local capture disabled after the first
    /// hand-off, especially when a duplicate IPv4/IPv6 session for the same
    /// peer was still registered.
    fn peer_released(&mut self, addr: SocketAddr, fingerprint: &str) {
        log::info!("peer at {addr} released its capture (return hand-off)");
        self.remove_incoming(addr);
        if !fingerprint.is_empty() {
            let stale: Vec<SocketAddr> = self
                .incoming_conn_info
                .values()
                .filter(|incoming| incoming.fingerprint == fingerprint)
                .map(|incoming| incoming.addr)
                .collect();
            for stale_addr in stale {
                self.remove_incoming(stale_addr);
            }
        }
        if self.incoming_conns.is_empty() {
            self.capture.set_remote_peer(None);
            if !self.cursor_hide.is_outgoing_active() {
                // The remote pointer left this screen at the edge. Park the
                // local cursor there until the user moves the mouse or the
                // peer enters again.
                self.cursor_hide.park();
            }
        }
    }

    fn add_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        // One logical peer must hold at most one incoming transport. A peer
        // that switches between IPv4 and IPv6 (or a reconnect racing the old
        // session) used to leave two capture zones behind; the stale one kept
        // `remote_active` latched so the local capture stayed suppressed and
        // the cursor was trapped on the peer's screen.
        let superseded: Vec<(ClientHandle, SocketAddr)> = self
            .incoming_conn_info
            .iter()
            .filter(|(_, incoming)| {
                incoming.addr == addr
                    || (!fingerprint.is_empty() && incoming.fingerprint == fingerprint)
            })
            .map(|(handle, incoming)| (*handle, incoming.addr))
            .collect();
        for (handle, stale_addr) in superseded {
            self.capture.destroy(handle);
            self.incoming_conn_info.remove(&handle);
            if stale_addr != addr {
                log::info!(
                    "replacing stale incoming transport {stale_addr} of {fingerprint} with {addr}"
                );
                self.incoming_conns.remove(&stale_addr);
                self.notify_frontend(FrontendEvent::IncomingDisconnected(stale_addr));
            }
        }

        let handle = Self::ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        self.capture.create(handle, pos, CaptureType::EnterOnly);
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
            },
        );
    }

    fn update_incoming(&mut self, addr: SocketAddr, pos: Position, fingerprint: String) {
        let incoming = self
            .incoming_conn_info
            .iter_mut()
            .find(|(_, i)| i.addr == addr)
            .map(|(_, i)| i)
            .expect("no such client");
        let mut changed = false;
        if incoming.fingerprint != fingerprint {
            incoming.fingerprint = fingerprint.clone();
            changed = true;
        }
        if incoming.pos != pos {
            incoming.pos = pos;
            changed = true;
        }
        if changed {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone());
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        self.return_requests.forget(addr);
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        // Keep the peer capabilities for the lifetime of the transport: a
        // return hand-off removes the incoming capture zone but does not
        // trigger a new Hello. Dropping the caps there made every hand-off
        // after the first fall back to plain Leave, losing the return
        // coordinate. Entries are removed when the transport disconnects.
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    /// Identity allowlist derived from the devices whose incoming direction
    /// is enabled. This is what the listener's certificate verifier checks.
    fn authorized_map(devices: &RwLock<DeviceStore>) -> HashMap<String, String> {
        devices
            .read()
            .expect("lock")
            .devices()
            .filter(|device| device.incoming.allowed)
            .map(|device| (device.fingerprint.clone(), device.name.clone()))
            .collect()
    }

    /// Re-derive the listener-facing maps from the device store and notify.
    fn refresh_maps(&mut self) {
        let authorized = Self::authorized_map(&self.devices);
        *self.authorized_keys.write().expect("lock") = authorized.clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(authorized));
    }

    fn device_snapshot(&self) -> Vec<DeviceView> {
        let store = self.devices.read().expect("lock");
        let mut devices = store
            .devices()
            .map(|device| {
                let link = self
                    .client_manager
                    .find_by_fingerprint(&device.fingerprint)
                    .and_then(|handle| {
                        let (config, state) = self.client_manager.get_state(handle)?;
                        Some((config, state))
                    });
                let incoming_session = self
                    .incoming_conn_info
                    .values()
                    .any(|incoming| incoming.fingerprint == device.fingerprint);
                let (position, addresses, port, active, connected) = match link {
                    Some((config, state)) => (
                        config.pos,
                        config.fix_ips.to_vec(),
                        config.port,
                        state.active,
                        state.alive || state.incoming_addr.is_some() || incoming_session,
                    ),
                    None => (
                        Position::Left,
                        Vec::new(),
                        lan_mouse_ipc::DEFAULT_PORT,
                        false,
                        incoming_session,
                    ),
                };
                DeviceView {
                    fingerprint: device.fingerprint.clone(),
                    name: device.name.clone(),
                    position,
                    addresses,
                    port,
                    incoming: device.incoming,
                    outgoing: device.outgoing,
                    active,
                    connected,
                    source: device.source.as_str().to_string(),
                }
            })
            .collect::<Vec<_>>();
        devices.sort_by_key(|device| device.name.to_lowercase());
        devices
    }

    fn broadcast_devices(&mut self) {
        let devices = self.device_snapshot();
        self.notify_frontend(FrontendEvent::Devices(devices));
    }

    fn broadcast_pending(&mut self) {
        let mut pending: Vec<PendingView> = self.devices.write().expect("lock").pending_views();
        for view in pending.iter_mut() {
            view.sas = crypto::sas_code(&self.public_key_fingerprint, &view.fingerprint);
        }
        self.notify_frontend(FrontendEvent::PendingRequests(pending));
    }

    /// Register a device if it is not known yet; keeps the existing record
    /// (name, policies) otherwise. Returns `true` when it was created.
    fn ensure_device(
        &mut self,
        fingerprint: &str,
        name: String,
        source: DeviceSource,
        incoming: DirectionPolicy,
        outgoing: DirectionPolicy,
    ) -> bool {
        let mut store = self.devices.write().expect("lock");
        if store.is_known(fingerprint) {
            return false;
        }
        let name = if name.trim().is_empty() {
            fingerprint.to_string()
        } else {
            name
        };
        store.put(Device {
            fingerprint: fingerprint.to_string(),
            name,
            incoming,
            outgoing,
            source,
        });
        true
    }

    fn disconnect_fingerprint(&mut self, fingerprint: &str) {
        let live: Vec<SocketAddr> = self
            .incoming_conn_info
            .values()
            .filter(|incoming| incoming.fingerprint == fingerprint)
            .map(|incoming| incoming.addr)
            .collect();
        for addr in live {
            self.emulation.disconnect(addr);
        }
        // Sessions that never registered a capture zone are not in
        // incoming_conn_info; close them by identity too, otherwise a revoke or
        // deny of a connected peer leaves its DTLS session alive (the peer
        // keeps its client active and its cursor captured).
        self.emulation.disconnect_fingerprint(fingerprint);
    }

    /// Push the outgoing policy of a device to the capture task and stop the
    /// link if the direction was revoked.
    fn apply_outgoing_policy(&mut self, fingerprint: &str) {
        let policy = match self.devices.read().expect("lock").device(fingerprint) {
            Some(device) => device.outgoing,
            // A link whose fingerprint was learned but whose client still has
            // no device record keeps the legacy permissive behavior.
            None => return,
        };
        let Some(handle) = self.client_manager.find_by_fingerprint(fingerprint) else {
            return;
        };
        self.capture.set_outgoing_caps(handle, policy.capabilities);
        if self.client_manager.is_active(handle) && !policy.grants_anything() {
            log::info!("deactivating client {handle}: outgoing direction revoked");
            self.deactivate_client(handle);
        }
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        let Some(fingerprint) = crypto::normalize_fingerprint(&fp) else {
            log::warn!("ignoring malformed fingerprint `{fp}`");
            self.notify_frontend(FrontendEvent::Error(format!("invalid fingerprint: {fp}")));
            return;
        };
        // An explicit authorization is the user allowing this identity again.
        self.allow_device_reconnect(&fingerprint);
        let audit_name = if desc.trim().is_empty() {
            fingerprint.clone()
        } else {
            desc.clone()
        };
        {
            let mut store = self.devices.write().expect("lock");
            match store.device_mut(&fingerprint) {
                Some(device) => {
                    // An explicit authorization grants full incoming access.
                    device.incoming = DirectionPolicy::allow_all();
                    if !desc.trim().is_empty() {
                        device.name = desc;
                    }
                }
                None => {
                    let name = if desc.trim().is_empty() {
                        fingerprint.clone()
                    } else {
                        desc
                    };
                    store.put(Device::new(fingerprint.clone(), name));
                }
            }
        }
        self.refresh_maps();
        self.audit.event(
            "grant_created",
            Some(&fingerprint),
            Some(&audit_name),
            None,
            Some("source=manual"),
        );
        self.broadcast_devices();
    }

    fn remove_authorized_key(&mut self, fp: String) {
        self.revoke_device(fp, true);
    }

    fn set_device_policy(
        &mut self,
        fingerprint: String,
        incoming: DirectionPolicy,
        outgoing: DirectionPolicy,
    ) {
        let Some(fingerprint) = crypto::normalize_fingerprint(&fingerprint) else {
            self.notify_frontend(FrontendEvent::Error(format!(
                "invalid fingerprint: {fingerprint}"
            )));
            return;
        };
        // Setting a policy is the user explicitly allowing the device again:
        // lift the post-disconnect reconnect block (and grant handshake budget).
        self.allow_device_reconnect(&fingerprint);
        {
            let mut store = self.devices.write().expect("lock");
            if store.device(&fingerprint).is_none() {
                let name = self
                    .client_manager
                    .find_by_fingerprint(&fingerprint)
                    .and_then(|handle| self.client_manager.get_state(handle))
                    .and_then(|(config, _)| config.hostname)
                    .unwrap_or_else(|| fingerprint.clone());
                store.put(Device {
                    fingerprint: fingerprint.clone(),
                    name,
                    incoming: DirectionPolicy::allow_all(),
                    outgoing: DirectionPolicy::allow_all(),
                    source: DeviceSource::Manual,
                });
            }
            store.set_policy(&fingerprint, incoming, outgoing);
        }
        log::info!(
            "device {fingerprint}: incoming={} [{}], outgoing={} [{}]",
            incoming.allowed,
            incoming.capabilities.summary(),
            outgoing.allowed,
            outgoing.capabilities.summary()
        );
        self.refresh_maps();
        self.audit.event(
            "grant_updated",
            Some(&fingerprint),
            self.devices.read().expect("lock").name_of(&fingerprint),
            None,
            Some(&format!(
                "incoming={} [{}] outgoing={} [{}]",
                incoming.allowed,
                incoming.capabilities.summary(),
                outgoing.allowed,
                outgoing.capabilities.summary()
            )),
        );
        if !incoming.allowed {
            self.disconnect_fingerprint(&fingerprint);
        }
        self.apply_outgoing_policy(&fingerprint);
        self.save_config();
        self.broadcast_devices();
    }

    fn rename_device(&mut self, fingerprint: String, name: String) {
        let Some(fingerprint) = crypto::normalize_fingerprint(&fingerprint) else {
            self.notify_frontend(FrontendEvent::Error(format!(
                "invalid fingerprint: {fingerprint}"
            )));
            return;
        };
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        if !self
            .devices
            .write()
            .expect("lock")
            .rename(&fingerprint, name.clone())
        {
            return;
        }
        // Keep the link display in sync with the device name.
        if let Some(handle) = self.client_manager.find_by_fingerprint(&fingerprint) {
            self.update_hostname(handle, Some(name));
        }
        self.refresh_maps();
        self.save_config();
        self.broadcast_devices();
    }

    /// Revoke a device: forget its identity, deny the fingerprint and drop
    /// live sessions. The outgoing link is kept (deactivated) so it can be
    /// re-authorized without retyping the address.
    fn revoke_device(&mut self, fp: String, disconnect: bool) {
        let Some(fingerprint) = crypto::normalize_fingerprint(&fp) else {
            log::warn!("ignoring malformed fingerprint `{fp}`");
            return;
        };
        self.devices
            .write()
            .expect("lock")
            .deny(fingerprint.clone());
        self.devices
            .write()
            .expect("lock")
            .pending_remove(&fingerprint);
        self.refresh_maps();
        if disconnect {
            self.disconnect_fingerprint(&fingerprint);
        }
        if let Some(handle) = self.client_manager.find_by_fingerprint(&fingerprint) {
            self.deactivate_client(handle);
        }
        self.audit.event(
            "revoke",
            Some(&fingerprint),
            None,
            None,
            Some(if disconnect {
                "reason=user disconnect=true"
            } else {
                "reason=user"
            }),
        );
        self.save_config();
        self.broadcast_devices();
        self.broadcast_pending();
        log::info!("revoked device {fingerprint}");
    }

    /// Deny a device for `expires_in` seconds (`None` = permanent).
    fn deny_device(&mut self, fp: String, expires_in: Option<u64>) {
        let Some(fingerprint) = crypto::normalize_fingerprint(&fp) else {
            self.notify_frontend(FrontendEvent::Error(format!("invalid fingerprint: {fp}")));
            return;
        };
        let expires = expires_in.map(|seconds| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .saturating_add(seconds)
        });
        self.devices.write().expect("lock").deny_until(
            fingerprint.clone(),
            expires,
            Some("user".to_string()),
        );
        self.refresh_maps();
        self.disconnect_fingerprint(&fingerprint);
        if let Some(handle) = self.client_manager.find_by_fingerprint(&fingerprint) {
            self.deactivate_client(handle);
        }
        self.audit.event(
            "deny",
            Some(&fingerprint),
            None,
            None,
            Some(&match expires {
                Some(expires) => format!("reason=user expires={expires}"),
                None => "reason=user".to_string(),
            }),
        );
        self.save_config();
        self.broadcast_devices();
        self.broadcast_pending();
        log::info!("denied device {fingerprint} (expires={expires:?})");
    }

    /// Grant a device for the current session only.
    ///
    /// The record is never persisted and is removed as soon as the peer
    /// disconnects, so the user is asked again next time.
    fn grant_session(
        &mut self,
        fp: String,
        name: Option<String>,
        position: Option<Position>,
        incoming: DirectionPolicy,
    ) {
        let Some(fingerprint) = crypto::normalize_fingerprint(&fp) else {
            self.notify_frontend(FrontendEvent::Error(format!("invalid fingerprint: {fp}")));
            return;
        };
        // An explicit allow is the user lifting a post-disconnect block.
        self.allow_device_reconnect(&fingerprint);
        let pending = self
            .devices
            .write()
            .expect("lock")
            .pending_remove(&fingerprint);
        self.connection_attempt_notifier.clear(&fingerprint);
        let name = name
            .filter(|name| !name.trim().is_empty())
            .or_else(|| pending.as_ref().and_then(|pending| pending.name.clone()))
            .unwrap_or_else(|| fingerprint.clone());
        self.devices.write().expect("lock").put_ephemeral(Device {
            fingerprint: fingerprint.clone(),
            name: name.clone(),
            incoming,
            // A session grant never configures outgoing control.
            outgoing: DirectionPolicy::deny(),
            source: DeviceSource::Manual,
        });
        self.refresh_maps();
        self.audit.event(
            "session_grant",
            Some(&fingerprint),
            Some(&name),
            pending
                .as_ref()
                .map(|pending| pending.addr.to_string())
                .as_deref(),
            Some(&format!(
                "incoming=[{}] outgoing=none",
                incoming.capabilities.summary()
            )),
        );
        let _ = position;
        // Session grants are not persisted, so save only rewrites the
        // persistent part of the config.
        self.save_config();
        self.broadcast_devices();
        self.broadcast_pending();
        log::info!("granted session access to {fingerprint} ({name})");
    }

    /// Drop the session-only grant of a device whose last session ended.
    fn expire_session_grant(&mut self, addr: SocketAddr, fingerprint: &str) {
        let removed = self
            .devices
            .write()
            .expect("lock")
            .remove_ephemeral(fingerprint);
        if !removed {
            return;
        }
        log::info!("session grant for {fingerprint} expired (peer disconnected)");
        self.audit.event(
            "session_grant_expired",
            Some(fingerprint),
            None,
            Some(&addr.to_string()),
            Some("reason=disconnected"),
        );
        self.refresh_maps();
        self.save_config();
        self.broadcast_devices();
    }

    fn respond_pending(
        &mut self,
        fingerprint: String,
        accept: bool,
        name: Option<String>,
        position: Option<Position>,
        incoming: Option<DirectionPolicy>,
        outgoing: Option<DirectionPolicy>,
    ) {
        let Some(fingerprint) = crypto::normalize_fingerprint(&fingerprint) else {
            self.notify_frontend(FrontendEvent::Error(format!(
                "invalid fingerprint: {fingerprint}"
            )));
            return;
        };
        let pending = self
            .devices
            .write()
            .expect("lock")
            .pending_remove(&fingerprint);
        let previous_fingerprint = pending
            .as_ref()
            .and_then(|pending| pending.previous_fingerprint.clone());
        if !accept {
            self.devices
                .write()
                .expect("lock")
                .deny(fingerprint.clone());
            self.audit.event(
                "deny",
                Some(&fingerprint),
                pending
                    .as_ref()
                    .and_then(|pending| pending.name.clone())
                    .as_deref(),
                pending
                    .as_ref()
                    .map(|pending| pending.addr.to_string())
                    .as_deref(),
                Some("source=manual"),
            );
            self.refresh_maps();
            // Denying a device also ends any live session and stops the
            // outgoing link instead of leaving it active.
            self.disconnect_fingerprint(&fingerprint);
            if let Some(handle) = self.client_manager.find_by_fingerprint(&fingerprint) {
                self.deactivate_client(handle);
            }
            self.save_config();
            self.broadcast_devices();
            self.broadcast_pending();
            log::info!("connection request from {fingerprint} denied");
            return;
        }

        let name = name
            .filter(|name| !name.trim().is_empty())
            .or_else(|| pending.as_ref().and_then(|pending| pending.name.clone()))
            .unwrap_or_else(|| fingerprint.clone());
        let incoming = incoming.unwrap_or_else(DirectionPolicy::allow_all);
        let outgoing = outgoing.unwrap_or_else(DirectionPolicy::allow_all);
        self.audit.event(
            "grant_created",
            Some(&fingerprint),
            Some(&name),
            pending
                .as_ref()
                .map(|pending| pending.addr.to_string())
                .as_deref(),
            Some(&format!(
                "source=manual incoming=[{}] outgoing=[{}]",
                incoming.capabilities.summary(),
                outgoing.capabilities.summary()
            )),
        );
        {
            let mut store = self.devices.write().expect("lock");
            store.put(Device {
                fingerprint: fingerprint.clone(),
                name: name.clone(),
                incoming,
                outgoing,
                source: DeviceSource::Manual,
            });
        }
        // Certificate rotation: accepting the new identity must not leave the
        // old one trusted/configured. Re-pin matching clients and revoke the
        // previous fingerprint so a stale certificate cannot reconnect.
        if let Some(previous) = previous_fingerprint {
            if previous == fingerprint {
                // Nothing to rotate; keep the normal approval path below.
            } else {
                self.devices.write().expect("lock").remove(&previous);
                self.authorized_keys
                    .write()
                    .expect("lock")
                    .remove(&previous);
                self.disconnect_fingerprint(&previous);
                for handle in self.client_manager.all_handles_for_fingerprint(&previous) {
                    self.deactivate_client_and_peer(handle, false);
                    self.client_manager
                        .set_fingerprint(handle, Some(fingerprint.clone()));
                    self.client_manager.set_hostname(handle, Some(name.clone()));
                    // approved by the user just now
                    self.client_manager.note_user_connect(handle);
                    self.activate_client(handle);
                    self.broadcast_client(handle);
                }
                self.audit.event(
                    "cert_rotated",
                    Some(&fingerprint),
                    Some(&name),
                    pending
                        .as_ref()
                        .map(|pending| pending.addr.to_string())
                        .as_deref(),
                    Some(&format!("previous={previous} action=revoke_old")),
                );
                log::info!("rotated device identity {previous} -> {fingerprint}");
            }
        }
        self.refresh_maps();
        // Only set up the reverse direction when it is actually allowed; the
        // peer connection then creates the link instead of it appearing
        // unconditionally.
        if outgoing.grants_anything() {
            self.pending_reverse.insert(
                fingerprint.clone(),
                (name, position.unwrap_or(Position::Left)),
            );
        }
        log::info!(
            "approved device {fingerprint}: incoming [{}], outgoing [{}]",
            incoming.capabilities.summary(),
            outgoing.capabilities.summary()
        );
        self.save_config();
        self.broadcast_devices();
        self.broadcast_pending();
    }

    fn enumerate(&mut self) {
        let clients = self
            .client_manager
            .get_client_states()
            .into_iter()
            .map(|(handle, config, mut state)| {
                state.auto_activated = self.auto_activated_clients.contains(&handle);
                (handle, config, state)
            })
            .collect();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    /// Address rule entries, rendered for the legacy address list event.
    fn trusted_address_strings(&self) -> Vec<String> {
        self.trusted_nets
            .read()
            .expect("lock")
            .iter()
            .map(|rule| rule.net.to_string())
            .collect()
    }

    /// Structured address rules with their permissions.
    fn address_rule_views(&self) -> Vec<AddressRuleView> {
        self.trusted_nets
            .read()
            .expect("lock")
            .iter()
            .map(|rule| AddressRuleView {
                address: rule.net.to_string(),
                incoming: rule.incoming,
                outgoing: rule.outgoing,
                broad: rule.net.is_broad(),
            })
            .collect()
    }

    fn broadcast_address_rules(&mut self) {
        self.notify_frontend(FrontendEvent::TrustedAddresses(
            self.trusted_address_strings(),
        ));
        self.notify_frontend(FrontendEvent::AddressRules(self.address_rule_views()));
    }

    /// Serialize the persistent permission policy for backup/transfer.
    fn export_policy(&mut self) {
        let rules = self.trusted_nets.read().expect("lock").clone();
        let bundle = self.devices.read().expect("lock").export_bundle(&rules);
        match serde_json::to_string_pretty(&bundle) {
            Ok(json) => {
                self.audit.event("policy_exported", None, None, None, None);
                self.notify_frontend(FrontendEvent::PolicyExport { json });
            }
            Err(e) => self.notify_frontend(FrontendEvent::Error(format!(
                "could not serialize policy: {e}"
            ))),
        }
    }

    /// Replace the permission policy from a JSON bundle.
    fn import_policy(&mut self, json: String) {
        let bundle: PolicyBundle = match serde_json::from_str(&json) {
            Ok(bundle) => bundle,
            Err(e) => {
                self.notify_frontend(FrontendEvent::Error(format!("invalid policy file: {e}")));
                return;
            }
        };
        let mut rules = self.trusted_nets.read().expect("lock").clone();
        let before = self.authorized_keys.read().expect("lock").clone();
        let result = self
            .devices
            .write()
            .expect("lock")
            .import_bundle(&bundle, &mut rules);
        match result {
            Ok(()) => {
                *self.trusted_nets.write().expect("lock") = rules;
                self.refresh_maps();
                self.enforce_replaced_policy(before.into_keys());
                self.audit.event(
                    "policy_imported",
                    None,
                    None,
                    None,
                    Some(&format!(
                        "devices={} rules={} denied={}",
                        bundle.devices.len(),
                        bundle.address_rules.len(),
                        bundle.denied.len()
                    )),
                );
                self.save_config();
                self.broadcast_devices();
                self.broadcast_address_rules();
                log::info!(
                    "imported policy: {} device(s), {} rule(s), {} denied",
                    bundle.devices.len(),
                    bundle.address_rules.len(),
                    bundle.denied.len()
                );
            }
            Err(e) => self.notify_frontend(FrontendEvent::Error(format!("invalid policy: {e}"))),
        }
    }

    /// Emit the most recent persisted audit entries, newest first.
    fn broadcast_history(&mut self, limit: u32) {
        let limit = limit.clamp(1, 500) as usize;
        let history = self
            .audit
            .recent(limit)
            .into_iter()
            .map(history_entry_from_record)
            .collect::<Vec<_>>();
        self.notify_frontend(FrontendEvent::ConnectionHistory(history));
        self.broadcast_pending();
    }

    /// Add an address rule (IP or CIDR) with explicit permissions.
    ///
    /// A device adopted through the rule gets exactly these permissions; the
    /// user can still narrow or revoke it per device afterwards.
    fn add_address_rule(
        &mut self,
        address: String,
        incoming: DirectionPolicy,
        outgoing: DirectionPolicy,
    ) {
        let address = address.trim().to_string();
        let Some(net) = crate::trusted::TrustedNet::parse(&address) else {
            log::warn!("ignoring invalid address rule `{address}`");
            self.notify_frontend(FrontendEvent::Error(format!(
                "invalid address rule: {address}"
            )));
            return;
        };
        if net.is_broad() {
            log::warn!(
                "address rule `{address}` is very broad: every certificate in it \
                 will be authorized without a prompt"
            );
            self.notify_frontend(FrontendEvent::Error(format!(
                "warning: address rule {address} is very broad"
            )));
        }
        {
            let mut rules = self.trusted_nets.write().expect("lock");
            if rules.iter().any(|rule| rule.net == net) {
                return;
            }
            rules.push(crate::trusted::AddressRule::new(net, incoming, outgoing));
        }
        let rules = self.trusted_nets.read().expect("lock").clone();
        self.config.set_address_rules(rules);
        self.audit.event(
            "address_rule_added",
            None,
            None,
            Some(&address),
            Some(&format!(
                "incoming=[{}] outgoing=[{}]",
                incoming.capabilities.summary(),
                outgoing.capabilities.summary()
            )),
        );
        log::info!(
            "address rule added: {address} (in [{}], out [{}])",
            incoming.capabilities.summary(),
            outgoing.capabilities.summary()
        );
        self.broadcast_address_rules();
    }

    /// Legacy request: add an address with full access.
    fn trust_address(&mut self, entry: String) {
        self.add_address_rule(
            entry,
            DirectionPolicy::allow_all(),
            DirectionPolicy::allow_all(),
        );
    }

    fn untrust_address(&mut self, entry: &str) {
        let entry = entry.trim();
        let Some(net) = crate::trusted::TrustedNet::parse(entry) else {
            self.notify_frontend(FrontendEvent::Error(format!(
                "invalid address rule: {entry}"
            )));
            return;
        };
        let before = self.trusted_nets.read().expect("lock").len();
        self.trusted_nets
            .write()
            .expect("lock")
            .retain(|rule| rule.net != net);
        if self.trusted_nets.read().expect("lock").len() == before {
            return;
        }
        let rules = self.trusted_nets.read().expect("lock").clone();
        self.config.set_address_rules(rules);
        self.audit
            .event("address_rule_removed", None, None, Some(entry), None);
        log::info!("address rule removed: {entry}");
        self.broadcast_address_rules();
    }

    /// Trust one new device for the next `seconds`, granting `incoming` and
    /// `outgoing` to whatever device is accepted.
    fn start_pairing(
        &mut self,
        seconds: u64,
        incoming: DirectionPolicy,
        outgoing: DirectionPolicy,
    ) {
        let seconds = seconds.clamp(5, 600);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        *self.pairing_until.write().expect("lock") = Some(PairingWindow {
            until,
            incoming,
            outgoing,
        });
        self.pairing_adopted.clear();
        // Opening the window twice must not let the older timer close the new
        // window early: each timer checks the generation it was started with.
        let generation = self.pairing_generation.get().wrapping_add(1);
        self.pairing_generation.set(generation);
        self.audit.event(
            "pairing_open",
            None,
            None,
            None,
            Some(&format!(
                "seconds={seconds} incoming=[{}] outgoing=[{}]",
                incoming.capabilities.summary(),
                outgoing.capabilities.summary()
            )),
        );
        log::info!(
            "pairing mode open for {seconds}s (incoming [{}], outgoing [{}])",
            incoming.capabilities.summary(),
            outgoing.capabilities.summary()
        );
        self.notify_frontend(FrontendEvent::PairingActive(true));

        let pairing = self.pairing_until.clone();
        let generation_cell = self.pairing_generation.clone();
        let tx = self.discovery_tx.clone();
        spawn_local(async move {
            tokio::time::sleep(std::time::Duration::from_secs(seconds)).await;
            if generation_cell.get() != generation {
                return;
            }
            let still_open = pairing
                .write()
                .expect("lock")
                .take()
                .is_some_and(|window| window.is_open());
            if still_open {
                log::info!("pairing mode closed");
                let _ = tx.send(DiscoveryEvent::Pairing(false));
            }
        });
    }

    /// Close the pairing window (single device accepted, user/CLI request or
    /// timeout), emit the review of what was adopted and notify the frontend.
    fn end_pairing(&mut self) {
        let was_open = self
            .pairing_until
            .write()
            .expect("lock")
            .take()
            .is_some_and(|window| window.is_open());
        self.pairing_generation
            .set(self.pairing_generation.get().wrapping_add(1));
        if was_open {
            log::info!("pairing mode closed");
        }
        if !self.pairing_adopted.is_empty() {
            let adopted = std::mem::take(&mut self.pairing_adopted);
            let review = self
                .device_snapshot()
                .into_iter()
                .filter(|device| adopted.contains(&device.fingerprint))
                .collect::<Vec<_>>();
            self.audit.event(
                "pairing_close",
                None,
                None,
                None,
                Some(&format!(
                    "adopted={} ({})",
                    review.len(),
                    review
                        .iter()
                        .map(|device| device.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            );
            log::info!(
                "pairing review: {} device(s) adopted ({})",
                review.len(),
                review
                    .iter()
                    .map(|device| device.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            self.notify_frontend(FrontendEvent::PairingReview(review));
        }
        self.notify_frontend(FrontendEvent::PairingActive(false));
    }

    /// Kick off a background scan of the local subnets.
    fn start_scan(&self) {
        let tx = self.discovery_tx.clone();
        let discovery_port = self.discovery_port;
        spawn_local(async move {
            let devices = discovery::scan(discovery_port).await;
            let _ = tx.send(DiscoveryEvent::Scan(devices));
        });
    }

    /// Explicitly test a host for a Lan Mouse listener.
    fn start_probe(&self, ip: IpAddr, port: u16) {
        let tx = self.discovery_tx.clone();
        let cert = self.cert.clone();
        spawn_local(async move {
            let lan_mouse = discovery::probe_lan_mouse(
                SocketAddr::new(ip, port),
                cert,
                std::time::Duration::from_secs(3),
            )
            .await;
            let _ = tx.send(DiscoveryEvent::Probe { ip, lan_mouse });
        });
    }

    fn handle_discovery_event(&mut self, event: Option<DiscoveryEvent>) {
        match event {
            Some(DiscoveryEvent::Scan(mut devices)) => {
                for device in &devices {
                    self.apply_discovered_hostname(device);
                }
                for device in &mut devices {
                    self.annotate_discovered(device);
                }
                self.discovered.clear();
                for device in &devices {
                    self.discovered.insert(device.ip, device.clone());
                }
                // Devices that run Lan Mouse and devices that are already
                // configured are the useful ones; keep them on top of the
                // (possibly long) list of plain hosts on the network.
                devices.sort_by_key(|device| {
                    let ip = match device.ip {
                        IpAddr::V4(ip) => u32::from(ip),
                        IpAddr::V6(ip) => ip.segments().iter().map(|s| *s as u32).sum(),
                    };
                    (!device.lan_mouse, !device.configured, ip)
                });
                log::debug!("network scan found {} device(s)", devices.len());
                self.broadcast_network();
            }
            Some(DiscoveryEvent::Probe { ip, lan_mouse }) => {
                self.notify_frontend(FrontendEvent::ProbeResult { ip, lan_mouse });
            }
            Some(DiscoveryEvent::Pairing(active)) => {
                if active {
                    self.notify_frontend(FrontendEvent::PairingActive(true));
                } else {
                    self.end_pairing();
                }
            }
            None => {}
        }
    }

    /// Enrich a discovery result with local knowledge the beacon cannot prove.
    fn annotate_discovered(&self, device: &mut DiscoveredDevice) {
        device.configured = self.client_with_ip(device.ip).is_some();
        device.fingerprint_verified = device
            .fingerprint
            .as_deref()
            .is_some_and(|fingerprint| self.devices.read().expect("lock").is_known(fingerprint));
        device.last_seen = Some(now_millis());
    }

    /// Send the current device table to the frontend, useful entries first.
    fn broadcast_network(&mut self) {
        // Discovery results are only a hint; stale entries from a peer that
        // went away must not stay in the Network tab forever.
        let cutoff = now_millis().saturating_sub(5 * 60 * 1000);
        self.discovered
            .retain(|_, device| device.last_seen.is_none_or(|last_seen| last_seen >= cutoff));
        let mut devices: Vec<DiscoveredDevice> = self.discovered.values().cloned().collect();
        for device in &mut devices {
            self.annotate_discovered(device);
        }
        devices.sort_by_key(|device| {
            let ip = match device.ip {
                IpAddr::V4(ip) => u32::from(ip),
                IpAddr::V6(ip) => ip.segments().iter().map(|s| *s as u32).sum(),
            };
            (!device.lan_mouse, !device.configured, ip)
        });
        self.notify_frontend(FrontendEvent::NetworkScan(devices));
    }

    /// Best human-readable name for a connecting peer: prefer its discovered
    /// network hostname, then any non-generic description stored for its key
    /// fingerprint, falling back to its IP address string.
    fn peer_display_name(&self, ip: IpAddr, fingerprint: &str) -> String {
        if let Some(host) = self
            .discovered
            .get(&ip)
            .and_then(|d| d.hostname.as_deref())
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            return host.to_string();
        }
        if let Some(desc) = self
            .authorized_keys
            .read()
            .ok()
            .and_then(|keys| keys.get(fingerprint).cloned())
        {
            let trimmed = desc.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("trusted ") {
                return trimmed.to_string();
            }
        }
        ip.to_string()
    }

    /// If a discovered device reports a real hostname and we have a configured
    /// client for that IP whose hostname is still blank or just the IP string,
    /// upgrade the client's hostname in-place so the UI shows the computer name.
    fn apply_discovered_hostname(&mut self, device: &DiscoveredDevice) {
        let hostname = device.hostname.as_deref();
        // Address first, then certificate identity, then the display name:
        // a saved client created by pairing may have no configured address and
        // only its hostname, which is exactly the case where DNS failure made
        // Connect fail until the device was deleted and re-added.
        let handle = self
            .client_with_ip(device.ip)
            .or_else(|| {
                device
                    .fingerprint
                    .as_deref()
                    .and_then(|fingerprint| self.client_with_fingerprint(fingerprint))
            })
            .or_else(|| {
                let hostname = hostname?;
                self.client_manager
                    .registered_clients()
                    .into_iter()
                    .find(|handle| {
                        self.client_manager
                            .get_state(*handle)
                            .and_then(|(config, _)| config.hostname.clone())
                            .is_some_and(|name| name.eq_ignore_ascii_case(hostname))
                    })
            });
        let Some(handle) = handle else {
            return;
        };
        let mut changed = hostname.is_some_and(|hostname| {
            self.client_manager
                .upgrade_hostname_from_discovery(handle, hostname)
        });
        if self
            .client_manager
            .learn_address_from_discovery(handle, device.ip)
        {
            log::info!(
                "learned address {} for saved client {handle} from discovery",
                device.ip
            );
            changed = true;
        }
        if changed {
            self.broadcast_client(handle);
            self.save_config();
        }
    }

    /// Create and activate a client entry for a peer that was just authorized.
    ///
    /// The peer address comes from the accepted connection, so the user never
    /// has to type it. An existing entry for the same address is reused
    /// instead of creating a duplicate.
    fn add_reverse_client(
        &mut self,
        name: String,
        ip: IpAddr,
        position: Position,
        fingerprint: Option<String>,
    ) {
        // Identity first: the certificate is the device. An entry that is
        // already configured for this fingerprint is reused as-is instead of
        // creating a second row (which used to deactivate the configured one
        // through the position collision).
        if let Some(fingerprint) = fingerprint.as_deref() {
            if let Some(handle) = self.client_with_fingerprint(fingerprint) {
                log::info!("reverse client for {ip} already configured (id {handle})");
                self.attach_incoming(handle, SocketAddr::new(ip, 0));
                return;
            }
        }

        // An empty name means "use the discovered hostname or address": the
        // peer's hostname might be known via LAN discovery beacons.
        let name = if name.trim().is_empty() {
            self.discovered
                .get(&ip)
                .and_then(|d| d.hostname.clone())
                .filter(|h| !h.trim().is_empty())
                .unwrap_or_else(|| ip.to_string())
        } else {
            name
        };

        // Legacy entries configured only by address (no certificate pinned
        // yet) are reused, but never when they are pinned to another
        // certificate: that would let a peer at a reused address hijack it.
        if let Some(handle) = self.client_with_ip(ip) {
            let compatible = reverse_client_compatible(
                fingerprint.as_deref(),
                self.client_manager.fingerprint(handle).as_deref(),
            );
            if compatible {
                log::info!("reverse client for {ip} already exists (id {handle})");
                let _ = self
                    .client_manager
                    .upgrade_hostname_from_discovery(handle, &name);
                if fingerprint.is_some() && self.client_manager.fingerprint(handle).is_none() {
                    self.client_manager.set_fingerprint(handle, fingerprint);
                }
                self.attach_incoming(handle, SocketAddr::new(ip, 0));
                self.save_config();
                return;
            }
        }

        let handle = self.client_manager.add_client();
        self.client_manager.set_hostname(handle, Some(name.clone()));
        self.client_manager.set_fix_ips(handle, vec![ip]);
        self.client_manager.set_pos(handle, position);
        self.client_manager.set_fingerprint(handle, fingerprint);
        self.auto_reverse_clients.insert(handle);
        log::info!("adding client {handle} for authorized device {name} ({ip}, {position})");
        let (config, state) = self.client_manager.get_state(handle).expect("client state");
        self.notify_frontend(FrontendEvent::Created(handle, config, state));

        // Never guess the peer's listen port: dialling DEFAULT_PORT created a
        // phantom connection to the wrong service. Without a discovered port
        // the entry stays inactive until the user fills in the address.
        match self.discovered.get(&ip).and_then(|device| device.port) {
            Some(port) => {
                self.client_manager.set_port(handle, port);
                // Service-created reverse entry: the user never asked to
                // control this peer, the incoming session did.
                self.auto_activated_clients.insert(handle);
                self.activate_client(handle);
            }
            None => log::info!(
                "reverse client {handle} created inactive: listen port of {ip} is unknown"
            ),
        }
        self.save_config();
    }

    fn client_with_ip(&self, ip: IpAddr) -> Option<ClientHandle> {
        self.client_manager.find_by_ip(ip)
    }

    /// Client that represents this certificate identity, if any.
    /// A peer heard on a cable, or a change of the wired links.
    fn handle_wired_event(&mut self, event: discovery::WiredEvent) {
        match event {
            discovery::WiredEvent::Links(links) => {
                self.wired_scopes = crate::wired::wired_scopes(&links);
                self.prune_wired();
            }
            discovery::WiredEvent::Seen(seen) => {
                // Only a configured, pinned peer: the connection layer moves a
                // link onto the cable only on the exact certificate it has.
                let Some(handle) = self.client_with_fingerprint(&seen.fingerprint) else {
                    log::trace!("cable announcement from unknown {}", seen.fingerprint);
                    return;
                };
                if seen.settled && self.client_manager.note_wired_addr(handle, seen.addr) {
                    log::info!(
                        "client {handle} reachable on the cable ({}) at {}",
                        seen.interface,
                        seen.addr
                    );
                }
                #[cfg(target_os = "linux")]
                if let Some(tx) = &self.cable_peer_tx {
                    let _ = tx.send(seen.interface);
                }
            }
        }
    }

    /// Forget cable addresses whose cable is gone or that went quiet.
    fn prune_wired(&mut self) {
        for handle in self.client_manager.prune_wired(&self.wired_scopes) {
            log::info!(
                "client {handle}: cable path gone (remaining: {:?})",
                self.client_manager.wired_addrs(handle)
            );
        }
    }

    fn client_with_fingerprint(&self, fingerprint: &str) -> Option<ClientHandle> {
        self.client_manager.find_by_fingerprint(fingerprint)
    }

    /// Incoming session address already registered for this identity.
    fn incoming_addr_for_fingerprint(&self, fingerprint: &str) -> Option<SocketAddr> {
        self.incoming_conn_info
            .values()
            .find(|incoming| incoming.fingerprint == fingerprint)
            .map(|incoming| incoming.addr)
    }

    /// Client entry whose incoming session is `addr`, if any.
    ///
    /// Incoming addresses are matched through the session registry first: the
    /// peer's certificate identity and its route (IPv4/IPv6, ephemeral source
    /// port) are different things and the route alone must not pick a client.
    fn client_for_incoming(&self, addr: SocketAddr) -> Option<ClientHandle> {
        self.client_manager
            .registered_clients()
            .into_iter()
            .find(|handle| self.client_manager.incoming_addr(*handle) == Some(addr))
            .or_else(|| self.client_with_ip(addr.ip()))
    }

    /// Client entry for an incoming peer, preferring the certificate identity.
    fn client_for_peer(&self, addr: SocketAddr, fingerprint: &str) -> Option<ClientHandle> {
        if !fingerprint.is_empty() {
            if let Some(handle) = self.client_with_fingerprint(fingerprint) {
                return Some(handle);
            }
        }
        self.client_for_incoming(addr)
    }

    /// Register an incoming session on an existing client entry.
    ///
    /// Reusing the configured client is what keeps one logical peer from being
    /// shown as two devices. Its position and port are left untouched: an
    /// incoming connection only proves the peer is reachable.
    fn attach_incoming(&mut self, handle: ClientHandle, addr: SocketAddr) {
        let mut changed = false;
        if self.client_manager.incoming_addr(handle) != Some(addr) {
            self.client_manager.set_incoming_addr(handle, Some(addr));
            changed = true;
        }
        // The peer just proved it can reach this machine. Learn its source
        // address so the outgoing half of the link can dial it even when the
        // configured hostname does not resolve (mDNS/DNS failure); this is the
        // difference between "Peer connected" and a half-open bidirectional
        // link that shows "outgoing connection still being established".
        if self.client_manager.add_peer_ip(handle, addr.ip()) {
            log::info!(
                "learned peer address {} for client {handle} from incoming session",
                addr.ip()
            );
            changed = true;
        }
        if changed {
            self.broadcast_client(handle);
        }
        // Connecting is bidirectional by definition: if the peer reached us,
        // this machine must be able to reach the peer too.
        self.ensure_bidirectional(handle);
        // Kick a fresh outgoing attempt immediately instead of waiting for the
        // reconnect backoff: the incoming session just gave us a reachable
        // address (the previous attempts may have failed only because DNS was
        // down). `start_connecting` is gated on the client being active.
        self.capture.connect(handle);
    }

    /// Apply a policy that replaced the whole device store (an import, an
    /// edited config file) to the links that are already up. The listener
    /// keeps a session of a device that left the store on the permissions it
    /// was adopted with, so it has to be closed here.
    ///
    /// `before` are the devices that could connect until now.
    fn enforce_replaced_policy(&mut self, before: impl Iterator<Item = String>) {
        let mut candidates: HashSet<String> = before.collect();
        candidates.extend(
            self.incoming_conn_info
                .values()
                .map(|incoming| incoming.fingerprint.clone()),
        );
        for fingerprint in candidates {
            let allowed = self
                .authorized_keys
                .read()
                .expect("lock")
                .contains_key(&fingerprint);
            if !allowed {
                log::info!(
                    "closing the sessions of {fingerprint}: the new policy does not allow it"
                );
                self.disconnect_fingerprint(&fingerprint);
            }
        }
        for handle in self.client_manager.active_clients() {
            let Some(fingerprint) = self.client_manager.fingerprint(handle) else {
                continue;
            };
            if self.devices.read().expect("lock").is_denied(&fingerprint) {
                self.deactivate_client(handle);
            } else {
                self.apply_outgoing_policy(&fingerprint);
            }
        }
    }

    /// An established incoming session means the peer is connected to this
    /// machine. The configured outgoing link must then be active as well, so a
    /// connection is bidirectional automatically instead of requiring the old
    /// "Also connect" button.
    fn ensure_bidirectional(&mut self, handle: ClientHandle) {
        let auto_reverse = self.auto_reverse_clients.contains(&handle);
        let known_port = if auto_reverse {
            // An auto-created reverse client has no known listen port yet.
            // Dialing the default port would create a phantom connection, so
            // stay receiving-only until discovery or the user supplies the
            // address.
            self.client_manager
                .get_state(handle)
                .and_then(|(config, _)| {
                    config
                        .fix_ips
                        .first()
                        .and_then(|ip| self.discovered.get(ip).and_then(|device| device.port))
                })
        } else {
            None
        };
        match bidirectional_action(
            self.client_manager.is_active(handle),
            auto_reverse,
            known_port,
        ) {
            BidirectionalAction::AlreadyActive => {}
            BidirectionalAction::NeedsPort => log::info!(
                "incoming session established but the listen port of the peer is unknown; keeping client {handle} receiving-only"
            ),
            BidirectionalAction::Activate { port } => {
                if let Some(port) = port {
                    self.client_manager.set_port(handle, port);
                }
                log::info!(
                    "incoming session established: activating client {handle} back (bidirectional)"
                );
                // Mark before activating: activation publishes the client
                // state to the frontend, which must already know the link was
                // not requested by the user.
                self.auto_activated_clients.insert(handle);
                self.set_client_active(handle, true);
            }
        }
    }

    /// Drop an auto-added reverse client once the configured client for the
    /// same certificate learns its fingerprint (TOFU).
    ///
    /// A peer that connects before its outgoing link is up used to leave the
    /// incoming session attached to an auto-created client on the default
    /// port, while the configured client stayed deactivated by the position
    /// collision — two rows for one peer and a stale capture zone.
    fn merge_auto_reverse_client(&mut self, handle: ClientHandle, fingerprint: &str) {
        let candidates: Vec<(ClientHandle, Option<String>)> = self
            .auto_reverse_clients
            .iter()
            .map(|other| (*other, self.client_manager.fingerprint(*other)))
            .collect();
        let duplicates = duplicate_reverse_clients(&candidates, handle, fingerprint);
        if duplicates.is_empty() {
            return;
        }
        for duplicate in duplicates {
            let incoming = self.client_manager.incoming_addr(duplicate);
            if let Some(addr) = incoming {
                if self.client_manager.incoming_addr(handle).is_none() {
                    self.client_manager.set_incoming_addr(handle, Some(addr));
                }
            }
            log::info!(
                "merging auto-added reverse client {duplicate} into configured client {handle} \
                 (same certificate {fingerprint})"
            );
            self.remove_client(duplicate);
        }
        self.broadcast_client(handle);
        self.save_config();
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    /// Lift the post-disconnect reconnect block for an identity (explicit user
    /// action) and grant a one-shot handshake budget so the deliberate
    /// reconnect is not delayed by the per-IP handshake limiter.
    fn allow_device_reconnect(&mut self, fingerprint: &str) {
        let mut store = self.devices.write().expect("lock");
        if let Some(addr) = store.allow_reconnect(fingerprint) {
            store.grant_handshake_budget(addr);
        }
    }

    /// The system is about to suspend or shut down: disconnect every peer
    /// exactly like the user clicking Disconnect, while the network is still
    /// up. The peer gets
    /// the revoke and deactivates its own entry, so neither side redials
    /// after the lid opens; Connect on either PC brings the link back.
    fn disconnect_for_sleep(&mut self) {
        let linked: Vec<ClientHandle> = self
            .client_manager
            .get_client_states()
            .into_iter()
            .filter(|(_, _, state)| state.active || state.incoming_addr.is_some())
            .map(|(handle, _, _)| handle)
            .collect();
        for &handle in &linked {
            log::info!("suspend or shutdown: disconnecting client {handle}");
            self.deactivate_client_and_peer(handle, true);
        }
        // Peers driving this machine without a client entry here.
        let fingerprints: HashSet<String> = self
            .incoming_conn_info
            .values()
            .map(|incoming| incoming.fingerprint.clone())
            .filter(|fingerprint| !fingerprint.is_empty())
            .collect();
        for fingerprint in fingerprints {
            log::info!("suspend or shutdown: closing the session of {fingerprint}");
            self.disconnect_fingerprint(&fingerprint);
        }
        // Nothing is left to refuse on waking: the peers got the revoke.
        self.linked_at_last_check.clear();
        if !linked.is_empty() {
            self.save_config();
        }
    }

    /// Clients with a live link or trying to establish one.
    fn linked_clients(&self) -> HashSet<ClientHandle> {
        self.client_manager
            .get_client_states()
            .into_iter()
            .filter(|(_, _, state)| {
                state.active || state.active_addr.is_some() || state.incoming_addr.is_some()
            })
            .map(|(handle, _, _)| handle)
            .collect()
    }

    /// Once per [`crate::sleep_watch::WAKE_CHECK_INTERVAL`]: notice a suspend
    /// the OS did not announce, from the clocks.
    fn check_wake(&mut self) {
        match self.wake_detector.check() {
            Some(slept) => self.disconnect_after_wake(Some(slept)),
            None => self.linked_at_last_check = self.linked_clients(),
        }
    }

    /// The PC slept without the OS announcing it. The links died with the
    /// network, so a revoke cannot reach the peers: stop dialing them and
    /// refuse their redials until the user clicks Connect here.
    fn disconnect_after_wake(&mut self, slept: Option<Duration>) {
        let mut handles = std::mem::take(&mut self.linked_at_last_check);
        handles.extend(self.linked_clients());
        if handles.is_empty() {
            return;
        }
        match slept {
            Some(slept) => log::info!(
                "woke up after {} s of unannounced sleep: disconnecting every peer until Connect is clicked",
                slept.as_secs()
            ),
            None => log::info!(
                "woke up from an unannounced sleep: disconnecting every peer until Connect is clicked"
            ),
        }
        for handle in handles {
            let peer_ip = self
                .client_manager
                .get_state(handle)
                .and_then(|(config, state)| {
                    state
                        .incoming_addr
                        .or(state.active_addr)
                        .map(|addr| addr.ip())
                        .or_else(|| config.fix_ips.first().copied())
                })
                .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
            let fingerprint = self.client_manager.fingerprint(handle);
            self.deactivate_client_and_peer(handle, false);
            self.broadcast_client(handle);
            if let Some(fingerprint) = fingerprint.filter(|fp| !fp.is_empty()) {
                // Lifted by Connect (`set_client_active`).
                self.devices
                    .write()
                    .expect("lock")
                    .suppress_reconnect(fingerprint, peer_ip);
            }
        }
        self.save_config();
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            // The user explicitly asked for this client again: allow the
            // identity to reconnect (lift the post-disconnect block).
            if let Some(fingerprint) = self.client_manager.fingerprint(handle) {
                self.allow_device_reconnect(&fingerprint);
            }
            self.activate_client(handle);
        } else {
            self.deactivate_client_and_peer(handle, true);
        }
    }

    /// Force the local capture to release and drop all remote-control state
    /// after the last incoming session ends. A portal/libei capture left
    /// activated used to keep the compositor pointer latched at the last
    /// barrier after an explicit disconnect; only killing the daemon released
    /// it. Releasing here is idempotent and safe when no session is active.
    fn release_after_incoming_session(&mut self) {
        let plan = incoming_teardown_plan(self.cursor_hide.is_outgoing_active());
        self.capture.set_remote_peer(None);
        if plan.release_capture {
            // A portal/libei grab left activated used to keep the compositor
            // pointer latched after an explicit disconnect; killing the daemon
            // was the only way out. Release is idempotent.
            self.capture.release();
        }
        self.emulation.remote_leave();
        if plan.clear_cursor_hide {
            self.cursor_hide.clear();
        }
        if !self.cursor_hide.is_outgoing_active() && self.incoming_conns.is_empty() {
            self.cursor_hide.park();
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        self.auto_activated_clients.remove(&handle);
        self.cursor_hide.leave(handle);
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    /// Explicit user disconnect (or a peer's explicit disconnect): unlike
    /// internal deactivations (position change, another client at the same
    /// edge), this must tear the live link down on both machines. The client is
    /// marked inactive first so the reconnect loop cannot revive it; the
    /// outgoing transport sends `AuthRevoke` before closing and all incoming
    /// sessions for the same identity are closed too.
    fn deactivate_client_and_peer(&mut self, handle: ClientHandle, user_initiated: bool) {
        log::debug!("explicitly disconnecting client {handle}");
        self.auto_activated_clients.remove(&handle);
        let fingerprint = self.client_manager.fingerprint(handle);
        // A peer that controls this machine uses a reverse (inactive) client
        // entry; the full teardown below is what stops it.
        let incoming_addr = self.client_manager.incoming_addr(handle);
        let had_incoming = incoming_addr.is_some();
        // Read before the teardown below forgets the peer's capabilities. A
        // peer that understands AuthRevoke deactivates its own entry and only
        // reconnects when its user clicks Connect.
        let peer_honors_revoke = incoming_addr
            .and_then(|addr| {
                self.incoming_peer_caps
                    .read()
                    .expect("lock")
                    .get(&addr)
                    .copied()
            })
            .or_else(|| self.client_manager.peer_capabilities(handle))
            .is_some_and(|caps| caps & lan_mouse_proto::capabilities::PERMISSIONS != 0);
        // Mark inactive first so the reconnect loop cannot revive the link.
        self.cursor_hide.leave(handle);
        let was_active = self.client_manager.deactivate_client(handle);
        // Close the outgoing transport with an explicit AuthRevoke (only when
        // there was one; a receiving-only client has no outgoing transport).
        if was_active {
            self.capture.disconnect(handle);
        }
        // A live incoming session can exist for a client that is itself
        // inactive (the peer controls us; our configured client points back).
        // The full teardown must run in that case too: otherwise closing the
        // connection on this machine left the peer controlling it.
        if let Some(addr) = self.client_manager.incoming_addr(handle) {
            self.emulation.remote_leave();
            if let Some(addr) = self.remove_incoming(addr) {
                self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            }
        }
        if let Some(fingerprint) = fingerprint.as_deref() {
            if !fingerprint.is_empty() {
                // Closes every remaining live session of this identity (and
                // sends AuthRevoke to the peer).
                self.disconnect_fingerprint(fingerprint);
            }
        }
        self.capture.destroy(handle);
        self.client_manager.set_incoming_addr(handle, None);
        if self.incoming_conns.is_empty() {
            self.release_after_incoming_session();
        }
        if user_initiated && had_incoming {
            if let Some(fingerprint) = fingerprint.as_deref() {
                if !fingerprint.is_empty() {
                    let peer_ip = incoming_addr
                        .map(|addr| addr.ip())
                        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
                    let mut devices = self.devices.write().expect("lock");
                    if peer_honors_revoke {
                        // The peer deactivated its entry on the revoke, so its
                        // next handshake is its user clicking Connect - which
                        // must work without re-adding the device by address.
                        // Only refuse the attempts already in flight during
                        // this teardown.
                        devices.suppress_reconnect_for(
                            fingerprint.to_string(),
                            peer_ip,
                            crate::devices::REVOKE_IN_FLIGHT_GRACE,
                        );
                        log::info!(
                            "refusing reconnects from {fingerprint} for {:?} (peer honors the revoke)",
                            crate::devices::REVOKE_IN_FLIGHT_GRACE
                        );
                    } else {
                        // A peer that ignores the revoke (legacy build) would
                        // re-establish the session and inject input behind
                        // the UI's back. The user lifts this by allowing the
                        // device again.
                        devices.suppress_reconnect(fingerprint.to_string(), peer_ip);
                        drop(devices);
                        self.notify_frontend(FrontendEvent::Error(format!(
                            "device {} disconnected locally; allow it again in Devices to reconnect",
                            &fingerprint[..fingerprint.len().min(16)]
                        )));
                        log::info!(
                            "blocking reconnects from {fingerprint} until the device is allowed again"
                        );
                    }
                }
            }
        }
        self.broadcast_client(handle);
        log::info!("explicitly disconnected client {handle}");
    }

    /// Deactivate every configured/local client entry belonging to `fingerprint`.
    /// Used when the peer explicitly disconnects and must stop reconnecting.
    fn deactivate_fingerprint(&mut self, fingerprint: &str) {
        let handles = self.client_manager.all_handles_for_fingerprint(fingerprint);
        for handle in handles {
            self.deactivate_client_and_peer(handle, false);
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        // Outgoing direction gate: controlling the peer is only possible when
        // the outgoing policy grants at least pointer or keyboard. Clients
        // without a device record (unpinned, or pinned but not connected yet)
        // are allowed; see `DeviceStore::outgoing_capabilities`.
        let fingerprint = self.client_manager.fingerprint(handle);
        let Some(outgoing_caps) = self
            .devices
            .read()
            .expect("lock")
            .outgoing_capabilities(fingerprint.as_deref())
        else {
            self.notify_frontend(FrontendEvent::Error(
                "outgoing control is not allowed for this device".to_string(),
            ));
            log::warn!("not activating client {handle}: outgoing direction disabled");
            return;
        };

        // Do not warm up input emulation just because a client entry exists.
        // That opened the GNOME RemoteDesktop portal (and its permission
        // dialog) merely by having Lan Mouse configured/opened, even with no
        // incoming session. Incoming hand-offs warm it on `Entered`, before the
        // Ack, which is the path that needs the backend ready.

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                let same_peer = matches!(
                    (
                        self.client_manager.fingerprint(handle),
                        self.client_manager.fingerprint(other),
                    ),
                    (Some(a), Some(b)) if a == b
                );
                if same_peer {
                    // Two entries of the same certificate at one position: do
                    // not tear down the user-configured link for the service's
                    // own duplicate.
                    log::warn!("not deactivating {other}: it is the same peer as {handle}");
                } else {
                    self.deactivate_client(other);
                }
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create(handle, pos, CaptureType::Default);
            self.capture.set_outgoing_caps(handle, outgoing_caps);
            self.capture.set_sensitivity(
                handle,
                self.client_manager.get_sensitivity(handle) as f64 / 100.0,
            );
            /* pre-establish the connection so the first crossing is instant */
            self.capture.connect(handle);
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");
        } else if self.client_manager.active_addr(handle).is_none() {
            // Already on, but its peer has not answered (the card may show it
            // disconnected): Connect dials now instead of waiting for the
            // next background retry, and restarts the offline clock.
            self.client_manager.clear_unreachable(handle);
            self.capture.connect(handle);
            self.broadcast_client(handle);
            log::info!("client {handle} already active: dialing it again now");
        }
    }

    fn change_port(&mut self, port: u16) {
        if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        self.learned_fingerprints.remove(&handle);
        self.auto_reverse_clients.remove(&handle);
        self.auto_activated_clients.remove(&handle);
        // Remove the entry first so the connection layer's reconnect loop sees
        // an inactive client, then close the live transport. Without this a
        // deleted/reloaded client kept its DTLS socket and ping/receive tasks
        // running, and the slab can reuse the handle for a new client which
        // would then silently inherit the stale transport.
        let was_active = self
            .client_manager
            .remove_client(handle)
            .map(|(_, state)| state.active)
            .unwrap_or(false);
        self.capture.drop_transport(handle);
        if was_active {
            self.capture.destroy(handle);
        }
        if should_release_after_last_client(
            self.client_manager.active_clients().len(),
            self.incoming_conns.len(),
        ) {
            // No session of either direction remains: do not leave a portal
            // grab/barrier or a hidden-cursor heartbeat behind after removing
            // the last client.
            self.capture.release();
            self.cursor_hide.clear();
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        // If the live route is no longer part of the client's address set, a
        // transport to it would keep the UI claiming an endpoint that no
        // longer exists. Drop it; the reconnect loop (client still active)
        // dials the addresses that remain.
        if let Some(active_addr) = self.client_manager.active_addr(handle) {
            let still_configured = self
                .client_manager
                .get_ips(handle)
                .is_some_and(|ips| ips.contains(&active_addr.ip()));
            if !still_configured && self.client_manager.is_active(handle) {
                log::info!("client {handle}: live address {active_addr} was removed, reconnecting");
                self.capture.drop_transport(handle);
            }
        }
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
            // set_hostname cleared active_addr because the resolved endpoint
            // may be different now. A live transport to the old endpoint must
            // not be presented as the new one: drop it and let the reconnect
            // loop dial the new DNS result.
            if self.client_manager.is_active(handle) {
                self.capture.drop_transport(handle);
            }
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        let changed = self.client_manager.get_port(handle) != Some(port);
        self.client_manager.set_port(handle, port);
        if changed && self.client_manager.is_active(handle) {
            // The live transport still talks to the old port while
            // set_port() rewrites active_addr to the new one; reconnect.
            self.capture.drop_transport(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_pos(&mut self, handle: ClientHandle, pos: Position) {
        // update state in event input emulator & input capture
        if !self.client_manager.set_pos(handle, pos) {
            self.broadcast_client(handle);
            return;
        }
        self.refresh_edge_map(handle);
        // Only the OUTGOING capture barrier follows this client position.
        //
        // A live incoming session's entry edge is decided by the peer
        // (ProtoEvent::Enter carries the peer's own configuration). Moving the
        // incoming capture zone from a local position edit broke the return
        // hand-off: the injected pointer then arrived through an edge with no
        // matching zone, so the cursor stayed trapped on this machine.
        // Move the outgoing capture barrier in place. The transport must stay
        // up: deactivating/reactivating the client cleared active_addr and the
        // UI fell back to "waiting approval" even though the link was alive.
        if self.client_manager.is_active(handle) {
            if let Some(other) = self.client_manager.client_at(pos) {
                if other != handle {
                    let same_peer = matches!(
                        (
                            self.client_manager.fingerprint(handle),
                            self.client_manager.fingerprint(other),
                        ),
                        (Some(a), Some(b)) if a == b
                    );
                    if same_peer {
                        log::warn!("not deactivating {other}: it is the same peer as {handle}");
                    } else {
                        self.deactivate_client(other);
                    }
                }
            }
            self.capture.destroy(handle);
            self.capture
                .create(handle, pos, crate::capture::CaptureType::Default);
            self.capture.set_sensitivity(
                handle,
                self.client_manager.get_sensitivity(handle) as f64 / 100.0,
            );
            self.capture.connect(handle);
        }
        self.broadcast_client(handle);
    }

    fn set_absolute_sensitivity(&mut self, percent: u16) {
        let percent = percent.clamp(10, 500);
        self.config.set_absolute_pointer_sensitivity(percent);
        self.emulation.set_absolute_sensitivity(percent);
        self.notify_frontend(FrontendEvent::AbsoluteSensitivity(percent));
    }

    fn update_sensitivity(&mut self, handle: ClientHandle, sensitivity: u16) {
        let sensitivity = sensitivity.clamp(10, 500);
        if self.client_manager.set_sensitivity(handle, sensitivity) {
            self.capture
                .set_sensitivity(handle, sensitivity as f64 / 100.0);
        }
        self.broadcast_client(handle);
    }

    fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    fn update_leave_hook(&mut self, handle: ClientHandle, leave_hook: Option<String>) {
        self.client_manager.set_leave_hook(handle, leave_hook);
        self.broadcast_client(handle);
    }

    /// Client state as published to the frontend.
    ///
    /// Stamps the service-owned `auto_activated` marker: it says whether the
    /// outgoing link exists because the user asked to control the peer or just
    /// as the reverse half of an incoming session. The frontend uses it to
    /// hide controls that only scale motion sent to the peer.
    fn frontend_client_state(&self, handle: ClientHandle) -> Option<(ClientConfig, ClientState)> {
        self.client_manager
            .get_state(handle)
            .map(|(config, mut state)| {
                state.auto_activated = self.auto_activated_clients.contains(&handle);
                (config, state)
            })
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .frontend_client_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    fn spawn_hook_command(&self, handle: ClientHandle, kind: HookKind) {
        let cmd = match kind {
            HookKind::Enter => self.client_manager.get_enter_cmd(handle),
            HookKind::Leave => self.client_manager.get_leave_cmd(handle),
        };
        let Some(cmd) = cmd else { return };
        tokio::task::spawn_local(async move {
            log::info!("spawning {kind} hook for client {handle}");
            // The hook is a shell command line. Windows has no sh(1), so use
            // the command interpreter there instead of silently failing.
            #[cfg(windows)]
            let mut command = {
                let mut command = Command::new("cmd");
                command.args(["/C", cmd.as_str()]);
                command
            };
            #[cfg(not(windows))]
            let mut command = {
                let mut command = Command::new("sh");
                command.arg("-c").arg(cmd.as_str());
                command
            };
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute {kind} hook for client {handle}: {e}");
                    return;
                }
            };
            match child.wait().await {
                Ok(s) => {
                    if s.success() {
                        log::info!("{kind} hook for client {handle} ({cmd}) exited successfully");
                    } else {
                        log::warn!("{kind} hook for client {handle} ({cmd}) exited with {s}");
                    }
                }
                Err(e) => log::warn!("{kind} hook for client {handle} ({cmd}): {e}"),
            }
        });
    }
}

#[derive(Clone, Copy, Debug)]
enum HookKind {
    Enter,
    Leave,
}

impl std::fmt::Display for HookKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookKind::Enter => f.write_str("enter"),
            HookKind::Leave => f.write_str("leave"),
        }
    }
}

/// Whether an existing client entry may be reused for an incoming peer.
///
/// The certificate fingerprint is the identity. An entry with a pinned
/// fingerprint is only compatible with the same fingerprint; an entry with no
/// pin (legacy address-only configuration) may adopt the incoming peer, which
/// is how the first connection pins the client.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn reverse_client_compatible(incoming: Option<&str>, pinned: Option<&str>) -> bool {
    match (incoming, pinned) {
        (_, None) => true,
        (Some(incoming), Some(pinned)) => incoming == pinned,
        (None, Some(_)) => false,
    }
}

/// Resolves when the process receives SIGTERM (systemd `stop`, desktop
/// logout, service manager). `None` means the handler could not be installed;
/// the future then never completes so the select arm is inert.
#[cfg(unix)]
async fn wait_for_sigterm(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Minimum time between reopening the same connection-request prompt.
const CONNECTION_ATTEMPT_PROMPT_COOLDOWN: Duration = Duration::from_secs(10);
/// First retry of an unanswered return hand-off request. The request already
/// goes out twice, so a retry only runs after a burst loss (common on Wi-Fi);
/// the cursor must not sit on the peer's edge for long because of it.
const RETURN_FIRST_RETRY: Duration = Duration::from_millis(30);
/// Longest gap between retries (the delay doubles from
/// [`RETURN_FIRST_RETRY`] up to this).
const RETURN_RETRY_INTERVAL: Duration = Duration::from_millis(300);
/// Maximum number of retransmissions per hand-off episode. A peer that is
/// alive but never confirms (legacy build) must not be spammed forever; with
/// the backoff this still waits about 2 s before giving up, as before.
const RETURN_MAX_ATTEMPTS: u32 = 10;

/// Delay before the next retry after `attempts` sends of a request.
fn return_retry_delay(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(8);
    RETURN_FIRST_RETRY
        .saturating_mul(1 << doublings)
        .min(RETURN_RETRY_INTERVAL)
}

/// How much of the connection log goes into a diagnostic report (and so into
/// the logs sent to a peer).
const REPORT_CONN_LOG_BYTES: u64 = 1024 * 1024;
/// End of the service log in a diagnostic report (and so in a peer's bundle).
const REPORT_SERVICE_LOG_BYTES: u64 = 512 * 1024;

/// How often live links are snapshotted into the connection log.
const LINK_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// How often cable addresses that stopped being announced are dropped.
const WIRED_PRUNE_INTERVAL: Duration = Duration::from_secs(2);

/// How often this desktop's monitor layout is checked and sent to the peers.
const DISPLAY_SHARE_INTERVAL: Duration = Duration::from_secs(3);

/// Return hand-offs waiting for the peer's `Leave` confirmation.
///
/// DTLS application data is not retransmitted, so one lost `Leave` used to
/// latch the peer's remote-control suppression until the next user movement
/// (cursor stuck on the peer's screen). The request is retried with a non-zero
/// serial; the peer re-confirms when it receives a retried request, and the
/// confirmation (`PeerLeft`) clears the entry.
#[derive(Debug, Default)]
struct ReturnHandoff {
    pending: HashMap<SocketAddr, HandoffRequest>,
    /// Sessions whose request exhausted its retry budget. The service closes
    /// the incoming session for each exactly once (drained by
    /// [`ReturnHandoff::take_exhausted`]).
    exhausted: Vec<SocketAddr>,
}

#[derive(Debug)]
struct HandoffRequest {
    serial: u32,
    /// Return coordinate for this episode (None for legacy peers).
    along: Option<f32>,
    attempts: u32,
    last_sent: Instant,
}

impl ReturnHandoff {
    /// Record a (re)newed request for `addr`. A retried request keeps the same
    /// serial; a new episode (new capture crossing) uses a new one.
    fn request(&mut self, addr: SocketAddr, serial: u32, along: Option<f32>, now: Instant) {
        match self.pending.get_mut(&addr) {
            Some(existing) => {
                if existing.serial == serial {
                    // Same episode: another direct send counts against the
                    // retry budget, so a peer that never confirms cannot be
                    // spammed forever.
                    existing.attempts = existing.attempts.saturating_add(1);
                } else {
                    // A new crossing is a new episode: give it a fresh retry
                    // budget instead of inheriting the previous one's near
                    // exhaustion (worst case one direct send + one retry).
                    existing.serial = serial;
                    existing.along = along;
                    existing.attempts = 1;
                }
                existing.last_sent = now;
            }
            None => {
                self.pending.insert(
                    addr,
                    HandoffRequest {
                        serial,
                        along,
                        attempts: 1,
                        last_sent: now,
                    },
                );
            }
        }
    }

    /// The peer confirmed the release (or its session ended).
    fn confirmed(&mut self, addr: SocketAddr) {
        self.pending.remove(&addr);
        self.exhausted.retain(|candidate| *candidate != addr);
    }

    /// Drop the state for a session that is gone.
    fn forget(&mut self, addr: SocketAddr) {
        self.pending.remove(&addr);
        self.exhausted.retain(|candidate| *candidate != addr);
    }

    /// Requests that are due for a retry. Exhausted ones are dropped from
    /// `pending` and reported through [`Self::take_exhausted`] so the caller
    /// can close their session.
    fn due(&mut self, now: Instant) -> Vec<(SocketAddr, u32, Option<f32>)> {
        let mut due = Vec::new();
        let Self { pending, exhausted } = self;
        pending.retain(|addr, request| {
            if request.attempts >= RETURN_MAX_ATTEMPTS {
                exhausted.push(*addr);
                return false;
            }
            if now.duration_since(request.last_sent) >= return_retry_delay(request.attempts) {
                request.attempts = request.attempts.saturating_add(1);
                request.last_sent = now;
                due.push((*addr, request.serial, request.along));
            }
            true
        });
        due
    }

    /// When the next request is due for a retry (or for its exhaustion to be
    /// reported); `None` when nothing waits for a confirmation.
    fn next_due(&self) -> Option<Instant> {
        if !self.exhausted.is_empty() {
            return Some(Instant::now());
        }
        self.pending
            .values()
            .map(|request| request.last_sent + return_retry_delay(request.attempts))
            .min()
    }

    /// Sessions that exhausted their retry budget since the last call.
    fn take_exhausted(&mut self) -> Vec<SocketAddr> {
        std::mem::take(&mut self.exhausted)
    }

    #[cfg(test)]
    fn is_pending(&self, addr: SocketAddr) -> bool {
        self.pending.contains_key(&addr)
    }
}

/// Convert a persisted audit record into the IPC history entry.
fn history_entry_from_record(record: AuditRecord) -> HistoryEntry {
    HistoryEntry {
        ts: record.ts,
        event: record.event,
        fingerprint: record.fingerprint,
        name: record.name,
        addr: record.addr,
        detail: record.detail,
    }
}

/// Whether removing a client must also release the local capture/portal.
/// Only when no active outgoing client and no incoming session remain.
fn should_release_after_last_client(active_clients: usize, incoming_sessions: usize) -> bool {
    active_clients == 0 && incoming_sessions == 0
}

/// What an incoming-session teardown must do. Kept pure so the disconnect
/// regression can be tested without constructing the whole service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IncomingTeardownPlan {
    release_capture: bool,
    clear_cursor_hide: bool,
}

fn incoming_teardown_plan(outgoing_capture_active: bool) -> IncomingTeardownPlan {
    IncomingTeardownPlan {
        // Releasing a still-active outgoing capture would drop control of a
        // peer that has nothing to do with the incoming session that ended.
        release_capture: !outgoing_capture_active,
        // Likewise, do not clear the cursor heartbeat while an outgoing
        // capture still owns it. The incoming session teardown (for example
        // the Ack/return hand-off at the shared edge) used to clear the hide
        // right after ClientEntered, leaving the source cursor visible at the
        // border for the rest of the hand-off.
        clear_cursor_hide: !outgoing_capture_active,
    }
}

/// Ordered cursor/portal cleanup a clean service shutdown performs.
///
/// Kept pure so the shutdown regression (a closed Lan Mouse left the GNOME
/// cursor hidden/parked, and a still-armed portal session could keep the
/// pointer latched at the top edge) can be tested without constructing the
/// whole service or a portal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ShutdownPlan {
    /// Remove the cursor-hide heartbeat and the parked-cursor marker.
    clear_cursor_state: bool,
    /// Disarm a live incoming remote-control (RemoteDesktop/libei) session
    /// before its portal session is closed.
    end_remote_control: bool,
    /// Release a live outgoing capture grab before the capture portal session
    /// is closed.
    release_outgoing_capture: bool,
}

fn shutdown_plan(incoming_sessions: usize, outgoing_capture_active: bool) -> ShutdownPlan {
    ShutdownPlan {
        // Always: both markers hide the pointer via the bundled GNOME
        // extension, and after the process exits nothing can restore it.
        clear_cursor_state: true,
        // A peer that is still driving this machine owns the emulation
        // session; dropping the absolute-pointer tracker/remote-control state
        // first means the compositor lets go of the pointer when the session
        // closes instead of leaving it at the last injected position.
        end_remote_control: incoming_sessions > 0,
        // A live outgoing capture owns the compositor pointer through the
        // InputCapture portal; release the barrier before the session ends.
        release_outgoing_capture: outgoing_capture_active,
    }
}

/// Take a status report from the clipboard task into the service's copy.
///
/// Every counter the task owns is taken over. Leaving `detected` out made
/// `cli clipboard status` report "0 local change(s)" forever, which is exactly
/// the reading its documentation says means "the backend does not observe the
/// clipboard". The service owns the toggle: a status produced before the task
/// saw a recent toggle must not flip it back.
fn merge_clipboard_status(current: &mut ClipboardStatus, report: ClipboardStatus, enabled: bool) {
    *current = ClipboardStatus { enabled, ..report };
}

/// Hostname announced by the discovery beacon of the first of `ips` that has
/// one, if any.
fn discovered_hostname(
    discovered: &HashMap<IpAddr, DiscoveredDevice>,
    ips: &[IpAddr],
) -> Option<String> {
    ips.iter()
        .filter_map(|ip| discovered.get(ip))
        .filter_map(|device| device.hostname.as_deref())
        .map(str::trim)
        .find(|name| !name.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::{
        IncomingTeardownPlan, RETURN_FIRST_RETRY, RETURN_MAX_ATTEMPTS, RETURN_RETRY_INTERVAL,
        ReturnHandoff, ShutdownPlan, discovered_hostname, incoming_teardown_plan,
        merge_clipboard_status, return_retry_delay, reverse_client_compatible,
        should_release_after_last_client, shutdown_plan,
    };
    use lan_mouse_ipc::{DiscoveredDevice, LinkKind};
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::Instant;

    #[test]
    fn the_clipboard_task_counters_reach_the_service() {
        let mut current = lan_mouse_ipc::ClipboardStatus {
            enabled: true,
            ..Default::default()
        };
        let report = lan_mouse_ipc::ClipboardStatus {
            enabled: false,
            backend: Some("portal".to_string()),
            available: true,
            applied: 4,
            detected: 45,
            last_error: Some("transient".to_string()),
        };
        merge_clipboard_status(&mut current, report, true);
        assert_eq!(current.detected, 45);
        assert_eq!(current.applied, 4);
        assert_eq!(current.backend.as_deref(), Some("portal"));
        assert_eq!(current.last_error.as_deref(), Some("transient"));
        // the toggle stays the service's
        assert!(current.enabled);
    }

    #[test]
    fn an_address_only_add_takes_the_announced_hostname() {
        let ip = |last| IpAddr::V4(Ipv4Addr::new(192, 168, 1, last));
        let device = |last, hostname: Option<&str>| DiscoveredDevice {
            ip: ip(last),
            hostname: hostname.map(str::to_string),
            port: Some(4242),
            version: None,
            link: LinkKind::Unknown,
            lan_mouse: true,
            configured: false,
            fingerprint: None,
            fingerprint_verified: false,
            last_seen: None,
        };
        let discovered: HashMap<IpAddr, DiscoveredDevice> = [
            (ip(2), device(2, Some("  "))),
            (ip(3), device(3, Some(" DESKTOP-GABRIEL "))),
            (ip(4), device(4, None)),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            discovered_hostname(&discovered, &[ip(3)]).as_deref(),
            Some("DESKTOP-GABRIEL")
        );
        // blank and missing names are skipped, the next address is tried
        assert_eq!(
            discovered_hostname(&discovered, &[ip(2), ip(4), ip(3)]).as_deref(),
            Some("DESKTOP-GABRIEL")
        );
        assert_eq!(discovered_hostname(&discovered, &[ip(4), ip(9)]), None);
        assert_eq!(discovered_hostname(&discovered, &[]), None);
    }

    fn addr(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, last)), 4242)
    }

    /// Regression: closing Lan Mouse with a capture/remote-control session
    /// still live used to leave the compositor pointer latched at the barrier
    /// (top edge) and the GNOME extension hiding it. A clean shutdown must
    /// always remove the cursor markers and release whichever side owns the
    /// pointer, on every shutdown path (window close, tray quit, SIGTERM,
    /// `cli shutdown`).
    #[test]
    fn a_clean_shutdown_releases_the_cursor_for_every_session_shape() {
        assert_eq!(
            shutdown_plan(0, false),
            ShutdownPlan {
                clear_cursor_state: true,
                end_remote_control: false,
                release_outgoing_capture: false,
            },
            "an idle service must still remove stale cursor markers"
        );
        assert_eq!(
            shutdown_plan(1, false),
            ShutdownPlan {
                clear_cursor_state: true,
                end_remote_control: true,
                release_outgoing_capture: false,
            },
            "a peer driving this machine must have its remote-control session disarmed"
        );
        assert_eq!(
            shutdown_plan(0, true),
            ShutdownPlan {
                clear_cursor_state: true,
                end_remote_control: false,
                release_outgoing_capture: true,
            },
            "a live outgoing capture must release the local grab before teardown"
        );
        assert_eq!(
            shutdown_plan(2, true),
            ShutdownPlan {
                clear_cursor_state: true,
                end_remote_control: true,
                release_outgoing_capture: true,
            },
            "both directions can be live and both must be released"
        );
    }

    /// The cursor markers must be removed by the shutdown path itself, not
    /// only by the field destructor: a hung portal teardown must not be able to
    /// skip them (release builds abort on panic and the launcher SIGKILLs a
    /// daemon that overstays its grace).
    #[test]
    fn the_shutdown_path_clears_the_cursor_state_before_any_backend() {
        let source = include_str!("service.rs");
        let start = source
            .find("log::info!(\"terminating service ...\")")
            .expect("shutdown block");
        // Bound the slice to the `run` body so the assertions below cannot be
        // satisfied by this test's own literals further down the file.
        let teardown = &source[start..];
        let end = teardown
            .find("\n    fn handle_frontend_request")
            .expect("next method after run");
        let teardown = &teardown[..end];
        let clear = teardown
            .find("self.cursor_hide.clear()")
            .expect("shutdown must clear the cursor state");
        let capture_terminate = teardown
            .find("self.capture.terminate().await")
            .expect("capture terminate");
        assert!(
            clear < capture_terminate,
            "cursor markers must be removed before the backend teardown"
        );
        assert!(
            teardown.contains("self.cursor_hide.shutdown()"),
            "shutdown must perform a final unconditional marker cleanup"
        );
    }

    #[test]
    fn removing_a_client_releases_the_portal_only_after_the_last_session() {
        assert!(should_release_after_last_client(0, 0));
        assert!(!should_release_after_last_client(1, 0));
        assert!(!should_release_after_last_client(0, 1));
    }

    /// Regression for the idle cursor latch: `activate_client` used to call
    /// `emulation.warm_up()` unconditionally, opening the GNOME RemoteDesktop
    /// portal just by starting Lan Mouse. Keep the call out of that function;
    /// incoming hand-offs warm the backend on `Entered` instead.
    #[test]
    fn activating_a_client_does_not_open_the_emulation_portal() {
        let source = include_str!("service.rs");
        let start = source.find("fn activate_client").expect("activate_client");
        let rest = &source[start..];
        let end = rest
            .find("\n    fn change_port")
            .or_else(|| rest.find("\n    fn "))
            .expect("next method");
        let body = &rest[..end];
        assert!(
            !body.contains("warm_up"),
            "activate_client must not call emulation.warm_up: {body}"
        );
    }

    #[test]
    fn incoming_teardown_releases_a_stale_grab_but_keeps_an_active_cursor_hide() {
        assert_eq!(
            incoming_teardown_plan(false),
            IncomingTeardownPlan {
                release_capture: true,
                clear_cursor_hide: true,
            },
            "the explicit-disconnect-to-top-edge regression: release the portal grab"
        );
        assert_eq!(
            incoming_teardown_plan(true),
            IncomingTeardownPlan {
                release_capture: false,
                clear_cursor_hide: false,
            },
            "an active outgoing capture must neither be released nor un-hide its cursor"
        );
    }

    #[test]
    fn a_confirmed_handoff_is_forgotten() {
        let mut handoff = ReturnHandoff::default();
        let now = Instant::now();
        handoff.request(addr(1), 7, None, now);
        assert!(handoff.is_pending(addr(1)));
        handoff.confirmed(addr(1));
        assert!(!handoff.is_pending(addr(1)));
        assert!(handoff.due(now + RETURN_RETRY_INTERVAL).is_empty());
    }

    #[test]
    fn a_handoff_is_retried_only_after_the_interval() {
        let mut handoff = ReturnHandoff::default();
        let now = Instant::now();
        handoff.request(addr(1), 7, None, now);
        assert!(
            handoff.due(now).is_empty(),
            "the request was just sent directly; no immediate retry"
        );
        assert!(
            handoff.due(now + RETURN_FIRST_RETRY / 2).is_empty(),
            "not due yet"
        );
        assert_eq!(handoff.next_due(), Some(now + RETURN_FIRST_RETRY));
        assert_eq!(
            handoff.due(now + RETURN_FIRST_RETRY),
            vec![(addr(1), 7, None)],
            "the same serial is retried (the peer re-confirms on a retried request)"
        );
    }

    /// A lost request is repaired fast, then the retries back off to the old
    /// interval; the whole budget still spans about two seconds.
    #[test]
    fn handoff_retries_back_off_from_a_fast_first_retry() {
        assert_eq!(return_retry_delay(1), RETURN_FIRST_RETRY);
        assert_eq!(return_retry_delay(2), RETURN_FIRST_RETRY * 2);
        assert_eq!(return_retry_delay(30), RETURN_RETRY_INTERVAL);
        let total: std::time::Duration = (1..RETURN_MAX_ATTEMPTS).map(return_retry_delay).sum();
        assert!(
            (std::time::Duration::from_millis(1500)..=std::time::Duration::from_millis(3000))
                .contains(&total),
            "the retry budget must stay about two seconds: {total:?}"
        );
        assert_eq!(ReturnHandoff::default().next_due(), None);
    }

    #[test]
    fn handoff_retries_are_bounded() {
        let mut handoff = ReturnHandoff::default();
        let mut now = Instant::now();
        handoff.request(addr(1), 1, None, now);
        let mut retries = 0;
        for _ in 0..100 {
            now += RETURN_RETRY_INTERVAL;
            retries += handoff.due(now).len();
        }
        assert_eq!(
            retries as u32,
            RETURN_MAX_ATTEMPTS - 1,
            "the first send is not a retry; retries must stop after the cap"
        );
        assert!(
            !handoff.is_pending(addr(1)),
            "an exhausted hand-off is dropped"
        );
    }

    /// Exhaustion must be reported to the service exactly once: it closes the
    /// incoming session (the only safe way to clear a latched remote-control
    /// suppression without risking a feedback loop).
    #[test]
    fn exhaustion_is_reported_exactly_once() {
        let mut handoff = ReturnHandoff::default();
        let mut now = Instant::now();
        handoff.request(addr(1), 1, None, now);
        for _ in 0..100 {
            now += RETURN_RETRY_INTERVAL;
            let _ = handoff.due(now);
        }
        assert_eq!(
            handoff.take_exhausted(),
            vec![addr(1)],
            "the session cleanup must run exactly once"
        );
        assert!(
            handoff.take_exhausted().is_empty(),
            "a later tick must not clean the same session again"
        );
        assert!(!handoff.is_pending(addr(1)));
    }

    /// A new crossing (new serial) gets a fresh retry budget instead of the
    /// leftovers of the previous episode.
    #[test]
    fn a_new_crossing_resets_the_retry_budget() {
        let mut handoff = ReturnHandoff::default();
        let mut now = Instant::now();
        handoff.request(addr(1), 1, None, now);
        // Spend almost the whole budget on the first episode.
        for _ in 0..(RETURN_MAX_ATTEMPTS - 2) {
            now += RETURN_RETRY_INTERVAL;
            let _ = handoff.due(now);
        }
        handoff.request(addr(1), 2, None, now);
        let mut retries = 0;
        for _ in 0..100 {
            now += RETURN_RETRY_INTERVAL;
            retries += handoff.due(now).len();
        }
        assert_eq!(
            retries as u32,
            RETURN_MAX_ATTEMPTS - 1,
            "the new episode must be retried for the full budget"
        );
    }

    #[test]
    fn a_later_crossing_starts_a_new_episode() {
        let mut handoff = ReturnHandoff::default();
        let mut now = Instant::now();
        handoff.request(addr(1), 1, None, now);
        for _ in 0..100 {
            now += RETURN_RETRY_INTERVAL;
            let _ = handoff.due(now);
        }
        // The user crosses again: a fresh request must be retried again.
        handoff.request(addr(1), 2, None, now);
        assert_eq!(
            handoff.due(now + RETURN_RETRY_INTERVAL),
            vec![(addr(1), 2, None)]
        );
    }

    #[test]
    fn retry_preserves_the_return_coordinate() {
        let mut handoff = ReturnHandoff::default();
        let now = Instant::now();
        handoff.request(addr(1), 7, Some(0.375), now);
        assert_eq!(
            handoff.due(now + RETURN_RETRY_INTERVAL),
            vec![(addr(1), 7, Some(0.375))]
        );
    }

    #[test]
    fn handoffs_are_tracked_per_session() {
        let mut handoff = ReturnHandoff::default();
        let now = Instant::now();
        handoff.request(addr(1), 1, None, now);
        handoff.request(addr(2), 2, None, now);
        handoff.confirmed(addr(1));
        let mut due = handoff.due(now + RETURN_RETRY_INTERVAL);
        due.sort_by_key(|(addr, ..)| addr.port());
        assert_eq!(
            due,
            vec![(addr(2), 2, None)],
            "only the unconfirmed session retries"
        );
    }

    #[test]
    fn an_unpinned_legacy_client_can_adopt_a_peer() {
        // Configured by address only: the first handshake pins the identity.
        assert!(reverse_client_compatible(Some("aa"), None));
        assert!(reverse_client_compatible(None, None));
    }

    #[test]
    fn a_pinned_client_only_matches_the_same_certificate() {
        assert!(reverse_client_compatible(Some("aa"), Some("aa")));
        assert!(!reverse_client_compatible(Some("bb"), Some("aa")));
        // Never replace a pin with a peer that somehow lost its fingerprint.
        assert!(!reverse_client_compatible(None, Some("aa")));
    }
}

/// Where a switch hotkey goes: `Some(None)` is this PC, `Some(Some(h))` a
/// client, `None` nothing (no such PC, or already there). `order` is the
/// enabled clients in device-list order; "next" goes through them and then
/// back to this PC.
fn switch_destination(
    order: &[ClientHandle],
    from: Option<ClientHandle>,
    target: crate::switch_hotkey::SwitchTarget,
) -> Option<Option<ClientHandle>> {
    use crate::switch_hotkey::SwitchTarget;
    let destination = match target {
        SwitchTarget::Home => None,
        SwitchTarget::Pc(n) => Some(*order.get(usize::from(n).checked_sub(1)?)?),
        SwitchTarget::Next => match from.and_then(|h| order.iter().position(|&o| o == h)) {
            None => Some(*order.first()?),
            Some(i) => order.get(i + 1).copied(),
        },
    };
    (destination != from || from.is_none() && destination.is_some()).then_some(destination)
}

#[cfg(test)]
mod switch_destination_tests {
    use super::switch_destination;
    use crate::switch_hotkey::SwitchTarget::{Home, Next, Pc};

    #[test]
    fn next_goes_through_the_pcs_and_back_home() {
        let order = [3, 7];
        assert_eq!(switch_destination(&order, None, Next), Some(Some(3)));
        assert_eq!(switch_destination(&order, Some(3), Next), Some(Some(7)));
        assert_eq!(
            switch_destination(&order, Some(7), Next),
            Some(None),
            "after the last: home"
        );
        assert_eq!(switch_destination(&[], None, Next), None, "no PC to go to");
    }

    #[test]
    fn a_number_picks_that_pc_and_zero_is_home() {
        let order = [3, 7];
        assert_eq!(switch_destination(&order, Some(3), Pc(2)), Some(Some(7)));
        assert_eq!(
            switch_destination(&order, Some(3), Pc(3)),
            None,
            "no third PC"
        );
        assert_eq!(
            switch_destination(&order, Some(3), Pc(1)),
            None,
            "already there"
        );
        assert_eq!(switch_destination(&order, Some(7), Home), Some(None));
        assert_eq!(switch_destination(&order, None, Home), None, "already home");
    }
}
