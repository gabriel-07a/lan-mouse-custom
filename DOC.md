# General Software Architecture

## Events

Each instance of lan-mouse can emit and receive events, where
an event is either a mouse or keyboard event for now.

The general Architecture is shown in the following flow chart:
```mermaid
graph TD
    A[Wayland Backend] -->|WaylandEvent| D{Input}
    B[X11 Backend] -->|X11Event| D{Input}
    C[Windows Backend] -->|WindowsEvent| D{Input}
    D -->|Abstract Event| E[Emitter]
    E -->|Udp Event| F[Receiver]
    F -->|Abstract Event| G{Dispatcher}
    G -->|Wayland Event| H[Wayland Backend]
    G -->|X11 Event| I[X11 Backend]
    G -->|Windows Event| J[Windows Backend]
```

> **Note (this fork):** the X11 box in the input path is historical. X11 input
> *capture* is not implemented here (the backend is a stub that always returns
> NotImplemented); X11 only provides input *emulation* (the dispatcher path). An
> X11 session can receive input from peers but cannot send its own input to them.

### Input
The input component is responsible for translating inputs from a given backend
to a standardized format and passing them to the event emitter.

### Emitter
The event emitter serializes events and sends them over the network
to the correct client.

### Receiver
The receiver receives events over the network and deserializes them into
the standardized event format.

### Dispatcher
The dispatcher component takes events from the event receiver and passes them
to the correct backend corresponding to the type of client.


## Transport, Discovery and Authorization

The current implementation does **not** use the old TCP request channel that
earlier revisions of this document described. The actual flow is:

- **Discovery**: UDP port **4245**. Instances broadcast a small announcement
  and answer probes. This is only a convenience/scan mechanism: a beacon is
  unauthenticated and must never be treated as proof of identity.
- **Direct cable**: on wired interfaces only, instances also announce over
  the IPv6 link-local multicast group `ff02::4c4d:4443` (UDP 4245) and listen
  for DTLS on each wired `fe80::` address. A configured, pinned peer heard
  there is dialed on the cable first, and a live link moves onto the cable
  when it appears and back to the network when it goes away (the new path
  must present the exact pinned certificate; the new transport is installed
  before the old one is closed). This is the only IPv6 use; everything else
  is IPv4-only. On Linux, NetworkManager drops a cable without DHCP and its
  link-local address; the service then activates its own user-owned profile
  `Lan Mouse direct cable` (IPv6 link-local only, no gateway, may be active
  on several cables at once, never
  auto-connected) on that device, only when the cable has carrier and no IPv4
  and either NetworkManager gave up or a peer was heard on it for 8 s without
  DHCP. NetworkManager gives each profile a different link-local address,
  so a Linux cable is only listened on and used once NetworkManager is done
  with it (IPv4 or activated); before that its announcements carry
  `cable_settled: false`, which the peer takes only as "a Lan Mouse peer is
  on this cable" (it triggers the takeover on both sides), never as an
  address to dial. A device the user disconnected by hand is left
  alone; the package's `prerm` deletes the profile. See `src/wired.rs`.
- **Transport**: one or more **DTLS-over-UDP** associations on port **4242**.
  Each side presents a self-signed certificate; the peer identity is the
  SHA-256 certificate fingerprint. Connections are direct, peer-to-peer, with
  no relay or central server.
- **Incoming authorization**: the listener accepts a certificate only when its
  fingerprint is authorized (manual device, authorized key, an address rule, a
  pairing window, or an approved pending request). A certificate change is
  surfaced as a pending request with the previous fingerprint.
- **Identity learning (TOFU)**: an outgoing connection to an unpinned client
  learns and pins the peer certificate. Incoming control is still denied until
  the user authorizes the device.
- **Permissions**: once the extended handshake is understood, both sides send
  `AuthRequest`/`AuthResponse` with the capabilities granted in each direction;
  revocation uses `AuthRevoke`.
- **Liveness**: `Ping`/`Pong` provides RTT and detects a dead peer; a watchdog
  closes the transport and the reconnect loop backs off.
- **Keyboard lock sync**: peers advertising `LOCK_SYNC` exchange
  `LockState { known, on }` (event id 23, bits `CAPS`/`NUM`); see "Keyboard
  locks" below.
