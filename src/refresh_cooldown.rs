//! A pause after a click-started mail refresh, so repeated clicks on the refresh
//! button do not start one fetch after another (ROADMAP, "Mail list feedback").
//! While a refresh runs the button already ignores clicks; this covers the
//! seconds right after it ends.

use std::cell::Cell;
use std::time::{Duration, Instant};

/// How long clicks are ignored after a refresh ended.
pub(crate) const PAUSE: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(crate) struct Cooldown {
    last_end: Cell<Option<Instant>>,
}

impl Cooldown {
    /// Call when a click-started refresh has ended.
    pub(crate) fn finished(&self) {
        self.last_end.set(Some(Instant::now()));
    }

    /// True while clicks should be ignored.
    pub(crate) fn active(&self) -> bool {
        self.active_at(Instant::now())
    }

    fn active_at(&self, now: Instant) -> bool {
        self.last_end
            .get()
            .is_some_and(|end| now.saturating_duration_since(end) < PAUSE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks_are_ignored_only_for_a_few_seconds_after_a_refresh_ended() {
        let cooldown = Cooldown::default();
        let start = Instant::now();
        assert!(!cooldown.active_at(start), "no refresh yet: a click is welcome");
        cooldown.finished();
        let end = cooldown.last_end.get().unwrap();
        assert!(cooldown.active_at(end));
        assert!(cooldown.active_at(end + PAUSE - Duration::from_millis(1)));
        assert!(!cooldown.active_at(end + PAUSE));
        // A clock that appears to go backwards does not lock the button.
        assert!(cooldown.active_at(end.checked_sub(Duration::from_secs(1)).unwrap_or(end)));
    }
}
