use input_event::{Event as InputEvent, KeyboardEvent, PointerEvent};
use num_enum::{IntoPrimitive, TryFromPrimitive, TryFromPrimitiveError};
use std::{
    fmt::{Debug, Display, Formatter},
    mem::size_of,
};
use thiserror::Error;

pub mod clipboard;

/// defines the maximum size an encoded event can take up
/// this is currently the pointer motion event
/// type: u8, time: u32, dx: f64, dy: f64
pub const MAX_EVENT_SIZE: usize = size_of::<u8>() + size_of::<u32>() + 2 * size_of::<f64>();

/// Wire protocol version implemented by this build. Bump when a change is
/// not representable as an additive, backward-compatible extension.
pub const PROTO_VERSION: u8 = 1;

/// Optional protocol features advertised in [`ProtoEvent::Hello`].
///
/// Bits are reserved for features that require both peers to opt in. A
/// peer that does not understand a bit simply ignores it.
pub mod capabilities {
    /// Reserved: batching several input events into one datagram.
    pub const BATCHED_INPUT: u32 = 1 << 0;
    /// Reserved: clock synchronisation for end-to-end latency measurement.
    pub const TIME_SYNC: u32 = 1 << 1;
    /// Reserved: keyboard layout negotiation.
    pub const KEYMAP_V1: u32 = 1 << 2;
    /// The peer echoes `Enter` serials back in [`super::ProtoEvent::Ack`] and
    /// drops duplicate serials. Peers without this bit predate the serial
    /// field: they ignore `Ack` and never acknowledge an `Enter`, so the
    /// sender must not wait for one (that would tear down a healthy grab).
    pub const ENTER_ACK: u32 = 1 << 3;
    /// The peer speaks the clipboard sync extension (frames 12-15).
    /// Legacy peers cannot decode those frames, so nothing must be offered
    /// to them.
    pub const CLIPBOARD: u32 = 1 << 4;
    /// The peer understands the permission negotiation events
    /// ([`super::ProtoEvent::AuthRequest`], [`super::ProtoEvent::AuthResponse`]
    /// and [`super::ProtoEvent::AuthRevoke`]). Legacy peers close the
    /// connection on an unknown event id, so these must only be sent when the
    /// peer advertised this bit.
    pub const PERMISSIONS: u32 = 1 << 5;
    /// The peer sends return hand-off requests as `Leave(serial)` with a
    /// non-zero serial and reserves `Leave(0)` for the plain release
    /// confirmation. Peers without this bit (including older builds that
    /// already speak [`capabilities::ENTER_ACK`]) may use `Leave(0)` as the
    /// actual release request, so the receiver must keep honouring it.
    pub const SERIALIZED_LEAVE: u32 = 1 << 6;
    /// The peer understands [`super::ProtoEvent::EnterAt`] and can position
    /// the cursor at the exact point along the entry edge where it crossed.
    /// Legacy peers close the connection on an unknown event id, so this event
    /// must only be sent when the peer advertised this bit.
    pub const EDGE_COORDINATE: u32 = 1 << 7;
    /// The peer understands [`super::ProtoEvent::LeaveAt`] and can put the
    /// returning cursor back at the exact point along the exit edge. Legacy
    /// peers close the connection on an unknown event id, so this event must
    /// only be sent when the peer advertised this bit.
    pub const RETURN_COORDINATE: u32 = 1 << 8;
    /// The peer appends its application version to [`super::ProtoEvent::Hello`]
    /// so both ends can reject incompatible application versions before input
    /// is forwarded.
    pub const VERSION_INFO: u32 = 1 << 9;
    /// The peer answers [`super::ProtoEvent::LatencyProbe`] with a
    /// [`super::ProtoEvent::LatencyReply`] carrying the same sequence number,
    /// so the sender can measure the round-trip time of individual datagrams
    /// (percentiles and loss, not just one smoothed sample per ping round).
    /// Legacy peers close the connection on an unknown event id, so probes
    /// must only be sent when the peer advertised this bit.
    pub const LATENCY_PROBE: u32 = 1 << 10;
    /// The peer understands [`super::ProtoEvent::LockState`] and keeps its
    /// Caps Lock / Num Lock in sync with the other machine. Legacy peers close
    /// the connection on an unknown event id, so the event must only be sent
    /// when the peer advertised this bit.
    pub const LOCK_SYNC: u32 = 1 << 11;
    /// The peer accepts copied files and folders on the clipboard
    /// ([`super::clipboard::MIME_FILES`]). Older peers reject a clipboard
    /// frame with an unknown format id, so files are left out of what is
    /// offered to a peer without this bit.
    pub const CLIPBOARD_FILES: u32 = 1 << 12;
    /// The peer understands [`super::ProtoEvent::Display`] and shares its
    /// monitor layout, so each side can draw the other's screens and map a
    /// crossing pixel for pixel. Legacy peers close the connection on an
    /// unknown event id, so the event must only be sent when the peer
    /// advertised this bit.
    pub const DISPLAY_LAYOUT: u32 = 1 << 13;
    /// The peer understands [`super::ProtoEvent::Placement`] and keeps the two
    /// PCs' placements of each other complementary (left on one side, right on
    /// the other). Legacy peers close the connection on an unknown event id,
    /// so the event must only be sent when the peer advertised this bit.
    pub const PLACEMENT_SYNC: u32 = 1 << 14;
    /// The peer answers [`super::ProtoEvent::LogRequest`] with its
    /// diagnostic logs as [`super::log_frames`] frames, and accepts them.
    /// Legacy peers close the connection on an unknown event id, so the
    /// request must only be sent when the peer advertised this bit.
    pub const LOG_SHARE: u32 = 1 << 15;
    /// The peer, as the source of a hand-off, drops the reverse residual of
    /// its own edge activation (compositor warp / touchpad backswing) before
    /// it reaches the receiver. A receiver can then accept a return push as
    /// soon as the pointer was moved into its screen, with no settling wait;
    /// a source without the bit gets a wider positional deadband instead.
    pub const ENTRY_GUARDED: u32 = 1 << 16;
}

/// Diagnostic logs sent to a peer that asked for them
/// ([`ProtoEvent::LogRequest`]). They travel as clipboard transfer frames
/// ([`crate::clipboard::ClipboardFrame`], same chunking and
/// acknowledgements) behind this first byte, so they never reach the
/// clipboard and do not depend on its permission.
pub mod log_frames {
    /// First byte of a log frame; the encoded clipboard frame follows.
    pub const FRAME: u8 = 0xC0;

    pub const fn is_log_frame(first: u8) -> bool {
        first == FRAME
    }
}

/// Bits of [`ProtoEvent::LockState`].
pub mod lock_bits {
    pub const CAPS: u8 = 1 << 0;
    pub const NUM: u8 = 1 << 1;
}