- **Latency measurement**: peers advertising `LATENCY_PROBE` answer
  `LatencyProbe(seq)` (event id 21) with `LatencyReply(seq)` (id 22). The
  connecting side sends four probes per second and keeps a one-minute window,
  so the link reports round-trip percentiles and loss instead of one smoothed
  sample per ping round. Independently of the peer, each side measures the
  interval between motion datagrams it sends and between motion events it
  receives while the pointer moves. An irregular send interval points at the
  sender; a regular send interval with an irregular receive interval on the
  other machine points at the network. `lan-mouse cli list` prints the
  percentiles (`ClientState::latency` over IPC).
- **Low-latency tuning (Windows)**: `setsockopt(IP_TOS)` is ignored by
  Windows, so the outgoing socket is also attached to a qWAVE voice flow. While
  a peer link is up the Wi-Fi adapters are put in media streaming mode with the
  background scan disabled (the scan stalls traffic for 100 ms or more); the
  system reverts both when the WLAN handle closes, including on a crash. The
  process requests 1 ms timers so short runtime timers do not wait for the
  default ~15.6 ms tick. All of it is best effort and logged at debug level.
- **Edge hand-off extension**: peers advertising `EDGE_COORDINATE` may send
  `EnterAt { pos, serial, along }` with the normalised crossing coordinate
  (0.0 = top/left, 1.0 = bottom/right) so the receiver continues the pointer
  from the same point instead of jumping to the edge centre. The event id is
  additive and capability-gated: older peers keep receiving plain `Enter` and
  use the legacy fallback.
- **Instant return (`ENTRY_GUARDED`)**: a source advertising this bit drops
  its own activation residual (the reverse burst of the edge activation and the
  one backswing right after the first forward delta), recognised by its shape,
  not by a timer. A receiver then accepts a return push as soon as the pointer
  was moved 2 px into its screen; no return waits on elapsed time. A source
  without the bit gets a 16 px positional deadband instead, and a receiver
  without it keeps the source's timed 60/80 ms guard. The side whose capture
  ends gives its pointer back before sending key-ups and `Leave`, and the
  receiver disarms edge tracking in packet order, so a quick re-entry is never
  undone by the previous `Leave`. An unanswered return request is retried
  after 30 ms, doubling up to 300 ms (about 2 s in total).

A beacon advertising a fingerprint is displayed as *unverified* until the
fingerprint is known locally, pinned by a handshake, or accepted by the user.

The frontend never speaks this protocol directly: it talks to the local service
over IPC (Unix socket on Linux, loopback TCP on Windows).

### When the service cannot start

- **Windows IPC port.** The service listens on `127.0.0.1:5252`. Windows
  reserves random port ranges at boot (Hyper-V, WSL, Docker; see
  `netsh int ipv4 show excludedportrange protocol=tcp`); when 5252 falls in one
  the service listens on a free loopback port instead and writes it to
  `%LOCALAPPDATA%\lan-mouse\ipc-port`. Frontends try 5252, then that port.
- **DTLS port taken.** If UDP 4242 (or the configured port) cannot be bound,
  the service still starts, reports the reason to the window and binds the
  port as soon as it is free (checked every 5 s).
- **Any other start failure** (config, certificate, crash) is written by the
  daemon to `service-start-error.txt` (next to the IPC socket on Unix,
  `%LOCALAPPDATA%\lan-mouse` on Windows) and shown by the window instead of
  an endless "Connecting…". The file is removed once a service is up.
- **Always a service while the window is open.** The launcher (`lan-mouse`
  without arguments) starts the daemon and the window, and keeps checking:
  when the daemon it started exits, or no service answers on two checks in a
  row (e.g. Lan Mouse was reopened while the old service was still shutting
  down), it starts one, waiting 1 s, 2 s, … up to 30 s between attempts that
  do not last.
- **Quit stops every process, on every OS.** Quit (Settings or tray) asks
  the service to shut down over the IPC on a fresh connection and waits for
  it to go (window up to 5 s, launcher up to 3 s), so a service started by
  systemd, a logon task or an earlier launch whose window was only closed
  stops too; then the launcher stops and reaps its own daemon child. Closing
  the window keeps the service and the connection running.

## Problems
The general Idea is to have a bidirectional connection by default, meaning
any connected device can not only receive events but also send events back.

This way when connecting e.g. a PC to a Laptop, either device can be used
to control the other.

It needs to be ensured, that whenever a device is controlled the controlled
device does not transmit the events back to the original sender.
Otherwise events are multiplied and either one of the instances crashes.

To keep the implementation of input backends simple this needs to be handled
on the server level.

