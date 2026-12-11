use async_trait::async_trait;
use std::ptr;
use x11::{
    xlib::{self, XCloseDisplay},
    xtest,
};

use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
};

use crate::error::EmulationError;

use super::{Emulation, EmulationHandle, PointerEdge, error::X11EmulationCreationError};

/// X11 core-protocol keycodes are evdev keycodes shifted by 8.
const X11_KEYCODE_OFFSET: u32 = 8;

/// Upper bound of X scroll clicks synthesized for a single discrete event. A
/// hostile/buggy peer could send an enormous value; without the cap that would
/// turn into millions of XTest requests and stall the event loop.
const MAX_SCROLL_CLICKS_PER_EVENT: u32 = 10;

/// Translate a Linux evdev keycode into an X11 core-protocol keycode.
///
/// Returns `None` when the keycode falls outside the range the X server
/// accepts. Passing it anyway makes the server return a BadValue error, and
/// Xlib's default error handler terminates the process — a remote peer pressing
/// e.g. KEY_MICMUTE (evdev 248 -> X keycode 256) used to kill the receiver.
fn x11_keycode(linux_key: u32, min_keycode: u32, max_keycode: u32) -> Option<u8> {
    let keycode = linux_key.checked_add(X11_KEYCODE_OFFSET)?;
    if keycode < min_keycode || keycode > max_keycode || keycode > u32::from(u8::MAX) {
        return None;
    }
    Some(keycode as u8)
}

/// Number of wheel clicks that a 120-unit discrete scroll event represents.
fn scroll_clicks(value: i32) -> u32 {
    if value == 0 {
        return 0;
    }
    (value.unsigned_abs() / 120).clamp(1, MAX_SCROLL_CLICKS_PER_EVENT)
}

pub(crate) struct X11Emulation {
    display: *mut xlib::Display,
    /// Fractional part of the last motion, so slow movements are not lost to
    /// the integer-only XTest delta.
    subpixel: super::subpixel::SubPixel,
    /// Keycode range accepted by the X server (see ::ref x11_keycode).
    min_keycode: u32,
    max_keycode: u32,
    /// edge the peer driving this screen entered through
    remote_edge: Option<PointerEdge>,
    /// service notifier for the return hand-off (the remote pointer pushed
    /// past the entry edge); X11 only clamps the pointer and tells nobody
    edge_return: Option<crate::EdgeReturnNotifier>,
    edge_return_latch: super::absolute::EdgeReturnLatch,
    /// a drag holds at the edge: no return hand-off (see
    /// [`crate::Emulation::hold_edge_return`])
    edge_return_held: bool,
}

unsafe impl Send for X11Emulation {}

impl X11Emulation {
    pub(crate) fn new() -> Result<Self, X11EmulationCreationError> {
        let display = unsafe {
            match xlib::XOpenDisplay(ptr::null()) {
                d if std::ptr::eq(d, ptr::null_mut::<xlib::Display>()) => {
                    Err(X11EmulationCreationError::OpenDisplay)
                }
                display => Ok(display),
            }
        }?;

        // XTest is optional in the X server. Without this check the backend
        // would be selected and then silently do nothing (or, for extension
        // requests, hit Xlib's default error handler).
        let mut event_base = 0;
        let mut error_base = 0;
        let mut major = 0;
        let mut minor = 0;
        let available = unsafe {
            xtest::XTestQueryExtension(
                display,
                &mut event_base,
                &mut error_base,
                &mut major,
                &mut minor,
            )
        };
        if available == 0 {
            unsafe { XCloseDisplay(display) };
            return Err(X11EmulationCreationError::XTestNotAvailable);
        }

        let mut min_keycode = 0;
        let mut max_keycode = 0;
        let queried =
            unsafe { xlib::XDisplayKeycodes(display, &mut min_keycode, &mut max_keycode) };
        let (min_keycode, max_keycode) =
            if queried == 0 || min_keycode < 0 || max_keycode < min_keycode {
                log::warn!("could not query the X11 keycode range; assuming 8..=255");
                (8, 255)
            } else {
                (min_keycode as u32, max_keycode as u32)
            };

        Ok(Self {
            display,
            subpixel: Default::default(),
            min_keycode,
            max_keycode,
            remote_edge: None,
            edge_return: None,
            edge_return_latch: Default::default(),
            edge_return_held: false,
        })
    }