/// Features this build can use when the peer also advertises them.
pub const CAPABILITIES: u32 = capabilities::ENTER_ACK
    | capabilities::CLIPBOARD
    | capabilities::PERMISSIONS
    | capabilities::SERIALIZED_LEAVE
    | capabilities::EDGE_COORDINATE
    | capabilities::RETURN_COORDINATE
    | capabilities::VERSION_INFO
    | capabilities::LATENCY_PROBE
    | capabilities::LOCK_SYNC
    | capabilities::CLIPBOARD_FILES
    | capabilities::DISPLAY_LAYOUT
    | capabilities::PLACEMENT_SYNC
    | capabilities::LOG_SHARE
    | capabilities::ENTRY_GUARDED;

/// error type for protocol violations
#[derive(Debug, Error)]
pub enum ProtocolError {
    /// event type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidEventId(#[from] TryFromPrimitiveError<EventType>),
    /// position type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidPosition(#[from] TryFromPrimitiveError<Position>),
    /// the buffer ended before the event was fully decoded
    #[error("truncated event: not enough bytes to decode")]
    Truncated,
    /// an edge coordinate was not a finite number
    #[error("invalid edge coordinate: `{0}`")]
    InvalidCoordinate(f32),
}

/// Position of a client
#[derive(Clone, Copy, Debug, TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Display for Position {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

/// Application version exchanged in [`ProtoEvent::Hello`].
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct AppVersion {
    pub major: u16,
    pub minor: u16,
    pub patch: u16,
}

impl AppVersion {
    pub const fn new(major: u16, minor: u16, patch: u16) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// Parse a Cargo `CARGO_PKG_VERSION` string. Invalid segments become 0;
    /// compatibility policy treats a malformed/absent version as legacy.
    pub fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts.next()?.split('-').next()?.parse().ok()?;
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

impl Display for AppVersion {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// main lan-mouse protocol event type
#[derive(Clone, Copy, Debug)]
pub enum ProtoEvent {
    /// notify a client that the cursor entered its region at the given position.
    /// `serial` is echoed back in [`ProtoEvent::Ack`] so the sender can
    /// retransmit a lost `Enter` and the receiver can drop duplicates.
    /// Peers predating the serial field send only the position; the decoder
    /// accepts that (serial `0`) for backward compatibility.
    Enter { pos: Position, serial: u32 },
    /// Like [`ProtoEvent::Enter`], but also carries the normalised position
    /// along the entry edge (`along`: 0.0 = top/left, 1.0 = bottom/right) so
    /// the receiver can continue the pointer from where it crossed instead of
    /// jumping to the edge centre. Only sent to peers advertising
    /// [`capabilities::EDGE_COORDINATE`].
    EnterAt {
        pos: Position,
        serial: u32,
        along: f32,
    },
    /// notify a client that the cursor left its region
    /// [`ProtoEvent::Ack`] with the same serial is used for synchronization between devices
    Leave(u32),
    /// Like [`ProtoEvent::Leave`], but also carries the normalised position
    /// along the edge where the remote pointer exited (`along`: 0.0 =
    /// top/left, 1.0 = bottom/right). Only sent to peers advertising
    /// [`capabilities::RETURN_COORDINATE`], so the host can put its cursor back
    /// at that point instead of the old entry point.
    LeaveAt { serial: u32, along: f32 },
    /// acknowledge of an [`ProtoEvent::Enter`] or [`ProtoEvent::Leave`] event
    Ack(u32),
    /// Input event
    Input(InputEvent),
    /// Ping event for tracking unresponsive clients.
    /// A client has to respond with [`ProtoEvent::Pong`].
    Ping,
    /// Response to [`ProtoEvent::Ping`]. `alive` is true if emulation is
    /// enabled / available.
    ///
    /// Peers from this fork append the optional capabilities they support.
    /// Legacy peers send only the bool, and their decoders ignore the
    /// trailing bytes, which is why this extension cannot break them (unlike
    /// a new event type: releases before `Hello` existed close the
    /// connection when they see an unknown event id).
    Pong {
        alive: bool,
        capabilities: Option<u32>,
    },
    /// Build identification for the sending peer. Sent by the
    /// connect side once after the connection authenticates, and
    /// echoed back by the listen side in reply, so each end can
    /// display the peer's build hash and warn (soft) on mismatch.
    /// `commit` is the 8-byte ASCII short commit hash from
    /// `shadow_rs`'s `SHORT_COMMIT`.
    ///
    /// `proto_version` and `capabilities` are only present on peers
    /// that support the extended handshake; a legacy 8-byte `Hello`
    /// decodes with version `0` and no capabilities.
    Hello {
        commit: [u8; 8],
        proto_version: u8,
        capabilities: u32,
        /// Optional application version appended by new peers. `None` for
        /// legacy peers (and preserved as such through roundtrips).
        app_version: Option<AppVersion>,
    },
    /// Announces or updates the permissions this side grants to the peer and
    /// expects from it. Only sent when the peer advertises
    /// [`capabilities::PERMISSIONS`]. Idempotent: a new request replaces the
    /// previous grants for that session.
    AuthRequest {
        /// per-connection identifier so stale updates can be ignored
        session_id: u128,
        /// capabilities this side grants the peer in the incoming direction
        incoming_caps: u8,
        /// capabilities this side expects/uses in the outgoing direction
        outgoing_caps: u8,
    },
    /// Reciprocal grant, sent in reply to [`ProtoEvent::AuthRequest`].
    AuthResponse {
        session_id: u128,
        incoming_caps: u8,
        outgoing_caps: u8,
    },
    /// Tears down the permission grants of a session (device revoked, link
    /// released). `reason` is a small enum: 0 = revoked, 1 = released,
    /// 2 = policy changed to deny.
    AuthRevoke { session_id: u128, reason: u8 },
    /// Round-trip probe. The receiver echoes the sequence number back in a
    /// [`ProtoEvent::LatencyReply`] without any other side effect. Only sent
    /// to peers advertising [`capabilities::LATENCY_PROBE`].
    LatencyProbe(u32),
    /// Echo of a [`ProtoEvent::LatencyProbe`] sequence number.
    LatencyReply(u32),
    /// Keyboard lock state of the sender ([`lock_bits`]). `known` holds the
    /// locks the sender can observe; only those bits of `on` are meaningful.
    /// Only sent to peers advertising [`capabilities::LOCK_SYNC`].
    LockState { known: u8, on: u8 },
    /// One monitor of the sender's desktop, part `index` of a layout of
    /// `count` monitors, in the coordinates its crossing coordinates use
    /// (physical pixels on Windows, logical pixels on Wayland). `generation`
    /// changes with every new layout so parts of two layouts are never mixed.
    /// Only sent to peers advertising [`capabilities::DISPLAY_LAYOUT`].
    Display {
        generation: u8,
        index: u8,
        count: u8,
        x: i32,
        y: i32,
        width: u16,
        height: u16,
    },
    /// Where the sender placed the receiver: `pos` is the receiver's side on
    /// the sender's desk; `literal` selects the pixel-for-pixel crossing with
    /// the receiver's edge starting `offset` px along the sender's edge.
    /// `changed_at` (Unix ms) is when the user set it; the newer placement
    /// wins on both PCs. Only sent to peers advertising
    /// [`capabilities::PLACEMENT_SYNC`].
    Placement {
        pos: Position,
        literal: bool,
        offset: i32,
        changed_at: u64,
    },
    /// Asks the peer for its diagnostic logs (`serial` tells requests
    /// apart). Only sent to peers advertising [`capabilities::LOG_SHARE`].
    LogRequest { serial: u32 },
}

impl Display for ProtoEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoEvent::Enter { pos, serial } => write!(f, "Enter({pos}, {serial})"),
            ProtoEvent::EnterAt { pos, serial, along } => {
                write!(f, "EnterAt({pos}, {serial}, along={along:.3})")
            }
            ProtoEvent::Leave(s) => write!(f, "Leave({s})"),
            ProtoEvent::LeaveAt { serial, along } => {
                write!(f, "LeaveAt({serial}, along={along:.4})")
            }
            ProtoEvent::Ack(s) => write!(f, "Ack({s})"),
            ProtoEvent::Input(e) => write!(f, "{e}"),
            ProtoEvent::Ping => write!(f, "ping"),
            ProtoEvent::Pong {
                alive,
                capabilities,
            } => {
                write!(
                    f,
                    "pong: {}",
                    if *alive { "alive" } else { "not available" }
                )?;
                if let Some(capabilities) = capabilities {
                    write!(f, " (caps={capabilities:#x})")?;
                }
                Ok(())
            }
            ProtoEvent::Hello {
                commit,
                proto_version,
                capabilities,
                app_version,
            } => {
                let s = std::str::from_utf8(commit).unwrap_or("????????");
                let version = app_version
                    .map(|version| format!(", app={version}"))
                    .unwrap_or_default();
                write!(
                    f,
                    "Hello({s}, v{proto_version}, caps={capabilities:#x}{version})"
                )
            }
            ProtoEvent::AuthRequest {
                session_id,
                incoming_caps,
                outgoing_caps,
            } => write!(
                f,
                "AuthRequest(session={session_id:#x}, in={incoming_caps:#x}, out={outgoing_caps:#x})"
            ),
            ProtoEvent::AuthResponse {
                session_id,
                incoming_caps,
                outgoing_caps,
            } => write!(
                f,
                "AuthResponse(session={session_id:#x}, in={incoming_caps:#x}, out={outgoing_caps:#x})"
            ),
            ProtoEvent::AuthRevoke { session_id, reason } => {
                write!(f, "AuthRevoke(session={session_id:#x}, reason={reason})")
            }
            ProtoEvent::LatencyProbe(seq) => write!(f, "LatencyProbe({seq})"),
            ProtoEvent::LatencyReply(seq) => write!(f, "LatencyReply({seq})"),
            ProtoEvent::LockState { known, on } => {
                write!(f, "LockState(known={known:#04b}, on={on:#04b})")
            }
            ProtoEvent::Display {
                generation,
                index,
                count,
                x,
                y,
                width,
                height,
            } => write!(
                f,
                "Display({generation}, {index}/{count}, {width}x{height}+{x}+{y})"
            ),
            ProtoEvent::Placement {
                pos,
                literal,
                offset,
                changed_at,
            } => write!(
                f,
                "Placement({pos}, literal={literal}, offset={offset}, at={changed_at})"
            ),
            ProtoEvent::LogRequest { serial } => write!(f, "LogRequest({serial})"),
        }
    }
}

