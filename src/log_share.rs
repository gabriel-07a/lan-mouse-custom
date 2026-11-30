//! Fetching the other PC's diagnostic logs over the encrypted link.
//!
//! "Collect logs" on one PC sends [`ProtoEvent::LogRequest`]; the peer
//! answers with one text bundle (its diagnostic report and the end of its
//! connection log). The bundle travels as clipboard transfer frames behind
//! [`log_frames::FRAME`]: the same chunking, acknowledgements and
//! retransmission as a copy, but its own state machine, so it never touches
//! the clipboard and works with clipboard sync off.
//!
//! [`ProtoEvent::LogRequest`]: lan_mouse_proto::ProtoEvent::LogRequest

use std::{collections::HashMap, net::SocketAddr, time::Instant};

use input_clipboard::{
    ClipboardSnapshot, Format, Limits,
    transfer::{IncomingTransfer, OutgoingTransfer},
};
use lan_mouse_ipc::ClientHandle;
use lan_mouse_proto::{clipboard::ClipboardFrame, log_frames};

/// Largest bundle sent or accepted.
pub(crate) const MAX_BUNDLE: usize = 4 * 1024 * 1024;

/// The way back to a peer: our outgoing link to it, or the session it opened
/// to us. Frames of a transfer always go back the way they came.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Route {
    Outgoing(ClientHandle),
    Incoming(SocketAddr),
}

/// Bytes to put on the wire, and where.
pub(crate) type Outbox = Vec<(Route, Vec<u8>)>;

pub(crate) fn encode(frame: &ClipboardFrame) -> Vec<u8> {
    let mut bytes = vec![log_frames::FRAME];
    bytes.extend(frame.encode());
    bytes
}

/// The frame inside a log datagram, `None` for anything else.
pub(crate) fn decode(bytes: &[u8]) -> Option<ClipboardFrame> {
    let (&first, rest) = bytes.split_first()?;
    if !log_frames::is_log_frame(first) {
        return None;
    }
    ClipboardFrame::decode(rest).ok()
}

fn limits() -> Limits {
    Limits {
        max_text: MAX_BUNDLE,
        max_snapshot: MAX_BUNDLE,
        ..Limits::default()
    }
}

#[derive(Default)]
pub(crate) struct LogShare {
    outgoing: HashMap<Route, OutgoingTransfer>,
    incoming: HashMap<Route, IncomingTransfer>,
    /// the last finished incoming transfer per route and its final
    /// acknowledgements: late retransmissions of it are answered with them
    /// instead of starting it over
    finished: HashMap<Route, (u32, Vec<ClipboardFrame>)>,
    next_serial: u32,
}

impl LogShare {
    /// Start sending `text` to the peer at `route` (replacing a transfer
    /// still running there).
    pub(crate) fn send(&mut self, route: Route, text: &str, now: Instant) -> Outbox {
        let mut text = text.as_bytes();
        if text.len() > MAX_BUNDLE {
            // keep the end: the newest records matter most
            text = &text[text.len() - MAX_BUNDLE..];
        }
        self.next_serial = self.next_serial.wrapping_add(1);
        let snapshot = ClipboardSnapshot::from_items([(Format::Text, text.to_vec())]);
        let mut transfer = OutgoingTransfer::new(self.next_serial, 0, &snapshot);
        let out = transfer
            .poll(now)
            .iter()
            .map(|frame| (route, encode(frame)))
            .collect();
        self.outgoing.insert(route, transfer);
        out
    }