    /// Pointer position on the root window and the root window's size.
    fn pointer_and_screen(&self) -> Option<((i32, i32), (i32, i32))> {
        let (mut root_return, mut child_return) = (0, 0);
        let (mut root_x, mut root_y, mut win_x, mut win_y) = (0, 0, 0, 0);
        let mut mask = 0;
        let screen = unsafe { xlib::XDefaultScreen(self.display) };
        let found = unsafe {
            xlib::XQueryPointer(
                self.display,
                xlib::XDefaultRootWindow(self.display),
                &mut root_return,
                &mut child_return,
                &mut root_x,
                &mut root_y,
                &mut win_x,
                &mut win_y,
                &mut mask,
            )
        };
        if found == 0 {
            return None;
        }
        let size = unsafe {
            (
                xlib::XDisplayWidth(self.display, screen),
                xlib::XDisplayHeight(self.display, screen),
            )
        };
        Some(((root_x, root_y), size))
    }

    /// A peer drives this screen and its motion pushes past the edge it came
    /// in through: report the return hand-off with where along that edge.
    fn check_edge_return(&mut self, dx: i32, dy: i32) {
        let Some(entry) = self.remote_edge else {
            return;
        };
        if self.edge_return_held {
            // a drag rests at the edge (see `hold_edge_return`)
            return;
        }
        let Some((pointer, size)) = self.pointer_and_screen() else {
            return;
        };
        match pushed_past(entry, pointer, (dx, dy), size) {
            Some(along) => {
                let Some(notifier) = &self.edge_return else {
                    return;
                };
                if self
                    .edge_return_latch
                    .request(entry, std::time::Instant::now())
                    .is_some()
                {
                    let _ = notifier.send((entry, Some(along)));
                }
            }
            None => self.edge_return_latch.clear(),
        }
    }

    fn relative_motion(&self, dx: i32, dy: i32) {
        unsafe {
            xtest::XTestFakeRelativeMotionEvent(self.display, dx, dy, 0, 0);
        }
    }

    /// Map a normalised crossing coordinate (0.0 = top/left, 1.0 =
    /// bottom/right) to the exact pixel of `edge` on a `width` x `height`
    /// screen.
    fn entry_point(edge: PointerEdge, along: f32, width: i32, height: i32) -> Option<(i32, i32)> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let along = f64::from(along.clamp(0.0, 1.0));
        let x = ((along * f64::from(width - 1)).round() as i32).clamp(0, width - 1);
        let y = ((along * f64::from(height - 1)).round() as i32).clamp(0, height - 1);
        Some(match edge {
            PointerEdge::Left => (0, y),
            PointerEdge::Right => (width - 1, y),
            PointerEdge::Top => (x, 0),
            PointerEdge::Bottom => (x, height - 1),
        })
    }

    /// Warp the X11 pointer to the exact entry pixel (the relative XTest
    /// stream then continues from there).
    fn warp_to(&self, (x, y): (i32, i32)) {
        unsafe {
            let root = xlib::XDefaultRootWindow(self.display);
            xlib::XWarpPointer(self.display, 0, root, 0, 0, 0, 0, x, y);
            xlib::XFlush(self.display);
        }
    }

    fn emulate_mouse_button(&self, button: u32, state: u32) {
        let x11_button = match button {
            BTN_RIGHT => 3,
            BTN_MIDDLE => 2,
            BTN_BACK => 8,
            BTN_FORWARD => 9,
            BTN_LEFT => 1,
            // Unknown button: never fall back to the left button — pressing
            // left when the peer pressed a side button can start a drag.
            _ => return,
        };
        let pressed = i32::from(state != 0);
        unsafe {
            xtest::XTestFakeButtonEvent(self.display, x11_button, pressed, 0);
        }
    }

    const SCROLL_UP: u32 = 4;
    const SCROLL_DOWN: u32 = 5;
    const SCROLL_LEFT: u32 = 6;
    const SCROLL_RIGHT: u32 = 7;

    fn scroll_button(axis: u8, value: f64) -> Option<u32> {
        match axis {
            0 => Some(if value < 0.0 {
                Self::SCROLL_UP
            } else {
                Self::SCROLL_DOWN
            }),
            1 => Some(if value < 0.0 {
                Self::SCROLL_LEFT
            } else {
                Self::SCROLL_RIGHT
            }),
            _ => None,
        }
    }

    fn click_scroll_button(&self, direction: u32) {
        unsafe {
            xtest::XTestFakeButtonEvent(self.display, direction, 1, 0);
            xtest::XTestFakeButtonEvent(self.display, direction, 0, 0);
        }
    }

    fn emulate_scroll(&self, axis: u8, value: f64) {
        // A zero-value axis event (frame boundary) must not click a wheel
        // button: some touchpads send them.
        if !value.is_finite() || value == 0.0 {
            return;
        }
        if let Some(direction) = Self::scroll_button(axis, value) {
            self.click_scroll_button(direction);
        }
    }

    fn emulate_scroll_discrete(&self, axis: u8, value: i32) {
        // Sign doubles as the fractional value for the direction lookup.
        let Some(direction) = Self::scroll_button(axis, f64::from(value)) else {
            return;
        };
        for _ in 0..scroll_clicks(value) {
            self.click_scroll_button(direction);
        }
    }

    fn emulate_key(&self, key: u32, state: u8) {
        let Some(keycode) = x11_keycode(key, self.min_keycode, self.max_keycode) else {
            warn_unsupported_keycode(key);
            return;
        };
        let pressed = i32::from(state != 0);
        unsafe {
            xtest::XTestFakeKeyEvent(self.display, u32::from(keycode), pressed, 0);
        }
    }
}

