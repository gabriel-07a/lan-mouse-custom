//! The screen layout editor: this PC's monitors and the peer's, drawn to
//! scale, the peer dragged to the side (and, in the literal mode, the spot)
//! where it sits on the desk.
//!
//! Geometry is in the desktops' own pixels, with this desktop's bounding box
//! at the origin. The peer's placement is the pair the service stores: the
//! side it is on and the offset along that edge.

use gpui::{Context, MouseButton, SharedString, div, prelude::*, rgb};
use lan_mouse_ipc::{ClientHandle, DisplayRect, EdgeMapping, FrontendRequest, Position};

use crate::{ACCENT, BORDER, Dashboard, GREEN, Language, MUTED, TEXT, px, ui_scale};

/// Size of the drawing, in UI pixels.
const CANVAS_W: f32 = 680.0;
const CANVAS_H: f32 = 280.0;
const CANVAS_PAD: f32 = 16.0;
/// The peer's colour (violet, next to the accent blue of this PC).
const PEER: u32 = 0xa78bfa;
/// Within this fraction of the edge, a dragged peer clicks into alignment
/// (tops, centres or bottoms level).
const MAGNET: f64 = 0.03;

/// A desktop: its monitors relative to its bounding box, and the box size.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Desk {
    monitors: Vec<(f64, f64, f64, f64)>,
    width: f64,
    height: f64,
    /// `false` for the stand-in drawn while the real layout is unknown
    known: bool,
}

impl Desk {
    pub(crate) fn from_displays(displays: &[DisplayRect]) -> Option<Self> {
        let usable: Vec<_> = displays
            .iter()
            .filter(|d| d.width > 0 && d.height > 0)
            .collect();
        let left = usable.iter().map(|d| i64::from(d.x)).min()?;
        let top = usable.iter().map(|d| i64::from(d.y)).min()?;
        let right = usable
            .iter()
            .map(|d| i64::from(d.x) + i64::from(d.width))
            .max()?;
        let bottom = usable
            .iter()
            .map(|d| i64::from(d.y) + i64::from(d.height))
            .max()?;
        Some(Self {
            monitors: usable
                .iter()
                .map(|d| {
                    (
                        (i64::from(d.x) - left) as f64,
                        (i64::from(d.y) - top) as f64,
                        f64::from(d.width),
                        f64::from(d.height),
                    )
                })
                .collect(),
            width: (right - left) as f64,
            height: (bottom - top) as f64,
            known: true,
        })
    }

    /// A 16:9 screen about the size of `other`, drawn while a layout is
    /// unknown.
    pub(crate) fn stand_in(other: Option<&Desk>) -> Self {
        let height = other.map_or(1080.0, |d| (d.height * 0.8).max(1.0));
        let width = (height * 16.0 / 9.0).round();
        Self {
            monitors: vec![(0.0, 0.0, width, height)],
            width,
            height,
            known: false,
        }
    }

    fn edge(&self, side: Position) -> f64 {
        match side {
            Position::Left | Position::Right => self.height,
            Position::Top | Position::Bottom => self.width,
        }
    }
}

/// The peer's box origin for a placement, in this desktop's coordinates.
pub(crate) fn place(local: &Desk, peer: &Desk, side: Position, offset: f64) -> (f64, f64) {
    match side {
        Position::Right => (local.width, offset),
        Position::Left => (-peer.width, offset),
        Position::Bottom => (offset, local.height),
        Position::Top => (offset, -peer.height),
    }
}

/// The offset that centres the peer on the edge.
pub(crate) fn centred(local: &Desk, peer: &Desk, side: Position) -> f64 {
    ((local.edge(side) - peer.edge(side)) / 2.0).round()
}

