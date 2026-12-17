//! Screen layout shared between peers and the edge mapping.
//!
//! Every crossing coordinate on the wire (`EnterAt` / `LeaveAt` `along`) is a
//! fraction of the *sender's* desktop edge: 0.0 = top/left end of its bounding
//! box, 1.0 = bottom/right end. Used as is, leaving at the middle of one
//! desktop enters at the middle of the other (the proportional mapping).
//!
//! The literal mapping places the peer's desktop pixel for pixel next to
//! this one, at an offset the user picks in the screen layout. Once both
//! layouts are known, the proportional mapping spans the monitors that face
//! each other rather than the whole bounding boxes. The capture
//! side converts its own fraction into the peer's before sending `EnterAt`,
//! and the peer's `LeaveAt` fraction back into its own, so the peer needs no
//! knowledge of the mapping (and legacy peers keep working).
//!
//! Peers that advertise `DISPLAY_LAYOUT` send their monitors as
//! [`ProtoEvent::Display`] parts; [`LayoutParts`] puts them back together.

use lan_mouse_ipc::{DisplayRect, EdgeMapping, Position};
use lan_mouse_proto::ProtoEvent;

/// Monitors shared at most; the rest of a larger desk is left out.
pub(crate) const MAX_DISPLAYS: usize = 16;

/// Bounding box `(x, y, width, height)` of a desktop.
pub(crate) fn bounding_box(displays: &[DisplayRect]) -> Option<(i64, i64, i64, i64)> {
    let mut usable = displays.iter().filter(|d| d.width > 0 && d.height > 0);
    let first = usable.next()?;
    let (mut left, mut top) = (i64::from(first.x), i64::from(first.y));
    let mut right = left + i64::from(first.width);
    let mut bottom = top + i64::from(first.height);
    for d in usable {
        left = left.min(i64::from(d.x));
        top = top.min(i64::from(d.y));
        right = right.max(i64::from(d.x) + i64::from(d.width));
        bottom = bottom.max(i64::from(d.y) + i64::from(d.height));
    }
    Some((left, top, right - left, bottom - top))
}

/// Length of the desktop edge facing `pos`: the height for a peer on the
/// left or right, the width for one above or below.
fn edge_length(displays: &[DisplayRect], pos: Position) -> Option<f64> {
    let (_, _, width, height) = bounding_box(displays)?;
    let length = match pos {
        Position::Left | Position::Right => height,
        Position::Top | Position::Bottom => width,
    };
    (length > 0).then_some(length as f64)
}

/// The stretch of the desktop edge facing `pos` that monitors really cover,
/// from the start of the bounding box: the monitors flush with that side of
/// the box (the ones a crossing leaves or enters through), from the first
/// one's start to the last one's end.
fn facing_span(displays: &[DisplayRect], pos: Position) -> Option<(f64, f64)> {
    let (left, top, width, height) = bounding_box(displays)?;
    let (right, bottom) = (left + width, top + height);
    let mut span: Option<(i64, i64)> = None;
    for d in displays.iter().filter(|d| d.width > 0 && d.height > 0) {
        let (x, y) = (i64::from(d.x), i64::from(d.y));
        let (w, h) = (i64::from(d.width), i64::from(d.height));
        let (touches, lo, hi) = match pos {
            Position::Left => (x == left, y - top, y + h - top),
            Position::Right => (x + w == right, y - top, y + h - top),
            Position::Top => (y == top, x - left, x + w - left),
            Position::Bottom => (y + h == bottom, x - left, x + w - left),
        };
        if touches {
            span = Some(span.map_or((lo, hi), |(a, b)| (a.min(lo), b.max(hi))));
        }
    }
    span.filter(|(lo, hi)| hi > lo)
        .map(|(lo, hi)| (lo as f64, hi as f64))
}

/// Conversion between this desktop's edge fraction and the peer's.
///
/// Positions along the edge are pixels from the start of each bounding box
/// (the basis of the fractions on the wire); the peer's pixel is
/// `scale * ours + shift`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EdgeMap {
    local_len: f64,
    peer_len: f64,
    scale: f64,
    shift: f64,
}

impl EdgeMap {
    /// The conversion for a peer at `pos`, or `None` when a layout is
    /// unknown (the fraction then passes through unchanged).
    ///
    /// Literal: pixel for pixel, the peer's edge starting `offset` pixels
    /// along ours. Proportional: the stretch of our edge that faces the peer
    /// spans the whole stretch of its edge that faces us. Fractions of the
    /// bounding boxes alone would not do: next to a taller monitor, only the
    /// part of a desktop's box that is really screen is reachable.
    pub(crate) fn new(
        mapping: EdgeMapping,
        pos: Position,
        local: &[DisplayRect],
        peer: &[DisplayRect],
    ) -> Option<Self> {
        let local_len = edge_length(local, pos)?;
        let peer_len = edge_length(peer, pos)?;
        let (scale, shift) = match mapping {
            EdgeMapping::Literal { offset } => (1.0, -f64::from(offset)),
            EdgeMapping::Proportional => {
                let (local_lo, local_hi) = facing_span(local, pos)?;
                let (peer_lo, peer_hi) = facing_span(peer, pos.opposite())?;
                let scale = (peer_hi - peer_lo) / (local_hi - local_lo);
                (scale, peer_lo - scale * local_lo)
            }
        };
        Some(Self {
            local_len,
            peer_len,
            scale,
            shift,
        })
    }