## Device State - Active and Inactive
To solve this problem, each device can be in exactly two states:

Either events are sent or received.

This ensures that
- a) Events can never result in a feedback loop.
- b) As soon as a virtual input enters another client, lan-mouse will stop receiving events,
which ensures clients can only be controlled directly and not indirectly through other clients.

## Connection State Shown by the Frontend

The device card (`lan-mouse-gpui/src/lib.rs`) derives its status badge,
spinner, action button and subtitle from the two link properties published by
the service:

- `active_addr`: an outgoing DTLS handshake completed (certificate verified or
  pinned). This is the only evidence of an outgoing link.
- `incoming_addr`: an incoming DTLS session was accepted; it does not prove the
  peer entered this screen or sends input.
- `alive`: the peer's "input emulation enabled" flag from its last `Pong`. It
  is also set optimistically after the handshake, so it is **not** a liveness
  signal and never triggers a "reconnecting" state.

Derived states: `Disconnected` (off, no incoming session), `Connecting…`
(enabled, no link yet; the subtitle only says "no answer yet" instead of
guessing firewall/DNS/approval), `Connected` (outgoing link; amber with
"emulation disabled on the other PC" when `alive` is false),
`Connected (bidirectional)` (both links) and `Peer connected` (incoming session
only; input is applied only after the peer enters this screen). The row offers
a single action per state (Connect / Cancel / Disconnect / Also connect).

Why a dial gets no answer is told apart where the evidence exists:
- `peer_port_closed` (with `unreachable_since`): the other PC answered the
  dial with ICMP "port unreachable", so it is on but Lan Mouse is not running
  there. The DTLS stack swallows that answer and times out like a PC that is
  off, so the dialing socket is wrapped (`ObservedUdp` in `src/connect.rs`) to
  note it; the dial then fails with `PortClosed` instead of `Timeout`. The card
  says "o outro PC está ligado, mas o Lan Mouse não está aberto nele" at once.
- silence: the PC is off, out of the network, or Lan Mouse is closed behind a
  firewall that drops the datagram (Windows by default does not answer). The
  card says so after `PEER_OFFLINE_AFTER_MS` without guessing among them.
- a certificate seen but this PC refused: pairing code, or "no longer accepts
  this PC" (`LAST_ERROR_NOT_ACCEPTED`).

Freshness of the last heartbeat (last `Pong`), explicit failure reasons and a
`remote_entered` flag need new optional fields in the IPC. The audit, the
remaining gaps and the recommended `ConnectionPhase` are documented in
[docs/client-connection-state.md](docs/client-connection-state.md).

## Clipboard
The clipboard is a separate subsystem (crate `input-clipboard`). A snapshot is
a set of canonical formats (`text/plain;charset=utf-8`, `text/html`,
`image/png`) and is transferred over the existing DTLS association as its own
frame type (12–15) with chunking, acknowledgements and retransmission. The sync
layer suppresses echoes by content hash.

OS integration:
- GNOME 50+ / Wayland: `org.freedesktop.portal.Clipboard` (requires a one-time
  consent, persisted with a restore token).
- Windows: `CF_UNICODETEXT`, `CF_HTML`, `PNG`/`CF_DIB`.
- wlroots: `wlr-data-control` (`input-clipboard/src/wayland.rs`).
- X11: `CLIPBOARD` selection (`input-clipboard/src/x11.rs`) with INCR support in
  both directions for large payloads; XFixes for reliable owner-change
  notifications when available (polling fallback otherwise). Files are not
  shared on X11.
- macOS (dormant, untested, unshipped): `NSPasteboard` with PNG and a
  TIFF-to-PNG fallback (`input-clipboard/src/macos.rs`).

## Windows capture internals

Pointer motion and barrier detection on Windows are driven by **raw input**
(`WM_INPUT`, relative mode), not by the cursor position reported to the low
level mouse hook:

- Windows clamps the cursor to the desktop, so `MSLLHOOKSTRUCT.pt` may never
  leave the monitor bounds. The old detector required such an out-of-bounds
  coordinate, which made edge hand-off depend on the OS build / DPI context
  (the Windows 10 to Windows 11 edge freeze). `outward_edge_crossing` instead
  checks "cursor is on the outermost desktop pixel **and** the raw delta points
  outward", which is clamp-agnostic.