/// Glue a peer dropped with its box at `free` to the nearest side. In the
/// literal mode the offset follows the drop, keeps some shared edge and
/// clicks into alignment near it; otherwise the peer is centred.
pub(crate) fn snap(local: &Desk, peer: &Desk, free: (f64, f64), literal: bool) -> (Position, f64) {
    let dx = (free.0 + peer.width / 2.0 - local.width / 2.0) / ((local.width + peer.width) / 2.0);
    let dy =
        (free.1 + peer.height / 2.0 - local.height / 2.0) / ((local.height + peer.height) / 2.0);
    let side = if dx.abs() >= dy.abs() {
        if dx >= 0.0 {
            Position::Right
        } else {
            Position::Left
        }
    } else if dy >= 0.0 {
        Position::Bottom
    } else {
        Position::Top
    };
    if !literal {
        return (side, centred(local, peer, side));
    }
    let along = match side {
        Position::Left | Position::Right => free.1,
        Position::Top | Position::Bottom => free.0,
    };
    let (ours, theirs) = (local.edge(side), peer.edge(side));
    let overlap = (ours.min(theirs) / 8.0).max(1.0);
    let mut offset = along.clamp(overlap - theirs, ours - overlap);
    for aligned in [0.0, ours - theirs, (ours - theirs) / 2.0] {
        if (offset - aligned).abs() <= MAGNET * ours {
            offset = aligned;
            break;
        }
    }
    (side, offset.round())
}

/// The stretch of this desktop's edge (start, end along it) where the
/// pointer crosses into the peer.
pub(crate) fn shared_stretch(local: &Desk, peer: &Desk, side: Position, offset: f64) -> (f64, f64) {
    let ours = local.edge(side);
    (
        offset.clamp(0.0, ours),
        (offset + peer.edge(side)).clamp(0.0, ours),
    )
}

/// Scale and origin (where this desktop's corner is drawn) that fit both
/// desks, the peer at `peer_at`, centred in the canvas. Kept fixed while the
/// peer is dragged, so the drawing does not jump under the pointer.
fn viewport(local: &Desk, peer: &Desk, peer_at: (f64, f64)) -> (f64, f64, f64) {
    let left = peer_at.0.min(0.0);
    let top = peer_at.1.min(0.0);
    let right = (peer_at.0 + peer.width).max(local.width);
    let bottom = (peer_at.1 + peer.height).max(local.height);
    let room_w = f64::from(CANVAS_W - 2.0 * CANVAS_PAD);
    let room_h = f64::from(CANVAS_H - 2.0 * CANVAS_PAD);
    let scale = (room_w / (right - left)).min(room_h / (bottom - top));
    let origin_x = (f64::from(CANVAS_W) - (right - left) * scale) / 2.0 - left * scale;
    let origin_y = (f64::from(CANVAS_H) - (bottom - top) * scale) / 2.0 - top * scale;
    (scale, origin_x, origin_y)
}

/// An open layout editor for one peer.
#[derive(Clone, Debug)]
pub(crate) struct LayoutEditor {
    pub(crate) members: Vec<ClientHandle>,
    side: Position,
    offset: f64,
    literal: bool,
    /// the side and mapping stored now, to tell whether Save changes anything
    saved: (Position, EdgeMapping),
    drag: Option<Drag>,
}

#[derive(Clone, Copy, Debug)]
struct Drag {
    /// mouse position where the drag started, in window pixels
    mouse: (f32, f32),
    /// the peer's box origin then
    start: (f64, f64),
    /// the drawing's scale and origin, frozen for the drag
    view: (f64, f64, f64),
}

impl LayoutEditor {
    pub(crate) fn new(members: Vec<ClientHandle>, side: Position, mapping: EdgeMapping) -> Self {
        let (offset, literal) = match mapping {
            EdgeMapping::Literal { offset } => (f64::from(offset), true),
            EdgeMapping::Proportional => (f64::NAN, false),
        };
        Self {
            members,
            side,
            offset,
            literal,
            saved: (side, mapping),
            drag: None,
        }
    }

    fn mapping(&self) -> EdgeMapping {
        if self.literal {
            EdgeMapping::Literal {
                offset: self.offset as i32,
            }
        } else {
            EdgeMapping::Proportional
        }
    }
}

impl Dashboard {
    pub(crate) fn open_layout_editor(&mut self, members: &[ClientHandle]) {
        let Some(peer) = self.aggregate_members(members) else {
            return;
        };
        self.layout_editor = Some(LayoutEditor::new(
            members.to_vec(),
            peer.position,
            peer.edge_mapping,
        ));
    }

    /// The two desks being drawn, with stand-ins for unknown layouts.
    fn layout_desks(&self, editor: &LayoutEditor) -> (Desk, Desk) {
        let peer_displays = self
            .aggregate_members(&editor.members)
            .map(|peer| peer.peer_displays)
            .unwrap_or_default();
        let local = Desk::from_displays(&self.local_displays);
        let peer = Desk::from_displays(&peer_displays);
        match (local, peer) {
            (Some(local), Some(peer)) => (local, peer),
            (Some(local), None) => {
                let peer = Desk::stand_in(Some(&local));
                (local, peer)
            }
            (None, Some(peer)) => (Desk::stand_in(Some(&peer)), peer),
            (None, None) => {
                let local = Desk::stand_in(None);
                let peer = Desk::stand_in(Some(&local));
                (local, peer)
            }
        }
    }