    /// Our crossing fraction as the peer's. A crossing beyond the shared
    /// stretch enters at its nearest end.
    pub(crate) fn toward_peer(&self, along: f32) -> f32 {
        let pixel = f64::from(along.clamp(0.0, 1.0)) * self.local_len;
        ((self.scale * pixel + self.shift) / self.peer_len).clamp(0.0, 1.0) as f32
    }

    /// The peer's exit fraction as ours.
    pub(crate) fn back_from_peer(&self, along: f32) -> f32 {
        let pixel = (f64::from(along.clamp(0.0, 1.0)) * self.peer_len - self.shift) / self.scale;
        (pixel / self.local_len).clamp(0.0, 1.0) as f32
    }
}

/// The capture backend's monitors in the IPC type.
pub(crate) fn local_displays() -> Vec<DisplayRect> {
    input_capture::local_displays()
        .into_iter()
        .map(|d| DisplayRect {
            x: d.x,
            y: d.y,
            width: d.width,
            height: d.height,
        })
        .collect()
}

/// The events that share `displays` with a peer.
pub(crate) fn display_events(generation: u8, displays: &[DisplayRect]) -> Vec<ProtoEvent> {
    let displays = &displays[..displays.len().min(MAX_DISPLAYS)];
    let count = displays.len() as u8;
    displays
        .iter()
        .enumerate()
        .map(|(index, d)| ProtoEvent::Display {
            generation,
            index: index as u8,
            count,
            x: d.x,
            y: d.y,
            width: d.width.min(u32::from(u16::MAX)) as u16,
            height: d.height.min(u32::from(u16::MAX)) as u16,
        })
        .collect()
}

/// One received [`ProtoEvent::Display`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DisplayPart {
    generation: u8,
    index: u8,
    count: u8,
    rect: DisplayRect,
}

impl DisplayPart {
    pub(crate) fn from_event(event: ProtoEvent) -> Option<Self> {
        let ProtoEvent::Display {
            generation,
            index,
            count,
            x,
            y,
            width,
            height,
        } = event
        else {
            return None;
        };
        Some(Self {
            generation,
            index,
            count,
            rect: DisplayRect {
                x,
                y,
                width: u32::from(width),
                height: u32::from(height),
            },
        })
    }
}

/// Where a PC placed its peer: the peer's side on its desk, the crossing
/// mapping, and when the user set them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Placement {
    pub(crate) pos: Position,
    pub(crate) mapping: EdgeMapping,
    /// Unix ms
    pub(crate) changed_at: u64,
}

impl Placement {
    pub(crate) fn from_event(event: ProtoEvent) -> Option<Self> {
        let ProtoEvent::Placement {
            pos,
            literal,
            offset,
            changed_at,
        } = event
        else {
            return None;
        };
        let pos = match pos {
            lan_mouse_proto::Position::Left => Position::Left,
            lan_mouse_proto::Position::Right => Position::Right,
            lan_mouse_proto::Position::Top => Position::Top,
            lan_mouse_proto::Position::Bottom => Position::Bottom,
        };
        let mapping = if literal {
            EdgeMapping::Literal { offset }
        } else {
            EdgeMapping::Proportional
        };
        Some(Self {
            pos,
            mapping,
            changed_at,
        })
    }

    pub(crate) fn to_event(self) -> ProtoEvent {
        let (literal, offset) = match self.mapping {
            EdgeMapping::Literal { offset } => (true, offset),
            EdgeMapping::Proportional => (false, 0),
        };
        ProtoEvent::Placement {
            pos: match self.pos {
                Position::Left => lan_mouse_proto::Position::Left,
                Position::Right => lan_mouse_proto::Position::Right,
                Position::Top => lan_mouse_proto::Position::Top,
                Position::Bottom => lan_mouse_proto::Position::Bottom,
            },
            literal,
            offset,
            changed_at: self.changed_at,
        }
    }

    /// The same arrangement seen from the other PC: the opposite side, and
    /// in the literal mode this PC's edge starting where the other's
    /// started, negated (both offsets measure one edge against the other).
    pub(crate) fn mirrored(self) -> Self {
        Self {
            pos: self.pos.opposite(),
            mapping: match self.mapping {
                EdgeMapping::Literal { offset } => EdgeMapping::Literal {
                    offset: offset.saturating_neg(),
                },
                EdgeMapping::Proportional => EdgeMapping::Proportional,
            },
            changed_at: self.changed_at,
        }
    }
}