#[derive(TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum EventType {
    PointerMotion,
    PointerButton,
    PointerAxis,
    PointerAxisValue120,
    KeyboardKey,
    KeyboardModifiers,
    Ping,
    Pong,
    Enter,
    Leave,
    Ack,
    Hello,
    // Ids 12-15 are reserved for clipboard frames; new protocol events start
    // at 16 so the clipboard detection in the read loops keeps working.
    AuthRequest = 16,
    AuthResponse = 17,
    AuthRevoke = 18,
    EnterAt = 19,
    LeaveAt = 20,
    LatencyProbe = 21,
    LatencyReply = 22,
    LockState = 23,
    Display = 24,
    Placement = 25,
    LogRequest = 26,
}

impl ProtoEvent {
    fn event_type(&self) -> EventType {
        match self {
            ProtoEvent::Input(e) => match e {
                InputEvent::Pointer(p) => match p {
                    PointerEvent::Motion { .. } => EventType::PointerMotion,
                    PointerEvent::Button { .. } => EventType::PointerButton,
                    PointerEvent::Axis { .. } => EventType::PointerAxis,
                    PointerEvent::AxisDiscrete120 { .. } => EventType::PointerAxisValue120,
                },
                InputEvent::Keyboard(k) => match k {
                    KeyboardEvent::Key { .. } => EventType::KeyboardKey,
                    KeyboardEvent::Modifiers { .. } => EventType::KeyboardModifiers,
                },
            },
            ProtoEvent::Ping => EventType::Ping,
            ProtoEvent::Pong { .. } => EventType::Pong,
            ProtoEvent::Enter { .. } => EventType::Enter,
            ProtoEvent::EnterAt { .. } => EventType::EnterAt,
            ProtoEvent::Leave(_) => EventType::Leave,
            ProtoEvent::LeaveAt { .. } => EventType::LeaveAt,
            ProtoEvent::Ack(_) => EventType::Ack,
            ProtoEvent::Hello { .. } => EventType::Hello,
            ProtoEvent::AuthRequest { .. } => EventType::AuthRequest,
            ProtoEvent::AuthResponse { .. } => EventType::AuthResponse,
            ProtoEvent::AuthRevoke { .. } => EventType::AuthRevoke,
            ProtoEvent::LatencyProbe(_) => EventType::LatencyProbe,
            ProtoEvent::LatencyReply(_) => EventType::LatencyReply,
            ProtoEvent::LockState { .. } => EventType::LockState,
            ProtoEvent::Display { .. } => EventType::Display,
            ProtoEvent::Placement { .. } => EventType::Placement,
            ProtoEvent::LogRequest { .. } => EventType::LogRequest,
        }
    }
}

impl TryFrom<&[u8]> for ProtoEvent {
    type Error = ProtocolError;