    fn layout_offset(&self, editor: &LayoutEditor, local: &Desk, peer: &Desk) -> f64 {
        if editor.literal && editor.offset.is_finite() {
            editor.offset
        } else {
            centred(local, peer, editor.side)
        }
    }

    fn set_layout_literal(&mut self, literal: bool) {
        let Some(editor) = self.layout_editor.clone() else {
            return;
        };
        let (local, peer) = self.layout_desks(&editor);
        let offset = self.layout_offset(&editor, &local, &peer);
        if let Some(editor) = self.layout_editor.as_mut() {
            editor.literal = literal;
            editor.offset = offset;
        }
    }

    fn layout_drag_move(&mut self, mouse: (f32, f32)) -> bool {
        let Some(editor) = self.layout_editor.clone() else {
            return false;
        };
        let Some(drag) = editor.drag else {
            return false;
        };
        let (local, peer) = self.layout_desks(&editor);
        let (scale, _, _) = drag.view;
        let zoom = f64::from(ui_scale());
        let free = (
            drag.start.0 + f64::from(mouse.0 - drag.mouse.0) / zoom / scale,
            drag.start.1 + f64::from(mouse.1 - drag.mouse.1) / zoom / scale,
        );
        let (side, offset) = snap(&local, &peer, free, editor.literal);
        if let Some(editor) = self.layout_editor.as_mut() {
            editor.side = side;
            editor.offset = offset;
        }
        true
    }

    fn save_layout(&mut self) {
        let Some(editor) = self.layout_editor.take() else {
            return;
        };
        let mapping = editor.mapping();
        if editor.side != editor.saved.0 {
            self.set_position(&editor.members, editor.side);
        }
        if mapping != editor.saved.1 {
            for handle in &editor.members {
                self.send(FrontendRequest::UpdateEdgeMapping(*handle, mapping));
            }
        }
    }