/// Warn once about keycodes the X server cannot represent. Holding such a key
/// (e.g. mic mute) would otherwise log on every repeat event.
fn warn_unsupported_keycode(key: u32) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        log::warn!(
            "X11 cannot emulate Linux keycode {key} (out of the server's keycode \
             range); further warnings suppressed"
        );
    }
}

impl Drop for X11Emulation {
    fn drop(&mut self) {
        unsafe {
            XCloseDisplay(self.display);
        }
    }
}

#[async_trait]
impl Emulation for X11Emulation {
    fn set_edge_return_notifier(&mut self, notifier: crate::EdgeReturnNotifier) {
        self.edge_return = Some(notifier);
    }

    fn hold_edge_return(&mut self, hold: bool) {
        self.edge_return_held = hold;
    }

    async fn end_remote_control(&mut self) {
        self.remote_edge = None;
        self.edge_return_latch.clear();
    }

    async fn begin_remote_control(
        &mut self,
        edge: PointerEdge,
        along: Option<f32>,
        _source_guarded: bool,
    ) {
        self.remote_edge = Some(edge);
        self.edge_return_latch.clear();
        let Some(along) = along else {
            return;
        };
        let screen = unsafe { xlib::XDefaultScreen(self.display) };
        let width = unsafe { xlib::XDisplayWidth(self.display, screen) };
        let height = unsafe { xlib::XDisplayHeight(self.display, screen) };
        if let Some((x, y)) = Self::entry_point(edge, along, width, height) {
            self.warp_to((x, y));
            log::info!("absolute pointer armed at ({x},{y}) on the {edge:?} entry edge");
        }
    }

    async fn consume(&mut self, event: Event, _: EmulationHandle) -> Result<(), EmulationError> {
        match event {
            Event::Pointer(pointer_event) => match pointer_event {
                PointerEvent::Motion { time: _, dx, dy } => {
                    let (move_x, move_y) = self.subpixel.consume(dx, dy);
                    if move_x != 0 || move_y != 0 {
                        self.check_edge_return(move_x, move_y);
                        self.relative_motion(move_x, move_y);
                    }
                }
                PointerEvent::Button {
                    time: _,
                    button,
                    state,
                } => {
                    self.emulate_mouse_button(button, state);
                }
                PointerEvent::Axis {
                    time: _,
                    axis,
                    value,
                } => {
                    self.emulate_scroll(axis, value);
                }
                PointerEvent::AxisDiscrete120 { axis, value } => {
                    self.emulate_scroll_discrete(axis, value);
                }
            },
            Event::Keyboard(KeyboardEvent::Key {
                time: _,
                key,
                state,
            }) => {
                self.emulate_key(key, state);
            }
            _ => {}
        }
        unsafe {
            xlib::XFlush(self.display);
        }
        // FIXME
        Ok(())
    }

    async fn create(&mut self, _: EmulationHandle) {
        // for our purposes it does not matter what client sent the event
    }

    async fn destroy(&mut self, _: EmulationHandle) {
        // for our purposes it does not matter what client sent the event
    }

    async fn terminate(&mut self) {
        /* nothing to do */
    }
}