    fn try_from(buf: &[u8]) -> Result<Self, Self::Error> {
        let mut buf = buf;
        let event_type = decode_u8(&mut buf)?;
        match EventType::try_from(event_type)? {
            EventType::PointerMotion => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Motion {
                    time: decode_u32(&mut buf)?,
                    dx: decode_f64(&mut buf)?,
                    dy: decode_f64(&mut buf)?,
                })))
            }
            EventType::PointerButton => {
                Ok(Self::Input(InputEvent::Pointer(PointerEvent::Button {
                    time: decode_u32(&mut buf)?,
                    button: decode_u32(&mut buf)?,
                    state: decode_u32(&mut buf)?,
                })))
            }
            EventType::PointerAxis => Ok(Self::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: decode_u32(&mut buf)?,
                axis: decode_u8(&mut buf)?,
                value: decode_f64(&mut buf)?,
            }))),
            EventType::PointerAxisValue120 => Ok(Self::Input(InputEvent::Pointer(
                PointerEvent::AxisDiscrete120 {
                    axis: decode_u8(&mut buf)?,
                    value: decode_i32(&mut buf)?,
                },
            ))),
            EventType::KeyboardKey => Ok(Self::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: decode_u32(&mut buf)?,
                key: decode_u32(&mut buf)?,
                state: decode_u8(&mut buf)?,
            }))),
            EventType::KeyboardModifiers => Ok(Self::Input(InputEvent::Keyboard(
                KeyboardEvent::Modifiers {
                    depressed: decode_u32(&mut buf)?,
                    latched: decode_u32(&mut buf)?,
                    locked: decode_u32(&mut buf)?,
                    group: decode_u32(&mut buf)?,
                },
            ))),
            EventType::Ping => Ok(Self::Ping),
            EventType::Pong => {
                let alive = decode_u8(&mut buf)? != 0;
                // Peers from this fork append their capabilities; legacy
                // peers send only the flag.
                let capabilities = if buf.len() >= size_of::<u32>() {
                    Some(decode_u32(&mut buf)?)
                } else {
                    None
                };
                Ok(Self::Pong {
                    alive,
                    capabilities,
                })
            }
            EventType::Enter => {
                let pos = decode_u8(&mut buf)?.try_into()?;
                // Legacy peers only send the position; newer peers append
                // the serial. Absence of the field means serial 0.
                let serial = if buf.len() >= size_of::<u32>() {
                    decode_u32(&mut buf)?
                } else {
                    0
                };
                Ok(Self::Enter { pos, serial })
            }
            EventType::EnterAt => {
                let pos = decode_u8(&mut buf)?.try_into()?;
                let serial = decode_u32(&mut buf)?;
                let along = decode_f32(&mut buf)?;
                if !along.is_finite() {
                    return Err(ProtocolError::InvalidCoordinate(along));
                }
                Ok(Self::EnterAt {
                    pos,
                    serial,
                    along: along.clamp(0.0, 1.0),
                })
            }
            EventType::Leave => Ok(Self::Leave(decode_u32(&mut buf)?)),
            EventType::LeaveAt => {
                let serial = decode_u32(&mut buf)?;
                let along = decode_f32(&mut buf)?;
                if !along.is_finite() {
                    return Err(ProtocolError::InvalidCoordinate(along));
                }
                Ok(Self::LeaveAt {
                    serial,
                    along: along.clamp(0.0, 1.0),
                })
            }
            EventType::Ack => Ok(Self::Ack(decode_u32(&mut buf)?)),
            EventType::Hello => {
                let mut commit = [0u8; 8];
                for b in commit.iter_mut() {
                    *b = decode_u8(&mut buf)?;
                }
                let proto_version = if buf.len() >= size_of::<u8>() {
                    decode_u8(&mut buf)?
                } else {
                    0
                };
                let capabilities = if buf.len() >= size_of::<u32>() {
                    decode_u32(&mut buf)?
                } else {
                    0
                };
                let app_version = if buf.len() >= 6 {
                    Some(AppVersion {
                        major: decode_u16(&mut buf)?,
                        minor: decode_u16(&mut buf)?,
                        patch: decode_u16(&mut buf)?,
                    })
                } else {
                    None
                };
                Ok(Self::Hello {
                    commit,
                    proto_version,
                    capabilities,
                    app_version,
                })
            }
            EventType::AuthRequest => Ok(Self::AuthRequest {
                session_id: decode_u128(&mut buf)?,
                incoming_caps: decode_u8(&mut buf)?,
                outgoing_caps: decode_u8(&mut buf)?,
            }),
            EventType::AuthResponse => Ok(Self::AuthResponse {
                session_id: decode_u128(&mut buf)?,
                incoming_caps: decode_u8(&mut buf)?,
                outgoing_caps: decode_u8(&mut buf)?,
            }),
            EventType::AuthRevoke => Ok(Self::AuthRevoke {
                session_id: decode_u128(&mut buf)?,
                reason: decode_u8(&mut buf)?,
            }),
            EventType::LatencyProbe => Ok(Self::LatencyProbe(decode_u32(&mut buf)?)),
            EventType::LatencyReply => Ok(Self::LatencyReply(decode_u32(&mut buf)?)),
            EventType::LockState => Ok(Self::LockState {
                known: decode_u8(&mut buf)?,
                on: decode_u8(&mut buf)?,
            }),
            EventType::Display => Ok(Self::Display {
                generation: decode_u8(&mut buf)?,
                index: decode_u8(&mut buf)?,
                count: decode_u8(&mut buf)?,
                x: decode_i32(&mut buf)?,
                y: decode_i32(&mut buf)?,
                width: decode_u16(&mut buf)?,
                height: decode_u16(&mut buf)?,
            }),
            EventType::Placement => Ok(Self::Placement {
                pos: decode_u8(&mut buf)?.try_into()?,
                literal: decode_u8(&mut buf)? != 0,
                offset: decode_i32(&mut buf)?,
                changed_at: decode_u64(&mut buf)?,
            }),
            EventType::LogRequest => Ok(Self::LogRequest {
                serial: decode_u32(&mut buf)?,
            }),
        }
    }
}