    /// Handle a log frame from `route`. Returns what to send back and, when
    /// a bundle just arrived complete, its text.
    pub(crate) fn on_frame(
        &mut self,
        route: Route,
        frame: ClipboardFrame,
        now: Instant,
    ) -> (Outbox, Option<String>) {
        let mut out = Vec::new();
        let mut done = None;
        match frame {
            ClipboardFrame::Offer {
                serial,
                origin,
                hash,
                items,
            } => {
                if let Some((done_serial, acks)) = self.finished.get(&route) {
                    if *done_serial == serial {
                        out.extend(acks.iter().map(|ack| (route, encode(ack))));
                        return (out, None);
                    }
                }
                if let Some(existing) = self.incoming.get(&route) {
                    if existing.serial() == serial {
                        // a retransmitted offer: say what already arrived
                        out.extend(existing.acks().iter().map(|ack| (route, encode(ack))));
                        return (out, None);
                    }
                }
                match IncomingTransfer::from_offer(serial, origin, hash, &items, &limits(), now) {
                    Ok(transfer) => {
                        self.incoming.insert(route, transfer);
                    }
                    Err(e) => {
                        log::warn!("logs from {route:?} refused: {e}");
                        out.push((route, encode(&ClipboardFrame::Cancel { serial })));
                    }
                }
            }
            ClipboardFrame::Chunk {
                serial,
                mime,
                offset,
                total,
                data,
            } => {
                if let Some((done_serial, acks)) = self.finished.get(&route) {
                    if *done_serial == serial {
                        out.extend(acks.iter().map(|ack| (route, encode(ack))));
                        return (out, None);
                    }
                }
                if let Some(transfer) = self.incoming.get_mut(&route) {
                    match transfer.on_chunk(serial, mime, offset, total, &data, now) {
                        Ok(ack) => out.extend(ack.map(|ack| (route, encode(&ack)))),
                        Err(e) => log::debug!("bad log chunk from {route:?}: {e}"),
                    }
                    if transfer.is_complete() {
                        // the last acknowledgements tell the sender it is over
                        let acks = transfer.acks();
                        out.extend(acks.iter().map(|ack| (route, encode(ack))));
                        self.finished.insert(route, (transfer.serial(), acks));
                        let transfer = self.incoming.remove(&route).expect("present");
                        match transfer.assemble() {
                            Ok(snapshot) => {
                                done = snapshot
                                    .get(Format::Text)
                                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned());
                            }
                            Err(e) => log::warn!("logs from {route:?} arrived damaged: {e}"),
                        }
                    }
                }
            }
            ClipboardFrame::Ack {
                serial,
                mime,
                base,
                bitmap,
            } => {
                if let Some(transfer) = self.outgoing.get_mut(&route) {
                    transfer.on_ack(serial, mime, base, bitmap);
                    out.extend(
                        transfer
                            .poll(now)
                            .iter()
                            .map(|frame| (route, encode(frame))),
                    );
                    if transfer.is_done() {
                        log::info!("logs sent to {route:?}");
                        self.outgoing.remove(&route);
                    }
                }
            }
            ClipboardFrame::Cancel { serial } => {
                if self
                    .incoming
                    .get(&route)
                    .is_some_and(|transfer| transfer.serial() == serial)
                {
                    self.incoming.remove(&route);
                }
                if self
                    .outgoing
                    .get(&route)
                    .is_some_and(|transfer| transfer.serial() == serial)
                {
                    self.outgoing.remove(&route);
                }
            }
        }
        (out, done)
    }

    /// Retransmit what is due and drop dead transfers.
    pub(crate) fn poll(&mut self, now: Instant) -> Outbox {
        let mut out = Vec::new();
        self.outgoing.retain(|route, transfer| {
            out.extend(
                transfer
                    .poll(now)
                    .iter()
                    .map(|frame| (*route, encode(frame))),
            );
            if transfer.is_failed() {
                log::warn!("sending logs to {route:?} failed: the peer stopped answering");
            }
            !transfer.is_done() && !transfer.is_failed()
        });
        self.incoming.retain(|route, transfer| {
            let alive = !transfer.timed_out(now);
            if !alive {
                log::warn!("logs from {route:?} stopped arriving");
            }
            alive
        });
        out
    }

    /// Whether a transfer is running (the caller then polls often).
    pub(crate) fn busy(&self) -> bool {
        !self.outgoing.is_empty() || !self.incoming.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// Deliver every datagram of `outbox` to `to` (dropping every `drop`th
    /// one when non-zero), returning its replies and any finished text.
    fn deliver(
        outbox: Outbox,
        to: &mut LogShare,
        from: Route,
        now: Instant,
        drop: usize,
        counter: &mut usize,
    ) -> (Outbox, Option<String>) {
        let mut replies = Vec::new();
        let mut done = None;
        for (_, bytes) in outbox {
            *counter += 1;
            if drop != 0 && counter.is_multiple_of(drop) {
                continue;
            }
            let frame = decode(&bytes).expect("a log frame");
            let (out, text) = to.on_frame(from, frame, now);
            replies.extend(out);
            done = done.or(text);
        }
        (replies, done)
    }

    fn transfer(text: &str, drop: usize) -> String {
        let mut sender = LogShare::default();
        let mut receiver = LogShare::default();
        let a_to_b = Route::Outgoing(1);
        let b_to_a = Route::Incoming("192.168.1.9:4242".parse().unwrap());
        let mut now = Instant::now();
        let mut counter = 0;
        let mut outbox = sender.send(a_to_b, text, now);
        for _ in 0..10_000 {
            let (replies, done) = deliver(outbox, &mut receiver, b_to_a, now, drop, &mut counter);
            if let Some(text) = done {
                // the final acknowledgements finish the sender too
                deliver(replies, &mut sender, a_to_b, now, 0, &mut counter);
                assert!(!sender.busy(), "the sender is done");
                assert!(!receiver.busy());
                return text;
            }
            let (more, _) = deliver(replies, &mut sender, a_to_b, now, drop, &mut counter);
            now += Duration::from_millis(50);
            outbox = more;
            outbox.extend(sender.poll(now));
            receiver.poll(now);
        }
        panic!("the logs never arrived");
    }

    #[test]
    fn a_bundle_arrives_whole() {
        let text: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        assert_eq!(transfer(&text, 0), text);
    }

    #[test]
    fn a_bundle_survives_lost_datagrams() {
        let text: String = (0..5_000).map(|i| format!("record {i}\n")).collect();
        assert_eq!(transfer(&text, 7), text);
    }

    #[test]
    fn other_datagrams_are_not_log_frames() {
        assert!(decode(&[]).is_none());
        let clipboard = ClipboardFrame::Cancel { serial: 3 }.encode();
        assert!(decode(&clipboard).is_none(), "a plain clipboard frame");
        assert_eq!(
            decode(&encode(&ClipboardFrame::Cancel { serial: 3 })),
            Some(ClipboardFrame::Cancel { serial: 3 })
        );
    }
}