/// Where along `edge` (0.0 = top/left) the pointer at `pointer` leaves a
/// `size` screen if it moves by `delta`, when that motion pushes out through
/// `edge`; `None` while it stays inside.
fn pushed_past(
    edge: PointerEdge,
    pointer: (i32, i32),
    delta: (i32, i32),
    size: (i32, i32),
) -> Option<f32> {
    let (x, y) = (pointer.0 + delta.0, pointer.1 + delta.1);
    let (width, height) = size;
    if width <= 1 || height <= 1 {
        return None;
    }
    let along = |value: i32, extent: i32| {
        (f64::from(value.clamp(0, extent - 1)) / f64::from(extent - 1)) as f32
    };
    match edge {
        PointerEdge::Left if x < 0 => Some(along(y, height)),
        PointerEdge::Right if x > width - 1 => Some(along(y, height)),
        PointerEdge::Top if y < 0 => Some(along(x, width)),
        PointerEdge::Bottom if y > height - 1 => Some(along(x, width)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The return hand-off: only a push out through the entry edge counts,
    /// and it carries where along that edge the pointer left.
    #[test]
    fn a_push_out_through_the_entry_edge_is_the_return() {
        let size = (1920, 1080);
        assert_eq!(
            pushed_past(PointerEdge::Left, (0, 540), (-3, 0), size),
            Some(540.0 / 1079.0)
        );
        assert_eq!(
            pushed_past(PointerEdge::Left, (2, 540), (-1, 0), size),
            None,
            "still inside"
        );
        assert_eq!(
            pushed_past(PointerEdge::Left, (0, 540), (4, 0), size),
            None,
            "moving in"
        );
        assert_eq!(
            pushed_past(PointerEdge::Right, (1919, 0), (2, 0), size),
            Some(0.0)
        );
        assert_eq!(
            pushed_past(PointerEdge::Top, (1919, 0), (0, -1), size),
            Some(1.0)
        );
        assert_eq!(
            pushed_past(PointerEdge::Bottom, (960, 1079), (0, 1), size),
            Some(960.0 / 1919.0)
        );
        // another edge is not the return: the cursor is just clamped there
        assert_eq!(
            pushed_past(PointerEdge::Left, (1919, 540), (5, 0), size),
            None
        );
        assert_eq!(
            pushed_past(PointerEdge::Left, (0, 0), (-1, 0), (0, 0)),
            None
        );
    }

    #[test]
    fn keycodes_are_shifted_by_eight() {
        // evdev 30 = KEY_A, X11 keycode 38.
        assert_eq!(x11_keycode(30, 8, 255), Some(38));
        assert_eq!(x11_keycode(1, 8, 255), Some(9));
        assert_eq!(x11_keycode(8, 8, 255), Some(16));
    }

    /// Regression: evdev 248 (KEY_MICMUTE) maps to X11 keycode 256, which is
    /// above the server maximum. Sending it makes the X server raise BadValue
    /// and Xlib's default error handler kills the process.
    #[test]
    fn keycodes_outside_the_server_range_are_rejected() {
        assert_eq!(x11_keycode(248, 8, 255), None);
        assert_eq!(x11_keycode(0, 8, 255), Some(8));
        assert_eq!(x11_keycode(255, 8, 255), None, "256 is out of range");
        // A server with an unusual minimum must still be respected.
        assert_eq!(x11_keycode(1, 10, 255), None);
    }

    #[test]
    fn discrete_scroll_is_multi_tick_and_capped() {
        assert_eq!(scroll_clicks(0), 0);
        assert_eq!(scroll_clicks(120), 1);
        assert_eq!(scroll_clicks(60), 1);
        assert_eq!(scroll_clicks(240), 2);
        assert_eq!(scroll_clicks(-480), 4);
        assert_eq!(
            scroll_clicks(i32::MAX),
            MAX_SCROLL_CLICKS_PER_EVENT,
            "a hostile value must not trigger millions of XTest requests"
        );
    }

    #[test]
    fn only_vertical_and_horizontal_axes_scroll() {
        assert_eq!(
            X11Emulation::scroll_button(0, -1.0),
            Some(X11Emulation::SCROLL_UP)
        );
        assert_eq!(
            X11Emulation::scroll_button(0, 1.0),
            Some(X11Emulation::SCROLL_DOWN)
        );
        assert_eq!(
            X11Emulation::scroll_button(1, -1.0),
            Some(X11Emulation::SCROLL_LEFT)
        );
        assert_eq!(
            X11Emulation::scroll_button(1, 1.0),
            Some(X11Emulation::SCROLL_RIGHT)
        );
        assert_eq!(X11Emulation::scroll_button(2, 1.0), None);
        assert_eq!(X11Emulation::scroll_button(255, -1.0), None);
    }

    #[test]
    fn entry_point_maps_each_edge() {
        assert_eq!(
            X11Emulation::entry_point(PointerEdge::Left, 0.5, 1920, 1080),
            Some((0, 540))
        );
        assert_eq!(
            X11Emulation::entry_point(PointerEdge::Right, 0.5, 1920, 1080),
            Some((1919, 540))
        );
        assert_eq!(
            X11Emulation::entry_point(PointerEdge::Top, 0.5, 1920, 1080),
            Some((960, 0))
        );
        assert_eq!(
            X11Emulation::entry_point(PointerEdge::Bottom, 1.0, 1920, 1080),
            Some((1919, 1079))
        );
        assert_eq!(
            X11Emulation::entry_point(PointerEdge::Left, 0.5, 0, 1080),
            None
        );
    }
}