- While a capture is active the raw delta is forwarded directly (converted to
  logical 96-DPI units by the entry monitor's scale). The hook's `pt` is not a
  per-event delta: it is an absolute clamped position, so using
  `pt - entry_point` froze the remote pointer once the local cursor hit the
  screen edge.
- The low level hook (`WH_MOUSE_LL`) still blocks input from local
  applications, forwards buttons/wheel, and performs `nCode < 0` handling. It
  never blocks on a full channel: Windows silently removes hooks that exceed
  `LowLevelHooksTimeout` (1 s since Windows 10 1709).
- The physical cursor is pinned to the entry point for the duration of the
  capture (re-pinned after every raw event), so it cannot drift into another
  monitor and the next hand-off starts from a known position.
- Input injected by lan-mouse itself is marked in
  `input_event::injection`; a barrier crossing within 120 ms of an injection is
  ignored, and the service sets a remote-active flag while a peer drives this
  machine. Together with the 350 ms post-release cooldown this prevents
  ping-pong at the shared border in bidirectional setups.
- The fallback path (raw input registration failed) keeps the old
  out-of-bounds detector and re-pins the cursor every event so its deltas are
  per-event rather than cumulative.

## Pointer speed (Windows capture)

Raw input reports mouse counts before the pointer speed chosen in Windows
settings is applied. When a capture begins, the Windows backend reads
`SPI_GETMOUSESPEED` and scales the forwarded relative motion by the matching
multiplier (1.0 at the default speed of 10), so the pointer keeps on the peer
the speed it has on the Windows screen. Absolute devices are not scaled, and
the "Enhance pointer precision" acceleration curve is not reproduced. The
per-client `sensitivity` still applies on top.

## Local cursor visibility

While a machine is driving a peer, its own pointer is hidden so the cursor
visually "moves" to the other screen instead of staying parked on the edge.

- **Windows**: a 1x1 topmost tool window (`WS_EX_TOPMOST | WS_EX_TOOLWINDOW |
  WS_EX_NOACTIVATE`) is created once, hidden, by the hook thread. On capture it
  is positioned under the pinned entry point, shown, and its `WM_SETCURSOR`
  handler calls `SetCursor(NULL)` and returns `TRUE`, which removes the pointer
  for as long as it stays over that window. On release the window is hidden;
  the next `WM_SETCURSOR` restores the normal cursor. A real window rather than
  `ShowCursor(FALSE)` is used because the display counter is global and an
  unbalanced call (crash, kill) can leave the cursor hidden system-wide, while
  the overlay is owned by the capture thread and disappears with the process.
- **Wayland wlroots/layer-shell**: the pointer cursor is set to `NULL` on
  grab; restoring it after release is compositor-dependent and should be
  validated on Sway/Hyprland. GNOME/Wayland (libei) has no API to hide the
  compositor-owned cursor, so it remains visible there.
- **X11**: the capture backend is not implemented in this fork.

The local cursor is only hidden on the *sending* side while a capture is
active; the receiving machine keeps the visible pointer, since that is what the
user is controlling.

After the peer hands control back, the receiving machine's pointer would stay
visible wherever the peer left it (usually at the shared edge). It is *parked*:

- **Windows**: when the remote session ends (`set_remote_peer(None)` after a
  peer was driving), the same overlay is shown under the current cursor
  position. The first physical mouse event (the low level hook sees no
  `LLMHF_INJECTED` flag) hides it again, before the event is passed on so a
  click without motion still reaches the window underneath. Injected motion
  that still lands after the park (the peer's last packets) moves the overlay
  with the pointer, since the overlay only hides a cursor that is under it. A
  peer entering again or a local capture starting also restores it.
- **GNOME**: the service writes the `cursor-park` marker for the bundled
  extension (see the README). It writes it at the return (`EdgeReturn`) and
  again when the peer confirms (`PeerLeft`); the extension takes the park
  origin anew on every rewrite and lets it follow the pointer for the 250 ms
  settle, so the peer's motion of the round trip (a diagonal return slides
  the cursor along the edge) is not mistaken for the local mouse. The
  heartbeat age is compared in microseconds (whole seconds aged it by up to
  a second), and if Mutter draws the pointer again while it should be hidden
  (`visibility-changed`), the extension re-applies its inhibitor.

On GNOME the sending side uses the same marker when control comes back to it:
the capture's heartbeat (`cursor-hide`) is replaced by `cursor-park`, written
first so the extension never sees neither file. The cursor therefore stays
hidden through the Enter/Leave flapping of a shared edge, and appears on the
first real local movement (more than 12 px, after a 250 ms settle). A fixed
post-leave grace used to keep the heartbeat for 4 s, which left the cursor
invisible while the user was already moving it on this screen.

## Keyboard locks (Caps Lock / Num Lock)

Caps Lock and Num Lock are one shared state across connected machines, so the
LED of every keyboard matches and typing on the peer follows the LED of the
keyboard in use.

- **Detect**: every 100 ms each machine reads its own lock state. Linux reads
  the keyboard LEDs in `/sys/class/leds/*::{capslock,numlock}/brightness`
  (driven by the compositor or X server, so GNOME, KDE, wlroots and X11 all
  work, without privileges); Windows reads the toggle bit of `GetKeyState`.
  `known` carries the locks a machine can observe: a lock missing on either
  side is never toggled blindly. The state is read again when a peer reports
  one: GNOME toggles the controlling PC's lock even for a captured key, so the
  peer gets both the key and the new state and must not toggle twice.
- **Tell**: a change made on a machine is sent as `LockState` to every peer
  that advertised `LOCK_SYNC`, over the outgoing connection when there is one,
  otherwise as a reply on the incoming session. When the pointer moves to a
  peer, the controlling machine sends its state too: the keyboard the user is
  typing on wins the hand-off.
- **Apply**: a different remote state is applied by injecting the lock key
  through the input-emulation backend (libei, wlroots, X11, the portal,
  Windows), so the OS toggles the lock and drives the LED itself. On Windows
  Num Lock is the extended scan code `0xE045`.
- **No loops**: a machine never re-sends a change it caused; after injecting it
  expects that state and treats observing it (within 2 s) as the echo. Some
  capture backends see injected keys while capturing, and forwarding them would
  toggle the peer back: the capture drops lock keys for 500 ms after an
  injection. On Windows the injected keys carry a tag (`dwExtraInfo`) instead,
  and the keyboard hook lets exactly those lock keys through to the local PC.
- **Configuration**: `sync_num_lock = false` in `config.toml` limits the sync
  to Caps Lock (useful on laptops without a numeric keypad).

On GNOME the first injection may need the RemoteDesktop portal consent, like
the first input received from a peer.

## Screen layout and edge mapping

Each crossing coordinate on the wire (`EnterAt` / `LeaveAt` `along`) is a
fraction of the *sender's* desktop edge (its bounding box over all monitors:
0.0 = top/left, 1.0 = bottom/right). Passed through unchanged, leaving at the
middle of one desktop enters at the middle of the other.

