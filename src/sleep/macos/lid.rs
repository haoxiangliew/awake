//! The lid, which macOS calls the clamshell. With sleep disabled, a closed lid can leave the
//! built-in display lit, so awake turns the display off itself, unless an external display is in
//! use.

use std::time::{Duration, Instant};

use crate::system::display::{DisplayError, external_while_closed, has_external_display};
use crate::system::{Platform, lid, pmset};

/// How often to look for an external display while the lid stays closed, because
/// [`has_external_display`] is slow.
const DISPLAYS_INTERVAL: Duration = Duration::from_secs(30);

/// What [`Lid::watch`] last saw. It reads the lid each time, but looks for an external display
/// only every [`DISPLAYS_INTERVAL`], so `External` and `Off` can be that old.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seen {
    Open,
    /// Closed, with an external display in use at this time.
    External(Instant),
    /// Closed, with no external display in use at this time. awake has turned the display off,
    /// and leaves it alone after that, so a screen sharing session can wake it.
    Off(Instant),
}

/// When [`Lid::watch`] looks for an external display while the lid stays closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Look {
    /// Every [`DISPLAYS_INTERVAL`].
    WhenDue,
    Now,
}

#[derive(Debug)]
pub(crate) struct Lid {
    seen: Seen,
}

impl Lid {
    /// For a Mac with a lid. Looks for an external display once, so a Mac where awake can't do
    /// that fails before awake disables sleep.
    pub(crate) fn new() -> Result<Self, DisplayError> {
        has_external_display()?;
        Ok(Self { seen: Seen::Open })
    }

    /// Turns the display off once each time the lid closes or the external display goes away.
    /// Returns whether it did.
    pub(crate) fn watch(&mut self, look: Look) -> Result<bool, DisplayError> {
        let closed = lid::is_closed(Platform::MacOs)?;
        let now = Instant::now();
        if !self.should_look(closed, look, now) {
            return Ok(false);
        }
        let Some(external) = external_while_closed()? else {
            self.seen = Seen::Open;
            return Ok(false);
        };
        if !self.should_turn_off(external, now) {
            return Ok(false);
        }
        pmset::run(&["displaysleepnow"])?;
        Ok(true)
    }

    pub(crate) fn seen(&self) -> Seen {
        self.seen
    }

    pub(crate) fn display_in_use(&self) -> bool {
        match self.seen {
            Seen::Open | Seen::External(_) => true,
            Seen::Off(_) => false,
        }
    }

    /// Records whether the lid is `closed`, and returns whether to look for an external display
    /// now.
    fn should_look(&mut self, closed: bool, look: Look, now: Instant) -> bool {
        if !closed {
            self.seen = Seen::Open;
            return false;
        }
        match (self.seen, look) {
            (Seen::Open, _) | (Seen::External(_) | Seen::Off(_), Look::Now) => true,
            (Seen::External(at) | Seen::Off(at), Look::WhenDue) => {
                now.saturating_duration_since(at) >= DISPLAYS_INTERVAL
            }
        }
    }

    /// Records whether an `external` display is in use while the lid is closed, and returns
    /// whether to turn the display off now.
    fn should_turn_off(&mut self, external: bool, now: Instant) -> bool {
        if external {
            self.seen = Seen::External(now);
            return false;
        }
        let was_off = matches!(self.seen, Seen::Off(_));
        self.seen = Seen::Off(now);
        !was_off
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_for_an_external_display_only_when_needed() {
        let start = Instant::now();
        let later = |seconds| start + Duration::from_secs(seconds);
        let due = Look::WhenDue;
        let mut lid = Lid { seen: Seen::Open };
        assert!(!lid.should_look(false, due, start));
        assert!(!lid.should_look(false, Look::Now, start));
        assert!(lid.should_look(true, due, start));

        // While the lid stays closed, awake looks again later, in case a display comes or goes.
        for seen in [Seen::External(start), Seen::Off(start)] {
            lid.seen = seen;
            assert!(!lid.should_look(true, due, later(29)));
            assert!(lid.should_look(true, Look::Now, later(29)));
            assert!(lid.should_look(true, due, later(30)));
        }

        assert!(!lid.should_look(false, due, later(31)));
        assert_eq!(lid.seen, Seen::Open);
        assert!(lid.should_look(true, due, later(32)));
    }

    #[test]
    fn turns_the_display_off_once_until_a_display_comes_and_goes() {
        let now = Instant::now();
        let mut lid = Lid { seen: Seen::Open };
        assert!(lid.display_in_use());
        assert!(lid.should_turn_off(false, now));
        assert_eq!(lid.seen(), Seen::Off(now));
        assert!(!lid.display_in_use());
        // It is off already, so awake leaves it alone.
        assert!(!lid.should_turn_off(false, now));
        assert!(!lid.should_turn_off(true, now));
        assert_eq!(lid.seen(), Seen::External(now));
        assert!(lid.display_in_use());
        // The external display went away with the lid still closed.
        assert!(lid.should_turn_off(false, now));
        assert_eq!(lid.seen(), Seen::Off(now));
        // The lid opened.
        assert!(!lid.should_look(false, Look::WhenDue, now));
        assert_eq!(lid.seen(), Seen::Open);
    }
}