impl From<ProtoEvent> for ([u8; MAX_EVENT_SIZE], usize) {
    fn from(event: ProtoEvent) -> Self {
        let mut buf = [0u8; MAX_EVENT_SIZE];
        let mut len = 0usize;
        {
            let mut buf = &mut buf[..];
            let buf = &mut buf;
            let len = &mut len;
            encode_u8(buf, len, event.event_type() as u8);
            match event {
                ProtoEvent::Input(event) => match event {
                    InputEvent::Pointer(p) => match p {
                        PointerEvent::Motion { time, dx, dy } => {
                            encode_u32(buf, len, time);
                            encode_f64(buf, len, dx);
                            encode_f64(buf, len, dy);
                        }
                        PointerEvent::Button {
                            time,
                            button,
                            state,
                        } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, button);
                            encode_u32(buf, len, state);
                        }
                        PointerEvent::Axis { time, axis, value } => {
                            encode_u32(buf, len, time);
                            encode_u8(buf, len, axis);
                            encode_f64(buf, len, value);
                        }
                        PointerEvent::AxisDiscrete120 { axis, value } => {
                            encode_u8(buf, len, axis);
                            encode_i32(buf, len, value);
                        }
                    },
                    InputEvent::Keyboard(k) => match k {
                        KeyboardEvent::Key { time, key, state } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, key);
                            encode_u8(buf, len, state);
                        }
                        KeyboardEvent::Modifiers {
                            depressed,
                            latched,
                            locked,
                            group,
                        } => {
                            encode_u32(buf, len, depressed);
                            encode_u32(buf, len, latched);
                            encode_u32(buf, len, locked);
                            encode_u32(buf, len, group);
                        }
                    },
                },
                ProtoEvent::Ping => {}
                ProtoEvent::Pong {
                    alive,
                    capabilities,
                } => {
                    encode_u8(buf, len, alive as u8);
                    if let Some(capabilities) = capabilities {
                        encode_u32(buf, len, capabilities);
                    }
                }
                ProtoEvent::Enter { pos, serial } => {
                    encode_u8(buf, len, pos as u8);
                    encode_u32(buf, len, serial);
                }
                ProtoEvent::EnterAt { pos, serial, along } => {
                    encode_u8(buf, len, pos as u8);
                    encode_u32(buf, len, serial);
                    encode_f32(buf, len, along);
                }
                ProtoEvent::Leave(serial) => encode_u32(buf, len, serial),
                ProtoEvent::LeaveAt { serial, along } => {
                    encode_u32(buf, len, serial);
                    encode_f32(buf, len, along);
                }
                ProtoEvent::Ack(serial) => encode_u32(buf, len, serial),
                ProtoEvent::Hello {
                    commit,
                    proto_version,
                    capabilities,
                    app_version,
                } => {
                    for b in commit.iter() {
                        encode_u8(buf, len, *b);
                    }
                    encode_u8(buf, len, proto_version);
                    encode_u32(buf, len, capabilities);
                    if let Some(version) = app_version {
                        // Only new decoders read this trailing metadata; old
                        // peers stop after capabilities, as before.
                        encode_u16(buf, len, version.major);
                        encode_u16(buf, len, version.minor);
                        encode_u16(buf, len, version.patch);
                    }
                }
                ProtoEvent::AuthRequest {
                    session_id,
                    incoming_caps,
                    outgoing_caps,
                } => {
                    encode_u128(buf, len, session_id);
                    encode_u8(buf, len, incoming_caps);
                    encode_u8(buf, len, outgoing_caps);
                }
                ProtoEvent::AuthResponse {
                    session_id,
                    incoming_caps,
                    outgoing_caps,
                } => {
                    encode_u128(buf, len, session_id);
                    encode_u8(buf, len, incoming_caps);
                    encode_u8(buf, len, outgoing_caps);
                }
                ProtoEvent::AuthRevoke { session_id, reason } => {
                    encode_u128(buf, len, session_id);
                    encode_u8(buf, len, reason);
                }
                ProtoEvent::LatencyProbe(seq) | ProtoEvent::LatencyReply(seq) => {
                    encode_u32(buf, len, seq);
                }
                ProtoEvent::LockState { known, on } => {
                    encode_u8(buf, len, known);
                    encode_u8(buf, len, on);
                }
                ProtoEvent::Display {
                    generation,
                    index,
                    count,
                    x,
                    y,
                    width,
                    height,
                } => {
                    encode_u8(buf, len, generation);
                    encode_u8(buf, len, index);
                    encode_u8(buf, len, count);
                    encode_i32(buf, len, x);
                    encode_i32(buf, len, y);
                    encode_u16(buf, len, width);
                    encode_u16(buf, len, height);
                }
                ProtoEvent::Placement {
                    pos,
                    literal,
                    offset,
                    changed_at,
                } => {
                    encode_u8(buf, len, pos as u8);
                    encode_u8(buf, len, literal as u8);
                    encode_i32(buf, len, offset);
                    encode_u64(buf, len, changed_at);
                }
                ProtoEvent::LogRequest { serial } => encode_u32(buf, len, serial),
            }
        }
        (buf, len)
    }
}

macro_rules! decode_impl {
    ($name:ident, $t:ty) => {
        fn $name(data: &mut &[u8]) -> Result<$t, ProtocolError> {
            let (int_bytes, rest) = data
                .split_at_checked(size_of::<$t>())
                .ok_or(ProtocolError::Truncated)?;
            *data = rest;
            Ok(<$t>::from_be_bytes(int_bytes.try_into().unwrap()))
        }
    };
}

decode_impl!(decode_u8, u8);
decode_impl!(decode_u16, u16);
decode_impl!(decode_u128, u128);
decode_impl!(decode_u32, u32);
decode_impl!(decode_u64, u64);
decode_impl!(decode_i32, i32);
decode_impl!(decode_f32, f32);
decode_impl!(decode_f64, f64);

macro_rules! encode_impl {
    ($name:ident, $t:ty) => {
        fn $name(buf: &mut &mut [u8], amt: &mut usize, n: $t) {
            let src = n.to_be_bytes();
            let data = std::mem::take(buf);
            let (int_bytes, rest) = data.split_at_mut(size_of::<$t>());
            int_bytes.copy_from_slice(&src);
            *amt += size_of::<$t>();
            *buf = rest
        }
    };
}