/// Collects the parts of a peer's layout.
#[derive(Debug, Default)]
pub(crate) struct LayoutParts {
    generation: Option<u8>,
    parts: Vec<Option<DisplayRect>>,
}

impl LayoutParts {
    /// Add a part; returns the whole layout once every part of its
    /// generation arrived (again on every later part of it, as the peer
    /// repeats its layout). A part of a new generation starts over.
    pub(crate) fn add(&mut self, part: DisplayPart) -> Option<Vec<DisplayRect>> {
        let count = usize::from(part.count);
        if count == 0 || count > MAX_DISPLAYS || part.index >= part.count {
            return None;
        }
        if self.generation != Some(part.generation) || self.parts.len() != count {
            self.generation = Some(part.generation);
            self.parts = vec![None; count];
        }
        self.parts[usize::from(part.index)] = Some(part.rect);
        self.parts.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> DisplayRect {
        DisplayRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn unknown_layouts_pass_the_fraction_through() {
        let desk = [rect(0, 0, 1920, 1080)];
        for mapping in [
            EdgeMapping::Proportional,
            EdgeMapping::Literal { offset: 0 },
        ] {
            assert_eq!(EdgeMap::new(mapping, Position::Right, &desk, &[]), None);
            assert_eq!(EdgeMap::new(mapping, Position::Right, &[], &desk), None);
        }
    }

    #[test]
    fn proportional_mapping_of_whole_edges_keeps_the_fraction() {
        let local = [rect(0, 0, 1536, 960)];
        let peer = [rect(0, 0, 1920, 1080)];
        let map = EdgeMap::new(EdgeMapping::Proportional, Position::Right, &local, &peer).unwrap();
        for along in [0.0, 0.25, 0.5, 0.9, 1.0] {
            assert!((map.toward_peer(along) - along).abs() < 1e-5);
            assert!((map.back_from_peer(along) - along).abs() < 1e-5);
        }
    }

    #[test]
    fn proportional_mapping_spans_the_monitors_that_face_each_other() {
        // A laptop with, to its right, a PC whose 768 px tall monitor faces
        // it and whose 1080 px tall second monitor starts 150 px higher.
        let local = [rect(0, 0, 1536, 960)];
        let peer = [rect(0, 0, 1366, 768), rect(1366, -150, 1920, 1080)];
        let map = EdgeMap::new(EdgeMapping::Proportional, Position::Right, &local, &peer).unwrap();
        // The peer's box is 1080 tall from y -150; its facing monitor spans
        // fractions 150/1080 to 918/1080, and our whole edge maps onto it.
        let (top, bottom) = (150.0 / 1080.0, 918.0 / 1080.0);
        assert!((map.toward_peer(0.0) - top).abs() < 1e-5);
        assert!((map.toward_peer(1.0) - bottom).abs() < 1e-5);
        assert!((map.toward_peer(0.5) - (top + bottom) / 2.0).abs() < 1e-5);
        // Leaving the facing monitor at its ends comes back at our ends.
        assert!(map.back_from_peer(top).abs() < 1e-5);
        assert!((map.back_from_peer(bottom) - 1.0).abs() < 1e-5);
        assert!((map.back_from_peer(0.5) - (0.5 - top) / (bottom - top)).abs() < 1e-4);
        // Seen from the peer: its facing monitor spans our whole edge.
        let back = EdgeMap::new(EdgeMapping::Proportional, Position::Left, &peer, &local).unwrap();
        assert!(back.toward_peer(top).abs() < 1e-5);
        assert!((back.toward_peer(bottom) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn literal_mapping_keeps_the_pixel_row() {
        // A 1440 px tall desk with a 1080 px tall laptop to its right, its top
        // 200 px below ours.
        let local = [rect(0, 0, 2560, 1440)];
        let peer = [rect(0, 0, 1920, 1080)];
        let map = EdgeMap::new(
            EdgeMapping::Literal { offset: 200 },
            Position::Right,
            &local,
            &peer,
        )
        .unwrap();
        // Our row 740 (fraction 740/1440) is the laptop's row 540: its middle.
        let along = map.toward_peer(740.0 / 1440.0);
        assert!((along - 0.5).abs() < 1e-4, "{along}");
        // Above or below the shared stretch: its nearest end.
        assert_eq!(map.toward_peer(0.0), 0.0);
        assert_eq!(map.toward_peer(1.0), 1.0);
        // And back: the laptop's middle is our row 740.
        let back = map.back_from_peer(0.5);
        assert!((back - 740.0 / 1440.0).abs() < 1e-4, "{back}");
    }

    #[test]
    fn literal_mapping_uses_the_axis_of_the_side() {
        // Peer below: the widths matter, a negative offset starts it before
        // our left end.
        let local = [rect(0, 0, 1920, 1080)];
        let peer = [rect(-1920, 0, 1920, 1080), rect(0, 0, 1920, 1080)];
        let map = EdgeMap::new(
            EdgeMapping::Literal { offset: -960 },
            Position::Bottom,
            &local,
            &peer,
        )
        .unwrap();
        // Our left end is pixel 960 of the 3840 px wide peer.
        assert!((map.toward_peer(0.0) - 0.25).abs() < 1e-4);
        assert!((map.toward_peer(1.0) - 0.75).abs() < 1e-4);
        assert!((map.back_from_peer(0.5) - 0.5).abs() < 1e-4);
        // A peer exit past our right end comes back at it.
        assert_eq!(map.back_from_peer(1.0), 1.0);
    }

    #[test]
    fn the_bounding_box_spans_offset_monitors() {
        let desk = [rect(0, 0, 1920, 1080), rect(1920, -300, 2560, 1440)];
        assert_eq!(bounding_box(&desk), Some((0, -300, 4480, 1440)));
        assert_eq!(bounding_box(&[rect(5, 5, 0, 10)]), None);
    }

    #[test]
    fn a_layout_survives_the_wire_and_out_of_order_parts() {
        let desk = vec![rect(-1920, 120, 1920, 1080), rect(0, 0, 2560, 1440)];
        let events = display_events(3, &desk);
        assert_eq!(events.len(), 2);
        let mut parts = LayoutParts::default();
        let decoded: Vec<_> = events
            .iter()
            .rev()
            .map(|e| DisplayPart::from_event(*e).unwrap())
            .collect();
        assert_eq!(parts.add(decoded[0]), None, "half a layout");
        assert_eq!(parts.add(decoded[1]), Some(desk.clone()));
        // Repeated parts keep answering with the complete layout.
        assert_eq!(parts.add(decoded[0]), Some(desk));
    }

    #[test]
    fn a_new_generation_never_mixes_with_the_old_one() {
        let old = display_events(1, &[rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)]);
        let new = display_events(2, &[rect(0, 0, 1280, 800), rect(1280, 0, 1280, 800)]);
        let mut parts = LayoutParts::default();
        parts.add(DisplayPart::from_event(old[0]).unwrap());
        assert_eq!(parts.add(DisplayPart::from_event(new[1]).unwrap()), None);
        assert_eq!(
            parts.add(DisplayPart::from_event(new[0]).unwrap()),
            Some(vec![rect(0, 0, 1280, 800), rect(1280, 0, 1280, 800)])
        );
    }

    #[test]
    fn a_placement_mirrors_onto_the_other_pc() {
        let placement = Placement {
            pos: Position::Left,
            mapping: EdgeMapping::Literal { offset: 200 },
            changed_at: 1_700_000_000_000,
        };
        let back = Placement::from_event(placement.to_event()).unwrap();
        assert_eq!(back, placement);
        let mirrored = placement.mirrored();
        assert_eq!(mirrored.pos, Position::Right);
        assert_eq!(mirrored.mapping, EdgeMapping::Literal { offset: -200 });
        assert_eq!(mirrored.changed_at, placement.changed_at);
        assert_eq!(mirrored.mirrored(), placement);
        // The two literal maps describe the same pixels from both sides.
        let a = [rect(0, 0, 2560, 1440)];
        let b = [rect(0, 0, 1920, 1080)];
        let from_a = EdgeMap::new(placement.mapping, Position::Left, &a, &b).unwrap();
        let from_b = EdgeMap::new(mirrored.mapping, Position::Right, &b, &a).unwrap();
        let entering_b = from_a.toward_peer(900.0 / 1440.0);
        assert!((entering_b - 700.0 / 1080.0).abs() < 1e-4);
        assert!((from_b.toward_peer(entering_b) - 900.0 / 1440.0).abs() < 1e-4);
        let proportional = Placement {
            mapping: EdgeMapping::Proportional,
            ..placement
        };
        assert_eq!(proportional.mirrored().mapping, EdgeMapping::Proportional);
    }

    #[test]
    fn malformed_parts_are_ignored() {
        let mut parts = LayoutParts::default();
        let part = |index, count| DisplayPart {
            generation: 0,
            index,
            count,
            rect: rect(0, 0, 10, 10),
        };
        assert_eq!(parts.add(part(0, 0)), None);
        assert_eq!(parts.add(part(2, 2)), None);
        assert_eq!(parts.add(part(0, MAX_DISPLAYS as u8 + 1)), None);
        assert_eq!(DisplayPart::from_event(ProtoEvent::Ping), None);
    }
}
