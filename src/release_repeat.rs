//! Repeats of key and button releases sent to the peer.
//!
//! A release that never arrives leaves the key or button down over there: it
//! repeats, or the drag it ends goes on and holds the pointer on that screen.
//! Each release is sent twice at once, but a burst of loss (Wi-Fi) takes both
//! datagrams, so it is sent again a little later, a few times. The receiver
//! drops the copies it does not need.

use std::time::{Duration, Instant};

use input_event::{Event, KeyboardEvent, PointerEvent};

/// When a release is sent again, counted from the first time. Later than the
/// usual burst, and the last one still before a person notices the key.
const REPEAT_AFTER: [Duration; 3] = [
    Duration::from_millis(25),
    Duration::from_millis(80),
    Duration::from_millis(200),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Key(u32),
    Button(u32),
}

/// The key or button of `event`, and whether it goes down.
fn input(event: &Event) -> Option<(Input, bool)> {
    match event {
        Event::Keyboard(KeyboardEvent::Key { key, state, .. }) => {
            Some((Input::Key(*key), *state != 0))
        }
        Event::Pointer(PointerEvent::Button { button, state, .. }) => {
            Some((Input::Button(*button), *state != 0))
        }
        _ => None,
    }
}

struct Pending {
    input: Input,
    event: Event,
    released: Instant,
    sent: usize,
}

impl Pending {
    fn due(&self) -> Instant {
        self.released + REPEAT_AFTER[self.sent]
    }
}

#[derive(Default)]
pub(crate) struct ReleaseRepeats {
    pending: Vec<Pending>,
}

impl ReleaseRepeats {
    /// An event is about to be sent to the peer. A release gets its repeats;
    /// a press ends those of the same key, which would let it go again.
    pub(crate) fn note(&mut self, event: &Event, now: Instant) {
        let Some((input, down)) = input(event) else {
            return;
        };
        self.pending.retain(|pending| pending.input != input);
        if !down {
            self.pending.push(Pending {
                input,
                event: *event,
                released: now,
                sent: 0,
            });
        }
    }

    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.pending.iter().map(Pending::due).min()
    }

    /// The releases to send again now.
    pub(crate) fn take_due(&mut self, now: Instant) -> Vec<Event> {
        let mut due = Vec::new();
        self.pending.retain_mut(|pending| {
            if pending.due() > now {
                return true;
            }
            due.push(pending.event);
            // after a stall the copies that piled up are worth one
            while pending.sent < REPEAT_AFTER.len() && pending.due() <= now {
                pending.sent += 1;
            }
            pending.sent < REPEAT_AFTER.len()
        });
        due
    }

    /// The peer is left (it lets go of everything) or another one entered.
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(key: u32, state: u8) -> Event {
        Event::Keyboard(KeyboardEvent::Key {
            time: 0,
            key,
            state,
        })
    }

    fn button(button: u32, state: u32) -> Event {
        Event::Pointer(PointerEvent::Button {
            time: 0,
            button,
            state,
        })
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_release_is_repeated_after_the_burst_and_then_forgotten() {
        let start = Instant::now();
        let mut repeats = ReleaseRepeats::default();
        repeats.note(&button(1, 0), start);
        assert!(repeats.take_due(start + ms(24)).is_empty());
        for at in [25, 80, 200] {
            assert_eq!(repeats.next_due(), Some(start + ms(at)));
            assert_eq!(repeats.take_due(start + ms(at)), [button(1, 0)]);
        }
        assert_eq!(repeats.next_due(), None);
    }

    /// The second click of a double click, a letter typed twice: a late
    /// release of the first press must not end the second one.
    #[test]
    fn pressing_again_ends_the_repeats_of_that_key_only() {
        let start = Instant::now();
        let mut repeats = ReleaseRepeats::default();
        repeats.note(&button(30, 0), start);
        repeats.note(&key(30, 0), start);
        repeats.note(&key(30, 1), start + ms(10));
        assert_eq!(repeats.take_due(start + ms(30)), [button(30, 0)]);
    }

    #[test]
    fn a_stall_sends_one_copy_and_leaving_ends_them() {
        let start = Instant::now();
        let mut repeats = ReleaseRepeats::default();
        repeats.note(&key(1, 0), start);
        assert_eq!(repeats.take_due(start + ms(100)).len(), 1);
        assert_eq!(repeats.next_due(), Some(start + ms(200)));
        repeats.clear();
        assert_eq!(repeats.next_due(), None);
    }
}
