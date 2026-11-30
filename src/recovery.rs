//! Automatic restarts of an input backend (capture or emulation) that
//! stopped on its own.
//!
//! OS sessions die under the service: a suspend or a screen lock invalidates
//! the GNOME portal sessions, Windows can drop low-level hooks, an X server
//! can go away. A backend that stops is started again after a growing delay;
//! a run of quick failures gives up and waits for the user, so a broken
//! backend can never loop (or pop a permission dialog over and over). A
//! session that ran for a while resets the count.

use std::time::Duration;

#[derive(Debug, Default)]
pub(crate) struct Recovery {
    /// automatic attempts since the last healthy session
    pub(crate) attempts: usize,
}

impl Recovery {
    pub(crate) const DELAYS: [Duration; 5] = [
        Duration::from_secs(2),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(30),
        Duration::from_secs(60),
    ];
    /// A session that lasted this long was healthy: its failure starts over.
    pub(crate) const HEALTHY: Duration = Duration::from_secs(60);

    /// The delay before the next attempt after a session that ran for
    /// `ran`, or `None` when the automatic attempts ran out.
    pub(crate) fn after_failure(&mut self, ran: Duration) -> Option<Duration> {
        if ran >= Self::HEALTHY {
            self.attempts = 0;
        }
        let delay = Self::DELAYS.get(self.attempts).copied()?;
        self.attempts += 1;
        Some(delay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_gives_up_and_starts_over_after_a_healthy_session() {
        let mut recovery = Recovery::default();
        let quick = Duration::from_secs(1);
        let delays: Vec<_> = (0..5).map(|_| recovery.after_failure(quick)).collect();
        assert_eq!(
            delays,
            Recovery::DELAYS
                .iter()
                .copied()
                .map(Some)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            recovery.after_failure(quick),
            None,
            "a broken backend must not loop"
        );
        // A session that worked for a while (a whole lunch break) starts over.
        assert_eq!(
            recovery.after_failure(Duration::from_secs(3600)),
            Some(Recovery::DELAYS[0])
        );
    }
}