- **Proportional mapping** (the default): once both layouts are known, the
  capture maps the stretch of its edge covered by the monitors flush with that
  side onto the peer's facing stretch, instead of passing the fraction through.
  Bounding-box fractions alone would leave part of a desktop unreachable when
  the facing monitor is shorter than the box (e.g. a 768 px monitor next to a
  taller second monitor). Without both layouts the fraction passes through.

- **Layout exchange**: peers that advertise `DISPLAY_LAYOUT` send their
  monitors every 3 s as `Display { generation, index, count, x, y, width,
  height }` events (one per monitor, at most 16; `generation` changes with the
  layout so parts of two layouts never mix), over the outgoing connection when
  there is one, otherwise as replies on the incoming session. The monitors come
  from the capture backend, in the coordinates its crossing fractions use:
  portal zones (libei), `xdg_output` logical geometry (layer-shell), or
  `EnumDisplayMonitors` physical pixels (Windows). The frontend gets them as
  `ClientState::peer_displays` and `FrontendEvent::LocalDisplays`.
- **Literal mapping**: `edge_mapping = { mode = "literal", offset = N }` on a
  client places the peer's desktop pixel for pixel next to this one, its edge
  starting `N` pixels along this desktop's edge (negative: before it). The
  capture converts its own fraction to the peer's before sending `EnterAt`
  and the peer's `LeaveAt` fraction back to its own, so the peer needs no
  knowledge of the mapping. A crossing beyond the shared stretch enters at its
  nearest end. Without both layouts the fraction passes through unchanged.
- **Complementary placements**: when the user sets a position or mapping
  (`UpdatePosition` / `UpdateEdgeMapping`), the client is stamped with
  `placement_changed_at` (Unix ms) and the PC sends `Placement { pos,
  literal, offset, changed_at }` to peers advertising `PLACEMENT_SYNC`, right
  away and again every 3 s with the layout. A peer whose own placement of
  this PC is older (or was never set) adopts it mirrored: the opposite side
  and the negated offset, keeping the sender's stamp so the echo changes
  nothing. Each PC still converts only the crossings of the pointer leaving
  it.