    pub(crate) fn render_layout_editor(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(editor) = self.layout_editor.clone() else {
            return div().into_any_element();
        };
        let Some(peer_view) = self.aggregate_members(&editor.members) else {
            return div().into_any_element();
        };
        let (local, peer) = self.layout_desks(&editor);
        let offset = self.layout_offset(&editor, &local, &peer);
        let (peer_x, peer_y) = place(&local, &peer, editor.side, offset);
        let view = editor.drag.map_or_else(
            || viewport(&local, &peer, (peer_x, peer_y)),
            |drag| drag.view,
        );
        let (scale, origin_x, origin_y) = view;
        let dragging = editor.drag.is_some();
        let pt = self.language == Language::PortugueseBrazil;

        let mut shapes: Vec<gpui::AnyElement> = Vec::new();
        let screen = |id: String,
                      (x, y, w, h): (f64, f64, f64, f64),
                      colour: u32,
                      fill: u32,
                      known: bool,
                      title: Option<String>| {
            // A small gap keeps neighbouring monitors apart.
            let gap = 1.5;
            let left = origin_x + x * scale + gap;
            let top = origin_y + y * scale + gap;
            let (width, height) = (
                (w * scale - 2.0 * gap).max(2.0),
                (h * scale - 2.0 * gap).max(2.0),
            );
            let resolution = if known {
                format!("{}×{}", w as i64, h as i64)
            } else {
                "?".to_string()
            };
            div()
                .id(SharedString::from(id))
                .absolute()
                .left(px(left as f32))
                .top(px(top as f32))
                .w(px(width as f32))
                .h(px(height as f32))
                .rounded_md()
                .border_2()
                .border_color(rgb(colour))
                .bg(rgb(fill))
                .overflow_hidden()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_0p5()
                .when_some(title, |this, title| {
                    this.child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(TEXT))
                            .truncate()
                            .child(title),
                    )
                })
                .when(height > 34.0, |this| {
                    this.child(div().text_xs().text_color(rgb(MUTED)).child(resolution))
                })
        };

        // The largest monitor of each desk carries its name.
        let largest = |desk: &Desk| {
            desk.monitors
                .iter()
                .enumerate()
                .max_by(|a, b| (a.1.2 * a.1.3).total_cmp(&(b.1.2 * b.1.3)))
                .map(|(i, _)| i)
        };
        let local_title = largest(&local);
        let this_pc = if pt { "Este PC" } else { "This PC" };
        for (i, monitor) in local.monitors.iter().enumerate() {
            shapes.push(
                screen(
                    format!("layout-local-{i}"),
                    *monitor,
                    ACCENT,
                    0x14273d,
                    local.known,
                    (Some(i) == local_title).then(|| this_pc.to_string()),
                )
                .into_any_element(),
            );
        }
        let peer_title = largest(&peer);
        for (i, &(x, y, w, h)) in peer.monitors.iter().enumerate() {
            shapes.push(
                screen(
                    format!("layout-peer-{i}"),
                    (peer_x + x, peer_y + y, w, h),
                    PEER,
                    if dragging { 0x3a2d5c } else { 0x2a2140 },
                    peer.known,
                    (Some(i) == peer_title).then(|| peer_view.name.clone()),
                )
                .cursor_grab()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                        if let Some(editor) = this.layout_editor.as_mut() {
                            editor.drag = Some(Drag {
                                mouse: (f32::from(event.position.x), f32::from(event.position.y)),
                                start: (peer_x, peer_y),
                                view,
                            });
                        }
                        cx.notify();
                    }),
                )
                .into_any_element(),
            );
        }

        // Where the two desks meet: the whole edge when proportional, the
        // shared stretch when literal.
        let (start, end) = if editor.literal {
            shared_stretch(&local, &peer, editor.side, offset)
        } else {
            (0.0, local.edge(editor.side))
        };
        let seam = if editor.literal { GREEN } else { ACCENT };
        let thickness = 4.0;
        let (sx, sy, sw, sh) = match editor.side {
            Position::Right => (
                local.width * scale - 2.0,
                start * scale,
                thickness,
                (end - start) * scale,
            ),
            Position::Left => (-2.0, start * scale, thickness, (end - start) * scale),
            Position::Bottom => (
                start * scale,
                local.height * scale - 2.0,
                (end - start) * scale,
                thickness,
            ),
            Position::Top => (start * scale, -2.0, (end - start) * scale, thickness),
        };
        if end > start {
            shapes.push(
                div()
                    .absolute()
                    .left(px((origin_x + sx) as f32))
                    .top(px((origin_y + sy) as f32))
                    .w(px(sw as f32))
                    .h(px(sh as f32))
                    .rounded_sm()
                    .bg(rgb(seam))
                    .into_any_element(),
            );
        }

        let canvas = div()
            .id("layout-canvas")
            .relative()
            .flex_none()
            .w(px(CANVAS_W))
            .h(px(CANVAS_H))
            .rounded_lg()
            .border_1()
            .border_color(rgb(BORDER))
            .bg(rgb(0x0c0f14))
            .overflow_hidden()
            .children(shapes);

        let mode_button = |id: &'static str, label: &'static str, selected: bool, literal: bool| {
            div()
                .debug_selector(|| crate::test_name(id))
                .id(id)
                .px_3()
                .py_1p5()
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .bg(rgb(if selected { 0x1b2a3a } else { 0x1d222a }))
                .text_color(rgb(if selected { ACCENT } else { TEXT }))
                .border_1()
                .border_color(rgb(if selected { ACCENT } else { 0x1d222a }))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_layout_literal(literal);
                    cx.notify();
                }))
        };
        let explanation = match (editor.literal, pt) {
            (false, false) => {
                "The pointer keeps its relative position: leaving at the middle of this edge enters at the middle of the other screen, whatever their sizes."
            }
            (false, true) => {
                "O cursor mantém a posição relativa: saindo no meio desta borda, ele entra no meio da outra tela, seja qual for o tamanho delas."
            }
            (true, false) => {
                "The screens meet exactly as drawn, pixel for pixel. Drag the other PC along the edge to choose where; the green stretch is where the pointer crosses, and past its ends it enters at the nearest end."
            }
            (true, true) => {
                "As telas se encontram exatamente como no desenho, pixel por pixel. Arraste o outro PC ao longo da borda para escolher onde; o trecho verde é por onde o cursor passa, e além das pontas ele entra na ponta mais próxima."
            }
        };
        let unknown_note = match (local.known, peer.known, pt) {
            (true, true, _) => None,
            (_, false, false) => Some(
                "The other PC's screens are not known yet: it must be connected and on this version. Until then the literal mode works as proportional.",
            ),
            (_, false, true) => Some(
                "As telas do outro PC ainda não são conhecidas: ele precisa estar conectado e nesta versão. Até lá, o modo literal funciona como o proporcional.",
            ),
            (false, true, false) => {
                Some("This PC's screens are not known yet (input capture is not running).")
            }
            (false, true, true) => Some(
                "As telas deste PC ainda não são conhecidas (a captura de entrada não está rodando).",
            ),
        };
        let changed = (editor.side, editor.mapping()) != editor.saved;

        div()
            .id("layout-editor")
            .w_full()
            .mt_2()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .bg(rgb(0x121826))
            .border_1()
            .border_color(rgb(PEER))
            .on_mouse_move(cx.listener(|this, event: &gpui::MouseMoveEvent, _, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    if let Some(editor) = this.layout_editor.as_mut()
                        && editor.drag.take().is_some()
                    {
                        cx.notify();
                    }
                    return;
                }
                if this.layout_drag_move((f32::from(event.position.x), f32::from(event.position.y)))
                {
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(editor) = this.layout_editor.as_mut() {
                        editor.drag = None;
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(editor) = this.layout_editor.as_mut() {
                        editor.drag = None;
                    }
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(TEXT))
                                    .child(if pt { "Telas" } else { "Screens" }),
                            )
                            .child(div().text_xs().text_color(rgb(MUTED)).child(if pt {
                                format!(
                                    "Arraste {} para onde ele fica na sua mesa.",
                                    peer_view.name
                                )
                            } else {
                                format!("Drag {} to where it sits on your desk.", peer_view.name)
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(mode_button(
                                "layout-proportional",
                                if pt { "Proporcional" } else { "Proportional" },
                                !editor.literal,
                                false,
                            ))
                            .child(mode_button(
                                "layout-literal",
                                "Literal",
                                editor.literal,
                                true,
                            )),
                    ),
            )
            .child(div().w_full().flex().justify_center().child(canvas))
            .child(div().text_xs().text_color(rgb(MUTED)).child(explanation))
            .when_some(unknown_note, |this, note| {
                this.child(div().text_xs().text_color(rgb(crate::AMBER)).child(note))
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(self.action_button(
                        "layout-save",
                        self.tr("Save"),
                        if changed { ACCENT } else { 0x1d2430 },
                        if changed { 0x081018 } else { MUTED },
                        cx,
                        |this, _, _, _| this.save_layout(),
                    ))
                    .when(editor.literal, |this| {
                        this.child(self.action_button(
                            "layout-centre",
                            if pt { "Centralizar" } else { "Centre" },
                            0x1d222a,
                            TEXT,
                            cx,
                            |this, _, _, _| {
                                let Some(editor) = this.layout_editor.clone() else {
                                    return;
                                };
                                let (local, peer) = this.layout_desks(&editor);
                                let offset = centred(&local, &peer, editor.side);
                                if let Some(editor) = this.layout_editor.as_mut() {
                                    editor.offset = offset;
                                }
                            },
                        ))
                    })
                    .child(self.action_button(
                        "layout-cancel",
                        self.tr("Cancel"),
                        0x1d222a,
                        TEXT,
                        cx,
                        |this, _, _, _| this.layout_editor = None,
                    )),
            )
            .into_any_element()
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

    fn desk(displays: &[DisplayRect]) -> Desk {
        Desk::from_displays(displays).unwrap()
    }

    #[test]
    fn a_desk_is_relative_to_its_bounding_box() {
        let d = desk(&[rect(-1920, 200, 1920, 1080), rect(0, 0, 2560, 1440)]);
        assert_eq!((d.width, d.height), (4480.0, 1440.0));
        assert_eq!(d.monitors[0], (0.0, 200.0, 1920.0, 1080.0));
        assert_eq!(d.monitors[1], (1920.0, 0.0, 2560.0, 1440.0));
        assert!(Desk::from_displays(&[]).is_none());
    }

    #[test]
    fn dropping_snaps_to_the_nearest_side() {
        let local = desk(&[rect(0, 0, 2560, 1440)]);
        let peer = desk(&[rect(0, 0, 1920, 1080)]);
        // Dropped to the right and a bit low: right, centred when proportional.
        assert_eq!(
            snap(&local, &peer, (2700.0, 500.0), false),
            (Position::Right, 180.0)
        );
        // Literal keeps the height of the drop.
        assert_eq!(
            snap(&local, &peer, (2700.0, 300.0), true),
            (Position::Right, 300.0)
        );
        assert_eq!(snap(&local, &peer, (-2000.0, 0.0), false).0, Position::Left);
        assert_eq!(
            snap(&local, &peer, (300.0, 1500.0), false).0,
            Position::Bottom
        );
        assert_eq!(
            snap(&local, &peer, (300.0, -1200.0), false).0,
            Position::Top
        );
    }

    #[test]
    fn a_literal_drop_keeps_a_shared_edge_and_clicks_into_alignment() {
        let local = desk(&[rect(0, 0, 2560, 1440)]);
        let peer = desk(&[rect(0, 0, 1920, 1080)]);
        // Dragged low (still nearer the right side): some edge stays shared.
        let (side, offset) = snap(&local, &peer, (2600.0, 1400.0), true);
        assert_eq!((side, offset), (Position::Right, 1440.0 - 1080.0 / 8.0));
        // Near the top, the bottom and the centre: aligned exactly.
        assert_eq!(snap(&local, &peer, (2600.0, 20.0), true).1, 0.0);
        assert_eq!(snap(&local, &peer, (2600.0, 345.0), true).1, 360.0);
        assert_eq!(snap(&local, &peer, (2600.0, 190.0), true).1, 180.0);
    }

    #[test]
    fn the_shared_stretch_is_the_overlap_on_this_edge() {
        let local = desk(&[rect(0, 0, 2560, 1440)]);
        let peer = desk(&[rect(0, 0, 1920, 1080)]);
        assert_eq!(
            shared_stretch(&local, &peer, Position::Right, 200.0),
            (200.0, 1280.0)
        );
        assert_eq!(
            shared_stretch(&local, &peer, Position::Right, -500.0),
            (0.0, 580.0)
        );
        assert_eq!(
            shared_stretch(&local, &peer, Position::Bottom, 1000.0),
            (1000.0, 2560.0)
        );
    }

    #[test]
    fn placements_put_the_peer_beside_the_edge() {
        let local = desk(&[rect(0, 0, 2560, 1440)]);
        let peer = desk(&[rect(0, 0, 1920, 1080)]);
        assert_eq!(place(&local, &peer, Position::Right, 10.0), (2560.0, 10.0));
        assert_eq!(place(&local, &peer, Position::Left, 10.0), (-1920.0, 10.0));
        assert_eq!(place(&local, &peer, Position::Bottom, 10.0), (10.0, 1440.0));
        assert_eq!(place(&local, &peer, Position::Top, 10.0), (10.0, -1080.0));
    }

    #[test]
    fn the_drawing_fits_both_desks_wherever_the_peer_is() {
        let local = desk(&[rect(0, 0, 2560, 1440)]);
        let peer = desk(&[rect(0, 0, 1920, 1080)]);
        let (pad, w, h) = (
            f64::from(CANVAS_PAD),
            f64::from(CANVAS_W),
            f64::from(CANVAS_H),
        );
        for side in [
            Position::Left,
            Position::Right,
            Position::Top,
            Position::Bottom,
        ] {
            let at = place(&local, &peer, side, -200.0);
            let (scale, ox, oy) = viewport(&local, &peer, at);
            for (x, y, rw, rh) in [
                (0.0, 0.0, local.width, local.height),
                (at.0, at.1, peer.width, peer.height),
            ] {
                assert!(ox + x * scale >= pad - 1e-6, "{side:?}");
                assert!(oy + y * scale >= pad - 1e-6, "{side:?}");
                assert!(ox + (x + rw) * scale <= w - pad + 1e-6, "{side:?}");
                assert!(oy + (y + rh) * scale <= h - pad + 1e-6, "{side:?}");
            }
        }
    }

    #[test]
    fn the_editor_stores_what_it_shows() {
        let editor = LayoutEditor::new(
            vec![1],
            Position::Left,
            EdgeMapping::Literal { offset: -40 },
        );
        assert_eq!(editor.mapping(), EdgeMapping::Literal { offset: -40 });
        let editor = LayoutEditor::new(vec![1], Position::Left, EdgeMapping::Proportional);
        assert_eq!(editor.mapping(), EdgeMapping::Proportional);
    }
}