encode_impl!(encode_u8, u8);
encode_impl!(encode_u16, u16);
encode_impl!(encode_u128, u128);
encode_impl!(encode_u32, u32);
encode_impl!(encode_u64, u64);
encode_impl!(encode_i32, i32);
encode_impl!(encode_f32, f32);
encode_impl!(encode_f64, f64);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_log_byte_starts_a_log_frame() {
        assert!(log_frames::is_log_frame(0xC0));
        for other in [0, crate::clipboard::FRAME_OFFER, 0xBF, 0xC1, 0xFF] {
            assert!(!log_frames::is_log_frame(other), "{other:#x}");
        }
    }

    #[test]
    fn app_versions_are_read_and_shown() {
        let version = AppVersion::new(1, 20, 3);
        assert_eq!(AppVersion::parse("1.20.3"), Some(version));
        assert_eq!(AppVersion::parse("1.20.3-beta.1"), Some(version));
        assert_eq!(version.to_string(), "1.20.3");
        for malformed in ["", "1", "1.2", "1.2.x", "v1.2.3", "1.2.70000"] {
            assert_eq!(AppVersion::parse(malformed), None, "{malformed:?}");
        }
    }

    fn encode(event: ProtoEvent) -> Vec<u8> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        buf[..len].to_vec()
    }

    fn roundtrip(event: ProtoEvent) {
        let bytes = encode(event);
        let decoded = ProtoEvent::try_from(bytes.as_slice()).expect("decode failed");
        assert_eq!(encode(decoded), bytes, "roundtrip mismatch for {event}");
    }

    fn sample_events() -> Vec<ProtoEvent> {
        vec![
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Motion {
                time: 42,
                dx: 1.5,
                dy: -2.25,
            })),
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Button {
                time: 7,
                button: 0x110,
                state: 1,
            })),
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: 9,
                axis: 0,
                value: -120.0,
            })),
            ProtoEvent::Input(InputEvent::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 1,
                value: 3,
            })),
            ProtoEvent::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: 11,
                key: 30,
                state: 1,
            })),
            ProtoEvent::Input(InputEvent::Keyboard(KeyboardEvent::Modifiers {
                depressed: 1,
                latched: 2,
                locked: 3,
                group: 4,
            })),
            ProtoEvent::Ping,
            ProtoEvent::Pong {
                alive: true,
                capabilities: None,
            },
            ProtoEvent::Enter {
                pos: Position::Right,
                serial: 7,
            },
            ProtoEvent::EnterAt {
                pos: Position::Left,
                serial: 8,
                along: 0.25,
            },
            ProtoEvent::Leave(0x0102_0304),
            ProtoEvent::LeaveAt {
                serial: 0x0203_0405,
                along: 0.75,
            },
            ProtoEvent::Ack(0x0a0b_0c0d),
            ProtoEvent::LatencyProbe(0x0102_0304),
            ProtoEvent::LatencyReply(0xfffe_fdfc),
            ProtoEvent::LockState {
                known: lock_bits::CAPS | lock_bits::NUM,
                on: lock_bits::NUM,
            },
            ProtoEvent::Display {
                generation: 7,
                index: 1,
                count: 2,
                x: -1920,
                y: 0x0102_0304,
                width: 2560,
                height: 1440,
            },
            ProtoEvent::Placement {
                pos: Position::Bottom,
                literal: true,
                offset: -260,
                changed_at: 0x0102_0304_0506_0708,
            },
            ProtoEvent::LogRequest {
                serial: 0x0a0b_0c0d,
            },
            ProtoEvent::Hello {
                commit: *b"abcdefgh",
                proto_version: PROTO_VERSION,
                capabilities: CAPABILITIES,
                app_version: Some(AppVersion::new(0, 2, 15)),
            },
            ProtoEvent::AuthRequest {
                session_id: 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10,
                incoming_caps: 0b101,
                outgoing_caps: 0b011,
            },
            ProtoEvent::AuthResponse {
                session_id: 7,
                incoming_caps: 0,
                outgoing_caps: 0xff,
            },
            ProtoEvent::AuthRevoke {
                session_id: u128::MAX,
                reason: 2,
            },
        ]
    }

    #[test]
    fn roundtrip_all_events() {
        for event in sample_events() {
            roundtrip(event);
        }
    }

    #[test]
    fn golden_vectors() {
        assert_eq!(encode(ProtoEvent::Ping), vec![6]);
        assert_eq!(
            encode(ProtoEvent::Pong {
                alive: false,
                capabilities: None
            }),
            vec![7, 0]
        );
        assert_eq!(
            encode(ProtoEvent::Pong {
                alive: true,
                capabilities: None
            }),
            vec![7, 1]
        );
        // A peer from this fork appends its capabilities; legacy peers
        // ignore the trailing bytes.
        assert_eq!(
            encode(ProtoEvent::Pong {
                alive: true,
                capabilities: Some(0x11)
            }),
            vec![7, 1, 0, 0, 0, 0x11]
        );
        assert_eq!(
            encode(ProtoEvent::Enter {
                pos: Position::Top,
                serial: 0x0102_0304,
            }),
            vec![8, 2, 1, 2, 3, 4]
        );
        // Event id 19, pos, serial, then the big-endian f32 coordinate (0.5).
        assert_eq!(
            encode(ProtoEvent::EnterAt {
                pos: Position::Top,
                serial: 0x0102_0304,
                along: 0.5,
            }),
            vec![19, 2, 1, 2, 3, 4, 0x3f, 0x00, 0x00, 0x00]
        );
        assert_eq!(encode(ProtoEvent::Leave(0x0102_0304)), vec![9, 1, 2, 3, 4]);
        // Event id 20, serial, then the big-endian f32 coordinate (0.75).
        assert_eq!(
            encode(ProtoEvent::LeaveAt {
                serial: 0x0102_0304,
                along: 0.75,
            }),
            vec![20, 1, 2, 3, 4, 0x3f, 0x40, 0x00, 0x00]
        );
        assert_eq!(
            encode(ProtoEvent::Ack(0x0a0b_0c0d)),
            vec![10, 0x0a, 0x0b, 0x0c, 0x0d]
        );
        assert_eq!(
            encode(ProtoEvent::Hello {
                commit: *b"abcdefgh",
                proto_version: 1,
                capabilities: 0x0102_0304,
                app_version: None,
            }),
            vec![
                11, b'a', b'b', b'c', b'd', b'e', b'f', b'g', b'h', 1, 1, 2, 3, 4
            ]
        );
    }

    #[test]
    fn truncated_input_is_an_error_never_a_panic() {
        for event in sample_events() {
            let bytes = encode(event);
            // `Enter` and `Hello` accept legacy short forms, so only
            // require that no prefix ever panics for them.
            if matches!(event, ProtoEvent::Enter { .. } | ProtoEvent::Hello { .. }) {
                for n in 0..=bytes.len() {
                    let _ = ProtoEvent::try_from(&bytes[..n]);
                }
                continue;
            }
            for n in 0..bytes.len() {
                assert!(
                    ProtoEvent::try_from(&bytes[..n]).is_err(),
                    "expected truncation error for {event} at {n}/{}",
                    bytes.len()
                );
            }
        }
        assert!(matches!(
            ProtoEvent::try_from(&[][..]),
            Err(ProtocolError::Truncated)
        ));
    }

    #[test]
    fn enter_at_clamps_the_coordinate_into_range() {
        // 1.5 and -0.5 are clamped to 1.0 and 0.0 instead of reaching the
        // receiver as an out-of-range position.
        let mut over = vec![19u8, Position::Right as u8, 0, 0, 0, 1];
        over.extend_from_slice(&1.5f32.to_be_bytes());
        let decoded = ProtoEvent::try_from(over.as_slice()).expect("decode");
        assert_eq!(
            encode(decoded),
            encode(ProtoEvent::EnterAt {
                pos: Position::Right,
                serial: 1,
                along: 1.0,
            })
        );

        let mut under = vec![19u8, Position::Left as u8, 0, 0, 0, 2];
        under.extend_from_slice(&(-0.5f32).to_be_bytes());
        let decoded = ProtoEvent::try_from(under.as_slice()).expect("decode");
        assert_eq!(
            encode(decoded),
            encode(ProtoEvent::EnterAt {
                pos: Position::Left,
                serial: 2,
                along: 0.0,
            })
        );
    }

    #[test]
    fn enter_at_rejects_a_non_finite_coordinate() {
        let mut bytes = vec![19u8, Position::Left as u8, 0, 0, 0, 3];
        bytes.extend_from_slice(&f32::NAN.to_be_bytes());
        assert!(matches!(
            ProtoEvent::try_from(bytes.as_slice()),
            Err(ProtocolError::InvalidCoordinate(value)) if value.is_nan()
        ));
    }

    #[test]
    fn legacy_enter_without_serial_decodes_as_serial_zero() {
        let decoded = ProtoEvent::try_from(&[8u8, 1][..]).expect("legacy enter");
        assert_eq!(
            encode(decoded),
            encode(ProtoEvent::Enter {
                pos: Position::Right,
                serial: 0
            })
        );
    }

    #[test]
    fn legacy_hello_decodes_with_zero_version_and_capabilities() {
        let mut bytes = vec![11u8];
        bytes.extend_from_slice(b"abcdefgh");
        let decoded = ProtoEvent::try_from(bytes.as_slice()).expect("legacy hello");
        assert_eq!(
            encode(decoded),
            encode(ProtoEvent::Hello {
                commit: *b"abcdefgh",
                proto_version: 0,
                capabilities: 0,
                app_version: None,
            })
        );
    }

    #[test]
    fn unknown_event_id_is_rejected() {
        for id in [12u8, 13, 200, 255] {
            match ProtoEvent::try_from(&[id][..]) {
                Err(ProtocolError::InvalidEventId(_)) => {}
                other => panic!("expected InvalidEventId for {id}, got {other:?}"),
            }
        }
    }

    #[test]
    fn trailing_bytes_are_ignored() {
        let enter = ProtoEvent::Enter {
            pos: Position::Left,
            serial: 9,
        };
        let mut bytes = encode(enter);
        bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        let decoded = ProtoEvent::try_from(bytes.as_slice()).expect("decode failed");
        assert_eq!(encode(decoded), encode(enter));
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use proptest::prelude::*;

    fn encode(event: ProtoEvent) -> Vec<u8> {
        let (buf, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        buf[..len].to_vec()
    }

    /// Small deterministic xorshift PRNG so the randomized test has no
    /// external dependency and reproduces on failure.
    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn next_u32(&mut self) -> u32 {
            self.next_u64() as u32
        }

        fn next_f64(&mut self) -> f64 {
            f64::from_bits(self.next_u64())
        }

        fn position(&mut self) -> Position {
            match self.next_u32() % 4 {
                0 => Position::Left,
                1 => Position::Right,
                2 => Position::Top,
                _ => Position::Bottom,
            }
        }
    }

    fn random_event(rng: &mut Rng) -> ProtoEvent {
        match rng.next_u32() % 13 {
            0 => ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Motion {
                time: rng.next_u32(),
                dx: rng.next_f64(),
                dy: rng.next_f64(),
            })),
            1 => ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Button {
                time: rng.next_u32(),
                button: rng.next_u32(),
                state: rng.next_u32(),
            })),
            2 => ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Axis {
                time: rng.next_u32(),
                axis: (rng.next_u32() % 4) as u8,
                value: rng.next_f64(),
            })),
            3 => ProtoEvent::Input(InputEvent::Pointer(PointerEvent::AxisDiscrete120 {
                axis: (rng.next_u32() % 4) as u8,
                value: rng.next_u32() as i32,
            })),
            4 => ProtoEvent::Input(InputEvent::Keyboard(KeyboardEvent::Key {
                time: rng.next_u32(),
                key: rng.next_u32(),
                state: (rng.next_u32() % 2) as u8,
            })),
            5 => ProtoEvent::Input(InputEvent::Keyboard(KeyboardEvent::Modifiers {
                depressed: rng.next_u32(),
                latched: rng.next_u32(),
                locked: rng.next_u32(),
                group: rng.next_u32(),
            })),
            6 => ProtoEvent::Ping,
            7 => ProtoEvent::Pong {
                alive: rng.next_u32() % 2 == 1,
                capabilities: None,
            },
            8 => ProtoEvent::Enter {
                pos: rng.position(),
                serial: rng.next_u32(),
            },
            9 => ProtoEvent::EnterAt {
                pos: rng.position(),
                serial: rng.next_u32(),
                along: (rng.next_u32() as f32) / (u32::MAX as f32),
            },
            10 => ProtoEvent::Leave(rng.next_u32()),
            11 => ProtoEvent::Ack(rng.next_u32()),
            _ => {
                let mut commit = [0u8; 8];
                for byte in commit.iter_mut() {
                    *byte = (rng.next_u32() % 256) as u8;
                }
                ProtoEvent::Hello {
                    commit,
                    proto_version: (rng.next_u32() % 256) as u8,
                    capabilities: rng.next_u32(),
                    app_version: None,
                }
            }
        }
    }

    #[test]
    fn event_type_discriminants_are_stable() {
        // These values are on the wire. Changing them breaks every peer.
        assert_eq!(EventType::PointerMotion as u8, 0);
        assert_eq!(EventType::PointerButton as u8, 1);
        assert_eq!(EventType::PointerAxis as u8, 2);
        assert_eq!(EventType::PointerAxisValue120 as u8, 3);
        assert_eq!(EventType::KeyboardKey as u8, 4);
        assert_eq!(EventType::KeyboardModifiers as u8, 5);
        assert_eq!(EventType::Ping as u8, 6);
        assert_eq!(EventType::Pong as u8, 7);
        assert_eq!(EventType::Enter as u8, 8);
        assert_eq!(EventType::Leave as u8, 9);
        assert_eq!(EventType::LeaveAt as u8, 20);
        assert_eq!(EventType::LatencyProbe as u8, 21);
        assert_eq!(EventType::LatencyReply as u8, 22);
        assert_eq!(EventType::LockState as u8, 23);
        assert_eq!(EventType::Display as u8, 24);
        assert_eq!(EventType::Placement as u8, 25);
        assert_eq!(EventType::LogRequest as u8, 26);
        assert!(!clipboard::is_clipboard_frame(log_frames::FRAME));
        assert!(EventType::try_from(log_frames::FRAME).is_err());
        assert_eq!(EventType::Ack as u8, 10);
        assert_eq!(EventType::Hello as u8, 11);
        // Clipboard frames reserve 12-15; new events must start at 16.
        assert_eq!(EventType::AuthRequest as u8, 16);
        assert_eq!(EventType::AuthResponse as u8, 17);
        assert_eq!(EventType::AuthRevoke as u8, 18);
        assert_eq!(EventType::EnterAt as u8, 19);
    }

    #[test]
    fn randomized_roundtrip_is_stable() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..2000 {
            let event = random_event(&mut rng);
            let bytes = encode(event);
            let decoded = ProtoEvent::try_from(bytes.as_slice())
                .unwrap_or_else(|e| panic!("decode failed for {event}: {e}"));
            assert_eq!(
                encode(decoded),
                bytes,
                "re-encoding changed the bytes for {event}"
            );
        }
    }

    #[test]
    fn boundary_serials_roundtrip() {
        for serial in [0u32, 1, u32::MAX - 1, u32::MAX] {
            let enter = ProtoEvent::Enter {
                pos: Position::Left,
                serial,
            };
            let decoded = ProtoEvent::try_from(encode(enter).as_slice()).expect("decode");
            assert_eq!(encode(decoded), encode(enter));
        }
    }

    #[test]
    fn protocol_version_and_capabilities_are_sane() {
        assert_eq!(PROTO_VERSION, 1);
        let bits = [
            capabilities::BATCHED_INPUT,
            capabilities::TIME_SYNC,
            capabilities::KEYMAP_V1,
            capabilities::ENTER_ACK,
            capabilities::CLIPBOARD,
            capabilities::PERMISSIONS,
            capabilities::SERIALIZED_LEAVE,
            capabilities::EDGE_COORDINATE,
            capabilities::RETURN_COORDINATE,
            capabilities::VERSION_INFO,
            capabilities::LATENCY_PROBE,
            capabilities::LOCK_SYNC,
            capabilities::CLIPBOARD_FILES,
            capabilities::DISPLAY_LAYOUT,
            capabilities::PLACEMENT_SYNC,
            capabilities::LOG_SHARE,
            capabilities::ENTRY_GUARDED,
        ];
        for bit in bits {
            assert_ne!(bit, 0, "capability bits must be non-zero");
            assert_eq!(bit.count_ones(), 1, "each capability must be one bit");
        }
        for (i, a) in bits.iter().enumerate() {
            for b in &bits[i + 1..] {
                assert_eq!(a & b, 0, "capability bits must be distinct");
            }
        }
        let known = bits.iter().fold(0, |acc, bit| acc | bit);
        assert_eq!(CAPABILITIES & !known, 0);
        // Exact advertised set: kills mutants that drop one capability from the
        // OR chain (they would otherwise still be a subset of `known`).
        assert_eq!(
            CAPABILITIES,
            capabilities::ENTER_ACK
                | capabilities::CLIPBOARD
                | capabilities::PERMISSIONS
                | capabilities::SERIALIZED_LEAVE
                | capabilities::EDGE_COORDINATE
                | capabilities::RETURN_COORDINATE
                | capabilities::VERSION_INFO
                | capabilities::LATENCY_PROBE
                | capabilities::LOCK_SYNC
                | capabilities::CLIPBOARD_FILES
                | capabilities::DISPLAY_LAYOUT
                | capabilities::PLACEMENT_SYNC
                | capabilities::LOG_SHARE
                | capabilities::ENTRY_GUARDED
        );
    }

    #[test]
    fn max_event_size_matches_the_documented_wire_layout() {
        // u8 event id + u32 time + two f64 deltas = 21 bytes.
        assert_eq!(MAX_EVENT_SIZE, 21);
    }

    #[test]
    fn position_display_is_stable() {
        assert_eq!(Position::Left.to_string(), "left");
        assert_eq!(Position::Right.to_string(), "right");
        assert_eq!(Position::Top.to_string(), "top");
        assert_eq!(Position::Bottom.to_string(), "bottom");
    }

    #[test]
    fn display_never_panics_and_mentions_the_event() {
        let cases = [
            (ProtoEvent::Ping, "ping"),
            (
                ProtoEvent::Enter {
                    pos: Position::Right,
                    serial: 3,
                },
                "Enter",
            ),
            (
                ProtoEvent::EnterAt {
                    pos: Position::Left,
                    serial: 3,
                    along: 0.75,
                },
                "EnterAt",
            ),
            (ProtoEvent::Leave(1), "Leave"),
            (ProtoEvent::Ack(2), "Ack"),
            (
                ProtoEvent::Pong {
                    alive: true,
                    capabilities: None,
                },
                "pong",
            ),
        ];
        for (event, needle) in cases {
            let rendered = format!("{event}");
            assert!(
                rendered.contains(needle),
                "{rendered:?} does not contain {needle:?}"
            );
        }
    }

    /// Deterministic xorshift so failures reproduce.
    struct FuzzRng(u64);

    impl FuzzRng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn byte(&mut self) -> u8 {
            (self.next_u64() >> 32) as u8
        }
    }

    #[test]
    fn arbitrary_datagrams_never_panic() {
        // Fuzz-style regression: every byte sequence - including hostile and
        // truncated ones - must decode to an error or a value, never panic.
        let mut rng = FuzzRng(0x1234_5678_9abc_def0);
        for len in 0..=64usize {
            for _ in 0..200 {
                let mut bytes = vec![0u8; len];
                for byte in bytes.iter_mut() {
                    *byte = rng.byte();
                }
                if let Ok(event) = ProtoEvent::try_from(bytes.as_slice()) {
                    // A packet that decodes must be re-encodable (the encoder
                    // must never overrun MAX_EVENT_SIZE).
                    let (buf, encoded_len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
                    assert!(encoded_len <= MAX_EVENT_SIZE);
                    assert_eq!(buf.len(), MAX_EVENT_SIZE);
                    let _ = format!("{event}");
                }
            }
        }
    }

    proptest! {
        #[test]
        fn arbitrary_datagrams_never_panic_and_reencode_deterministically(
            bytes in prop::collection::vec(any::<u8>(), 0..256)
        ) {
            if let Ok(event) = ProtoEvent::try_from(bytes.as_slice()) {
                let encoded = encode(event);
                let decoded = ProtoEvent::try_from(encoded.as_slice()).expect("re-decode");
                prop_assert_eq!(encode(decoded), encoded);
            }
        }

        #[test]
        fn enter_at_coordinates_roundtrip_and_stay_in_range(along in -2.0f32..2.0) {
            let event = ProtoEvent::EnterAt {
                pos: Position::Left,
                serial: 7,
                along,
            };
            let encoded = encode(event);
            let decoded = ProtoEvent::try_from(encoded.as_slice()).expect("decode");
            let encoded_again = encode(decoded);
            let decoded_again = ProtoEvent::try_from(encoded_again.as_slice()).expect("decode");
            prop_assert_eq!(encode(decoded_again), encoded_again);
        }
    }

    #[test]
    fn non_finite_motion_values_are_carried_verbatim() {
        // f64 payloads come straight off the wire; NaN/inf must not panic and
        // must round-trip bit-exactly (the receiver sanitises them when it
        // converts coordinates).
        for dx in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.0,
            f64::MIN,
            f64::MAX,
        ] {
            let event = ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Motion {
                time: 1,
                dx,
                dy: -dx,
            }));
            let bytes = encode(event);
            let decoded = ProtoEvent::try_from(bytes.as_slice()).expect("decode");
            let ProtoEvent::Input(InputEvent::Pointer(PointerEvent::Motion { dx: got, .. })) =
                decoded
            else {
                panic!("expected a motion event");
            };
            assert_eq!(got.to_bits(), dx.to_bits(), "f64 payload changed");
        }
    }

    #[test]
    fn future_protocol_versions_and_capabilities_are_preserved_and_harmless() {
        // A newer peer may send a version/capability combination this build
        // does not know. Decoding must not panic and must keep the raw values
        // so diagnostics can report the skew; feature gating is done by the
        // caller through capability bits.
        let mut bytes = vec![11u8]; // Hello
        bytes.extend_from_slice(b"future!!");
        bytes.push(255); // proto_version: far newer than PROTO_VERSION
        bytes.extend_from_slice(&u32::MAX.to_be_bytes()); // unknown capability bits
        let decoded = ProtoEvent::try_from(bytes.as_slice()).expect("future hello");
        match decoded {
            ProtoEvent::Hello {
                commit,
                proto_version,
                capabilities,
                ..
            } => {
                assert_eq!(&commit, b"future!!");
                assert_eq!(proto_version, 255);
                assert_eq!(capabilities, u32::MAX);
            }
            other => panic!("expected Hello, got {other}"),
        }
    }

    #[test]
    fn trailing_garbage_after_a_known_event_is_ignored_not_fatal() {
        // Forward compatibility: a peer appending future fields must not make
        // an older build reject the frame.
        for id in [0u8, 1, 2, 3, 4, 5, 6, 7, 9, 10] {
            let mut event_bytes = vec![id];
            // Enough zero bytes for the largest fixed-size event.
            event_bytes.extend_from_slice(&[0u8; 32]);
            let decoded = ProtoEvent::try_from(event_bytes.as_slice());
            assert!(decoded.is_ok(), "event id {id} must decode despite padding");
            let _ = format!("{}", decoded.expect("decoded"));
        }
    }
}

#[cfg(test)]
mod net_suite;