- **Editor**: the GUI's **Screens** button draws both desktops to scale; the
  peer is dragged to a side (and, in the literal mode, along it) and saved as
  `UpdatePosition` + `UpdateEdgeMapping`.

## Connection log and collecting logs

Every PC keeps a connection log, always on:
`$XDG_STATE_HOME/lan-mouse/connection.jsonl` (`%LOCALAPPDATA%\lan-mouse\`
on Windows), one JSON object per line with `ts`, `ts_us` and `kind`,
rotated at 4 MiB into `.1` and `.2`. No input content is written, only
counts and timings.

| kind | what |
|---|---|
| `service.start` | version, commit, OS |
| `handoff.receiver` | first 3 s after a peer entered: input arrival gaps (p50/p90/p99/max, the worst with their time), injection time, `first_input_us`, `slow` (a gap ≥ 50 ms) |
| `handoff.controller` | first 3 s after this PC's mouse crossed: OS capture gaps (`capture`), send gaps and send time (`send`), `enter_ack_us` |
| `link` | every 10 s per live link: RTT, jitter, loss, probe and input-cadence percentiles |
| `host` | every 10 s while a link is up: Wi-Fi (Linux `/proc/net/wireless`; Windows WLAN API quality, RSSI, rates, PHY), network tuning, backend status |
| `link.up` / `link.down`, `backend.restart`, `clock.jump` | lifecycle; `clock.jump` is the wall clock running ahead of the monotonic one (a suspend) |
| `rtt.spike` | a latency probe round trip of 15 ms or more, with its time (at most 20 per 10 s): above ~10 ms the cursor on the other PC feels behind |
| `loop.stall` | the service's event loop woke up 50 ms or more late (at most 30 per 10 s) |

The Enter serial is in both hand-off summaries, so the two sides line up:
a gap in the controller's `capture` too is a hand that paused, a gap only
in `send` a busy sender, a gap only at the receiver the network.

**Service log**: the daemon also writes everything it logs (the
`LAN_MOUSE_LOG_LEVEL` lines, default `info`) to `service.log` in the same
directory, rotated at 2 MiB into `.1` and `.2`; a panic is added as one
`PANIC` line. stderr still gets every line (the systemd journal on Linux),
but on Windows the daemon has no console, so this file is the only place
its log survives.

**Collecting both PCs' logs**: Settings → "Collect logs from both PCs" or
`lan-mouse cli collect-logs` writes this PC's diagnostic report (with the
end of its connection log and of its service log) and sends `LogRequest` to every connected
peer advertising `LOG_SHARE`. The peer answers with its own report as
clipboard transfer frames behind the first byte `0xC0`: the same chunking,
acknowledgements and retransmission as a copy, but outside the clipboard
(no clipboard permission or sync needed). It is saved as
`reports/lan-mouse-peer-<name>-<time>.txt` next to the local one.
`scripts/analyze-connection-log.py <files>` lines up both sides and lists
the stalled hand-offs with their likely cause.

## Keeping the round trip low

- **WMM voice queue**: outgoing link sockets are marked DSCP CS6 (48) on
  Linux; Windows uses its QoS2 voice flow (CS7). CS6 is user priority 6
  (AC_VO) under both the legacy `DSCP >> 3` mapping and RFC 8325, unlike EF
  (46), which legacy mappings put in AC_VI. AC_VO has the shortest
  contention window and no frame aggregation.
- **Keep the Wi-Fi awake** (`keep_wifi_awake`, default on; Settings,
  `SetKeepWifiAwake`): while a link is up, an unregistered `LatencyProbe`
  (sequence bit 31 set) goes out every 25 ms between the measured probes; the
  peer answers it, so both radios keep traffic flowing and never doze when
  motion starts. The answers are ignored by the statistics. On Linux the
  service also checks the Wi-Fi power save (`iw`) and, if it is on, turns it
  off in the NetworkManager profile (`802-11-wireless.powersave 2`), which
  applies from the next connection: NetworkManager cannot reapply it live
  and the service never reconnects behind the user's back. Isolated
  (test) services never touch the network settings.
- Beyond software: a cable on one PC, a fixed access point (BSSID) and, on
  the router, WMM on, TWT and band steering off.

## Symmetric roles
Every instance runs both a listener and an outgoing connection, so *server* and
*client* above only describe who initiates a given DTLS session — not a fixed
role. With a client entry on each side, either device can control the other.

The handoff is coordinated with a serial number: the side that captures sends
`Enter` with a monotonically increasing serial and retransmits it until the
peer answers with `Ack(serial)`. The receiver deduplicates retransmissions and
releases its own capture exactly once. `Leave` returns control.

## Persistent State and Clean Install

Everything Lan Mouse persists for one user lives in a directory literally
called `lan-mouse`; there is no database and no registry-based device state.
Clients, `[[devices]]` (per-direction policies and capabilities),
`[[address_rules]]`, `authorized_fingerprints` and `[[denied]]` are all inside
`config.toml`. Pending approval requests and the pairing window are in-memory
only and disappear on restart.

| OS | Config, identity and audit | Extra runtime state |
| --- | --- | --- |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/lan-mouse/` (`config.toml`, `lan-mouse.pem`), `${XDG_STATE_HOME:-~/.local/state}/lan-mouse/` (`audit.jsonl`, `connection.jsonl`, `service.log`) | portal consent tokens in the state directory (`input-capture.token`, `remote-desktop.token`, `clipboard.token`), migrated from the legacy `${XDG_CACHE_HOME:-~/.cache}/lan-mouse/` |
| Windows | `%LOCALAPPDATA%\lan-mouse\` (`config.toml`, `lan-mouse.pem`, `audit.jsonl`, `connection.jsonl`, `service.log`) | installation itself: `%PROGRAMFILES64%\Lan Mouse`, shortcuts, `HKLM` keys, firewall rule `Lan Mouse` |

**Upgrade vs fresh install.** Package upgrades intentionally keep the user's
configuration. A *fresh* install must not resurrect devices from an older
build. Cleaning is **reversible by default**: the app-owned directories are
renamed to a sibling `lan-mouse.bak-<timestamp>` (atomic same-directory
rename), so the next start sees a pristine config while the old devices,
certificate and audit log are preserved in the backup and can be restored by
renaming it back. Permanent deletion requires an explicit `--purge` /
`/PURGEUSERDATA`.

- **Windows installer** (`installer/windows/lan-mouse-custom.nsi`): stops the
  GUI and the daemon it spawned (`taskkill /T /F`), detects leftovers in
  `%LOCALAPPDATA%\lan-mouse` / `%APPDATA%\lan-mouse` and asks before cleaning
  them (interactive default: move to `lan-mouse.bak-<yyyyMMdd-HHmmss>`).
  Silent installs clean by default; `/KEEPUSERDATA` preserves the
  configuration, `/CLEANUSERDATA` forces a clean install and
  `/PURGEUSERDATA` deletes the old data permanently instead of backing it up.
  The previous `$INSTDIR` is wiped before extraction so stale binaries cannot
  mix with the new build. The uninstaller moves the same user-data directories
  to a backup (silent: yes, `/KEEPUSERDATA` keeps them in place,
  `/PURGEUSERDATA` deletes them).
- **`lan-mouse --reset-config [--dry-run] [--purge]`** (`src/reset.rs`,
  handled in `src/config.rs` before `Config::new` creates anything): moves the
  config, state and legacy cache directories of the current user
  to timestamped `lan-mouse.bak-<unix timestamp>` siblings (`--purge` deletes
  them instead). It refuses to run while the service is running, only touches
  paths whose final component is exactly `lan-mouse`, does not follow symlinks,
  prints every path and never touches custom `--config` / `--cert-path`
  locations.
- **Linux `.deb`**: maintainer scripts never modify home directories (dpkg runs
  as root and cannot know which users ran the app). `postrm purge` prints the
  per-user paths and how to reset; `scripts/install-clean.sh`
  (`--dry-run`/`--yes`/`--purge`) is the scripted equivalent for Linux and
  also defaults to a reversible backup.

See [docs/audit-fresh-install.md](docs/audit-fresh-install.md) for the exact
path table, the fresh-install/upgrade/uninstall matrix and the remaining risks
(multi-user machines, elevated installs, custom paths, portal tokens, TCC).

## Multi-OS Testing Strategy
Testing combinations across Linux, Windows 10, and Windows 11 uses three layers:
1. **Cross-platform geometry & protocol tests (`cargo test --workspace`):**
   - `input-emulation/src/absolute.rs`: virtual desktop bounding box, clamping, `0..=65535` normalization, and DPI logical/physical conversion.
   - `input-capture/src/windows/display_util.rs`: multi-monitor barrier crossing and origin clamping, plus the clamped-cursor detector (`outward_edge_crossing`: cursor on the outermost pixel + raw delta pointing outward) used when Windows never reports a coordinate outside the monitor bounds.
   - `src/connect.rs`: full end-to-end loopback tests (`Capture` + `DummyInputCapture` → DTLS → `LanMouseListener` → `Emulation` + `ClipboardFrame`).
   - `src/desk_sim/` (desk simulator): two or more real `Service` instances in one test process, with virtual screens replacing the capture/emulation backends (plugged in through `InputCapture::from_backend` / `InputEmulation::from_backend`, whose backend traits are public for this). Each PC also gets an in-memory clipboard and optional OS quirk models (GNOME/Windows `Personality`). Scenarios move a simulated mouse, copy and paste, and assert which screen shows the cursor, where, and what a paste inserts; see `docs/testing/desk-simulator.md`.
2. **Real Windows kernel & session CI (`.github/workflows/rust.yml` and `release.yml`):**
   - Runs on both `windows-2022` (Windows 10 / Server 2022 kernel) and `windows-2025` (Windows 11 24H2 / Server 2025 kernel) using MSYS2 `UCRT64`.
   - `tests/windows_input.rs` exercises real `SendInput`, `GetCursorPos`, `WH_MOUSE_LL`, and `WH_KEYBOARD_LL` hooks on the runner's desktop session, and checks that the local pointer is hidden while a capture is active and restored after release (`GetCursorInfo`).
   - `release.yml` runs the silent install (`/S`), the `lan-mouse.exe doctor --probe --json` probe, an update over a running install (the installer must start Lan Mouse again) and the silent uninstaller in separate steps, checks every exit code, uploads stdout/stderr plus the installer log as diagnostics, and publishes SHA-256 checksums for all artifacts.
3. **Local KVM/QEMU lab (`scripts/vm-test-lab.sh`):**
   - Generates `quickemu`/QEMU configurations for Windows 10 and Windows 11 (with virtual TPM 2.0, Secure Boot, and QXL multi-head virtual monitors for mixed-DPI testing) plus pre-paired `config.toml` files using `trusted_ips`.

## Releases

Versions follow SemVer with a beta channel: `v0.3.0-beta.1 < v0.3.0-beta.2 <
v0.3.0`. The version being worked on is the one in `Cargo.toml` (kept equal in
`lan-mouse-gpui/Cargo.toml` and the installer's `APPVERSION` fallback).

- **Publishing** is manual: Actions → Release → Run workflow, channel `beta` or
  `stable`. `scripts/release.py plan` (job `prepare`) picks the tag:
  - `beta`: the next `v<version>-beta.N`, published as a pre-release;
  - `stable`: `v<version>`, refused unless HEAD is the commit of the latest
    beta of that version, and refused once that version is released (bump
    `Cargo.toml` first).
- **Gate:** the `Publish` job needs the plan, the whole commit CI
  (`rust.yml`, called as a reusable workflow: every OS, tests, clippy,
  coverage floor, e2e, the GPUI frontend, the installer script) and both
  builds, including the Windows installer smoke tests (install, update over a
  running install with relaunch, uninstall).
- **Notes:** `docs/releases/<version>.md` holds the hand-written summary in
  Portuguese (required). The planner appends, after `<!-- changes -->`, the
  commits since the previous release in this history (for a stable release,
  the previous stable one), grouped by conventional-commit type. The app shows
  only the summary.
- **Builds** get `LAN_MOUSE_RELEASE_VERSION` (e.g. `0.3.0-beta.2`): the window
  and `doctor` show it and the updater compares against it. A build without it
  (local `cargo build`) counts as older than every release of its version.
  The `.deb` is versioned `0.3.0~beta.2` (sorts before `0.3.0`), but its file
  name uses `-` because GitHub renames `~` in release assets.
- **Updater** (`lan-mouse-gpui/src/update.rs`): offers the newest newer
  version, betas only with "Receive test versions" on. Old test builds named
  `<name>-<sha>` belong to no channel and are ignored.
- Run the planner in CI or in a clone with this fork's tags only: a clone that
  also fetched upstream's tags (`v0.3.0` … `v0.11.0`, 2023) sees those
  numbers as released.

