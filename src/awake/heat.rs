//! Which heat stops awake. Heat counts only while no display is in use.

use std::cell::Cell;
use std::fmt;
use std::time::{Duration, Instant};

use super::{Error, Spell, Stop};
use crate::power::Heat;
use crate::sleep::macos::Seen;

/// How long the computer must stay cooler before it no longer counts as too hot for `--hot`. A
/// computer that is slowed down hovers around its limit, so a single cooler reading isn't a break.
const COOL_LIMIT: Duration = Duration::from_mins(1);

#[derive(Debug)]
pub(super) struct HotSpell {
    limit: Duration,
    /// Runs from the first hot reading until the computer has been cooler for [`COOL_LIMIT`].
    hot: Spell,
    cool: Spell,
}

impl HotSpell {
    pub(super) fn new(limit: Duration) -> Self {
        Self {
            limit,
            hot: Spell::default(),
            cool: Spell::default(),
        }
    }

    fn is_hot(&self) -> bool {
        self.hot.is_running()
    }

    /// How long the computer has been too hot, up to the cooler readings since. `None` unless it
    /// is too hot.
    fn hot_for(&self, now: Instant) -> Option<Duration> {
        self.hot.lasted(self.cool.since.get().unwrap_or(now))
    }

    /// Whether a hot reading at `now` would stop awake.
    fn is_due(&self, now: Instant) -> bool {
        self.hot
            .lasted(now)
            .is_some_and(|lasted| lasted >= self.limit)
    }

    fn update(&self, hot: bool, now: Instant) -> Option<Stop> {
        if hot {
            self.cool.end();
            return (self.hot.run(now) >= self.limit).then_some(Stop::Hot(self.limit));
        }
        if self.hot.is_running() && self.cool.run(now) >= COOL_LIMIT {
            self.end();
        }
        None
    }

    fn end(&self) {
        self.hot.end();
        self.cool.end();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Hot,
    Overheating,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Hot => "too hot",
            Self::Overheating => "overheating",
        })
    }
}

#[derive(Debug)]
pub(super) enum Checked {
    /// A display is in use, so the heat doesn't count.
    Ignored(Level),
    /// The reading was cool, and a display in use ended the `--hot` count.
    Reset,
    Counted(Option<Stop>),
}

/// The worst heat that awake has reported as ignored, so it reports each level once.
#[derive(Debug, Default)]
pub(super) struct Ignored {
    worst: Cell<Option<Level>>,
}

impl Ignored {
    /// Returns whether `level` is worse than any recorded since the last [`end`](Self::end).
    pub(super) fn record(&self, level: Level) -> bool {
        let worse = self.worst.get() < Some(level);
        if worse {
            self.worst.set(Some(level));
        }
        worse
    }

    pub(super) fn end(&self) {
        self.worst.set(None);
    }
}

/// Which heat stops awake, by the limits the system reported at the start.
#[derive(Debug)]
pub(super) enum HeatWatch {
    TooHot {
        spell: HotSpell,
        /// Whether the system also reports when the computer overheats.
        overheating: bool,
    },
    /// The system doesn't report when it slows the computer down.
    OnlyOverheating,
}

impl HeatWatch {
    /// Too hot doesn't stop the start. The count to `hot_limit` starts at the first check after
    /// it. Overheating stops the start, unless a display is in use.
    pub(super) fn at_start(
        heat: Heat,
        hot_limit: Duration,
        in_use: impl FnOnce() -> Result<bool, Error>,
    ) -> Result<Option<Self>, Error> {
        if heat.overheating == Some(true) && !in_use()? {
            return Err(Error::Overheating);
        }
        match (heat.hot, heat.overheating) {
            (None, None) => Ok(None),
            (None, Some(_)) => Ok(Some(Self::OnlyOverheating)),
            (Some(_), overheating) => Ok(Some(Self::TooHot {
                spell: HotSpell::new(hot_limit),
                overheating: overheating.is_some(),
            })),
        }
    }

    /// Carries on a `--hot` count that had run for `before` when awake was resumed.
    pub(super) fn resume(&self, before: Duration) {
        if let Self::TooHot { spell, .. } = self {
            spell.hot.resume(before);
        }
    }

    pub(super) fn is_hot(&self) -> bool {
        matches!(self, Self::TooHot { spell, .. } if spell.is_hot())
    }

    pub(super) fn hot_for(&self, now: Instant) -> Option<Duration> {
        match self {
            Self::TooHot { spell, .. } => spell.hot_for(now),
            Self::OnlyOverheating => None,
        }
    }

    /// Returns whether the `--hot` count was running.
    pub(super) fn reset(&self) -> bool {
        let was_hot = self.is_hot();
        if let Self::TooHot { spell, .. } = self {
            spell.end();
        }
        was_hot
    }

    /// A display in use starts the `--hot` count over. Calls `in_use` only when the computer is
    /// too hot or overheating, or the count runs. Fails if a limit that awake said it watches is
    /// gone.
    pub(super) fn update(
        &self,
        heat: Heat,
        in_use: impl FnOnce() -> Result<bool, Error>,
        now: Instant,
    ) -> Result<Checked, Error> {
        let level = self.level(heat)?;
        if (level.is_some() || self.is_hot()) && in_use()? {
            // Overheating comes before the other limits only when it stops awake.
            self.check_limits(heat)?;
            self.reset();
            return Ok(level.map_or(Checked::Reset, Checked::Ignored));
        }
        Ok(Checked::Counted(match (level, self) {
            (Some(Level::Overheating), _) => Some(Stop::Overheating),
            (level, Self::TooHot { spell, .. }) => spell.update(level.is_some(), now),
            (Some(Level::Hot) | None, Self::OnlyOverheating) => None,
        }))
    }

    /// Like [`update`](Self::update), with what the lid watch last saw. That may be old for an
    /// external display. So this calls `in_use` before an old answer makes awake ignore
    /// overheating, start the `--hot` count, or stop.
    pub(super) fn update_seen(
        &self,
        heat: Heat,
        seen: Seen,
        in_use: impl FnOnce() -> Result<bool, Error>,
        now: Instant,
    ) -> Result<Checked, Error> {
        let external = match seen {
            // The lid watch read the lid just now.
            Seen::Open => return self.update(heat, || Ok(true), now),
            Seen::External(_) => true,
            Seen::Off(_) => false,
        };
        let stops = match self {
            Self::TooHot { spell, .. } => heat.hot == Some(true) && spell.is_due(now),
            Self::OnlyOverheating => false,
        };
        let decides = !external && (!self.is_hot() || stops);
        if heat.overheating == Some(true) || decides {
            self.update(heat, in_use, now)
        } else {
            self.update(heat, || Ok(external), now)
        }
    }

    /// `None` if the computer is neither too hot nor overheating. Overheating comes first, so it
    /// counts even if the too-hot limit is gone.
    fn level(&self, heat: Heat) -> Result<Option<Level>, Error> {
        if heat.overheating == Some(true) {
            return Ok(Some(Level::Overheating));
        }
        self.check_limits(heat)?;
        Ok(match self {
            Self::TooHot { .. } => (heat.hot == Some(true)).then_some(Level::Hot),
            Self::OnlyOverheating => None,
        })
    }

    fn check_limits(&self, heat: Heat) -> Result<(), Error> {
        let (hot, overheating) = match self {
            Self::TooHot { overheating, .. } => (true, *overheating),
            Self::OnlyOverheating => (false, true),
        };
        if (hot && heat.hot.is_none()) || (overheating && heat.overheating.is_none()) {
            return Err(Error::HeatLost);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(super) enum HeatPlan {
    Watched(HeatWatch),
    /// `--ignore-heat`.
    Ignored,
    /// A display always counts as in use without a lid, so awake doesn't read the heat.
    NoLid,
    NoLimits,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power::heat_of;
    use crate::system::display::DisplayError;

    fn later(start: Instant, seconds: u64) -> anyhow::Result<Instant> {
        start
            .checked_add(Duration::from_secs(seconds))
            .ok_or_else(|| anyhow::anyhow!("{seconds} seconds overflow"))
    }

    #[test]
    fn a_spell_counts_hot_time_up_to_the_cooler_readings() -> anyhow::Result<()> {
        let spell = HotSpell::new(Duration::from_mins(5));
        let start = Instant::now();
        let at = |seconds| later(start, seconds);
        assert_eq!(spell.hot_for(at(0)?), None);
        spell.update(true, at(30)?);
        assert_eq!(spell.hot_for(at(90)?), Some(Duration::from_mins(1)));
        spell.update(false, at(120)?);
        assert_eq!(spell.hot_for(at(150)?), Some(Duration::from_secs(90)));
        spell.update(false, at(180)?);
        assert_eq!(spell.hot_for(at(180)?), None);
        Ok(())
    }

    #[test]
    fn a_resumed_awake_carries_on_the_hot_count() -> anyhow::Result<()> {
        let start = Instant::now();
        let resumed = || {
            let spell = HotSpell::new(Duration::from_mins(5));
            spell.hot.resume(Duration::from_mins(4));
            spell
        };

        let spell = resumed();
        assert!(spell.is_hot());
        assert_eq!(spell.hot_for(start), Some(Duration::from_mins(4)));
        assert!(spell.update(true, start).is_none());
        assert!(spell.update(true, later(start, 59)?).is_none());
        assert!(spell.is_due(later(start, 60)?));
        assert!(matches!(
            spell.update(true, later(start, 60)?),
            Some(Stop::Hot(_))
        ));

        // The computer has cooled down while awake was gone, so the count starts over.
        let spell = resumed();
        assert!(spell.update(false, start).is_none());
        assert!(spell.update(false, later(start, 59)?).is_none());
        assert!(spell.is_hot());
        assert!(spell.update(false, later(start, 60)?).is_none());
        assert!(!spell.is_hot());
        assert!(spell.update(true, later(start, 90)?).is_none());
        assert!(spell.update(true, later(start, 389)?).is_none());
        assert!(matches!(
            spell.update(true, later(start, 390)?),
            Some(Stop::Hot(_))
        ));
        Ok(())
    }

    #[test]
    fn stops_after_the_computer_stays_too_hot_for_the_limit() -> anyhow::Result<()> {
        let spell = HotSpell::new(Duration::from_mins(5));
        let start = Instant::now();
        let stop_at = |hot, seconds| -> anyhow::Result<Option<String>> {
            let now = later(start, seconds)?;
            Ok(spell.update(hot, now).map(|stop| stop.to_string()))
        };
        let reached = Some("too hot for 5m".to_owned());

        assert_eq!(stop_at(false, 0)?, None);
        assert!(!spell.is_hot());
        assert_eq!(stop_at(true, 30)?, None);
        assert!(spell.is_hot());
        // A brief cooler reading isn't a break, and doesn't stop awake.
        assert_eq!(stop_at(false, 60)?, None);
        assert!(spell.is_hot());
        assert_eq!(stop_at(true, 90)?, None);
        assert_eq!(stop_at(false, 300)?, None);
        assert_eq!(stop_at(true, 329)?, None);
        assert_eq!(stop_at(true, 330)?, reached);
        // Cooler readings for a minute restart the count.
        assert_eq!(stop_at(false, 360)?, None);
        assert_eq!(stop_at(false, 419)?, None);
        assert!(spell.is_hot());
        assert_eq!(stop_at(false, 420)?, None);
        assert!(!spell.is_hot());
        assert_eq!(stop_at(true, 450)?, None);
        assert_eq!(stop_at(true, 749)?, None);
        assert_eq!(stop_at(true, 750)?, reached);
        Ok(())
    }

    fn display(in_use: bool) -> impl FnOnce() -> Result<bool, Error> {
        move || Ok(in_use)
    }

    /// Fails, so a check that reads the display fails too.
    fn unread() -> Result<bool, Error> {
        Err(Error::InUse(DisplayError::Displays))
    }

    fn counted(checked: Checked) -> anyhow::Result<Option<Stop>> {
        match checked {
            Checked::Counted(stop) => Ok(stop),
            Checked::Ignored(level) => anyhow::bail!("ignored while {level}"),
            Checked::Reset => anyhow::bail!("reset"),
        }
    }

    fn ignored(checked: Checked) -> anyhow::Result<Level> {
        match checked {
            Checked::Ignored(level) => Ok(level),
            Checked::Counted(stop) => anyhow::bail!("counted, with {stop:?}"),
            Checked::Reset => anyhow::bail!("reset"),
        }
    }

    fn watch_from(heat: Heat) -> anyhow::Result<HeatWatch> {
        HeatWatch::at_start(heat, Duration::from_mins(5), display(false))?
            .ok_or_else(|| anyhow::anyhow!("heat doesn't stop awake at {heat:?}"))
    }

    #[test]
    fn the_limits_at_the_start_decide_which_heat_stops_awake() -> anyhow::Result<()> {
        let limit = Duration::from_mins(5);
        assert!(HeatWatch::at_start(Heat::default(), limit, unread)?.is_none());
        for hot in [false, true] {
            for reports_overheating in [false, true] {
                let heat = heat_of(Some(hot), reports_overheating.then_some(false));
                assert!(
                    matches!(
                        watch_from(heat)?,
                        HeatWatch::TooHot { overheating, .. } if overheating == reports_overheating
                    ),
                    "{heat:?}"
                );
            }
        }
        assert!(matches!(
            watch_from(heat_of(None, Some(false)))?,
            HeatWatch::OnlyOverheating
        ));
        for hot in [None, Some(true)] {
            assert!(
                matches!(
                    HeatWatch::at_start(heat_of(hot, Some(true)), limit, display(false)),
                    Err(Error::Overheating)
                ),
                "{hot:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn overheating_stops_at_once_and_a_lost_limit_fails() -> anyhow::Result<()> {
        let now = Instant::now();
        let watch = watch_from(heat_of(Some(false), Some(false)))?;
        assert!(
            counted(watch.update(heat_of(Some(false), Some(false)), display(false), now)?)?
                .is_none()
        );
        // Overheating stops awake even if the too-hot limit is gone.
        for overheating in [heat_of(Some(true), Some(true)), heat_of(None, Some(true))] {
            assert!(
                matches!(
                    counted(watch.update(overheating, display(false), now)?)?,
                    Some(Stop::Overheating)
                ),
                "{overheating:?}"
            );
        }
        // awake said it stops when too hot or overheating, so it needs both limits.
        for lost in [
            Heat::default(),
            heat_of(None, Some(false)),
            heat_of(Some(false), None),
        ] {
            assert!(
                matches!(
                    watch.update(lost, display(false), now),
                    Err(Error::HeatLost)
                ),
                "{lost:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn without_an_overheating_limit_too_hot_still_stops() -> anyhow::Result<()> {
        let now = Instant::now();
        let watch = watch_from(heat_of(Some(false), None))?;
        assert!(counted(watch.update(heat_of(Some(false), None), display(false), now)?)?.is_none());
        assert!(counted(watch.update(heat_of(Some(true), None), display(false), now)?)?.is_none());
        assert!(watch.is_hot());
        let later = now
            .checked_add(Duration::from_mins(5))
            .ok_or_else(|| anyhow::anyhow!("5 minutes overflow"))?;
        assert!(matches!(
            counted(watch.update(heat_of(Some(true), None), display(false), later)?)?,
            Some(Stop::Hot(limit)) if limit == Duration::from_mins(5)
        ));
        // An overheating limit that shows up later still stops awake.
        assert!(matches!(
            counted(watch.update(heat_of(Some(false), Some(true)), display(false), now)?)?,
            Some(Stop::Overheating)
        ));
        assert!(matches!(
            watch.update(Heat::default(), display(false), now),
            Err(Error::HeatLost)
        ));
        Ok(())
    }

    #[test]
    fn with_only_an_overheating_limit_only_overheating_stops() -> anyhow::Result<()> {
        let now = Instant::now();
        let watch = watch_from(heat_of(None, Some(false)))?;
        for hot in [None, Some(false), Some(true)] {
            assert!(
                counted(watch.update(heat_of(hot, Some(false)), display(false), now)?)?.is_none(),
                "{hot:?}"
            );
            assert!(!watch.is_hot(), "{hot:?}");
        }
        assert!(matches!(
            counted(watch.update(heat_of(None, Some(true)), display(false), now)?)?,
            Some(Stop::Overheating)
        ));
        // The zone with the overheating limit is gone, even if something else reports heat.
        for lost in [Heat::default(), heat_of(Some(true), None)] {
            assert!(
                matches!(
                    watch.update(lost, display(false), now),
                    Err(Error::HeatLost)
                ),
                "{lost:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn overheating_stops_the_start_only_without_a_display_in_use() -> anyhow::Result<()> {
        let limit = Duration::from_mins(5);
        let overheating = heat_of(Some(true), Some(true));
        assert!(matches!(
            HeatWatch::at_start(overheating, limit, display(true))?,
            Some(HeatWatch::TooHot {
                overheating: true,
                ..
            })
        ));
        assert!(matches!(
            HeatWatch::at_start(heat_of(None, Some(true)), limit, display(true))?,
            Some(HeatWatch::OnlyOverheating)
        ));
        assert!(matches!(
            HeatWatch::at_start(overheating, limit, unread),
            Err(Error::InUse(_))
        ));
        // Only overheating makes awake read the display at the start.
        assert!(HeatWatch::at_start(heat_of(Some(true), Some(false)), limit, unread)?.is_some());
        Ok(())
    }

    #[test]
    fn heat_doesnt_stop_awake_while_a_display_is_in_use() -> anyhow::Result<()> {
        let watch = watch_from(heat_of(Some(false), Some(false)))?;
        let start = Instant::now();
        let at = |seconds| later(start, seconds);
        let hot = heat_of(Some(true), Some(false));
        // A cool computer stops nothing, so awake doesn't read the display.
        assert!(
            counted(watch.update(heat_of(Some(false), Some(false)), unread, at(0)?)?)?.is_none()
        );
        for (heat, level) in [
            (hot, Level::Hot),
            (heat_of(Some(true), Some(true)), Level::Overheating),
        ] {
            assert_eq!(
                ignored(watch.update(heat, display(true), at(0)?)?)?,
                level,
                "{heat:?}"
            );
            assert!(
                matches!(watch.update(heat, unread, at(0)?), Err(Error::InUse(_))),
                "{heat:?}"
            );
        }
        // Overheating stops awake even if the too-hot limit is gone, but awake doesn't ignore it
        // then.
        let lost = heat_of(None, Some(true));
        assert!(matches!(
            counted(watch.update(lost, display(false), at(0)?)?)?,
            Some(Stop::Overheating)
        ));
        assert!(matches!(
            watch.update(lost, display(true), at(0)?),
            Err(Error::HeatLost)
        ));

        assert!(counted(watch.update(hot, display(false), at(30)?)?)?.is_none());
        assert!(watch.is_hot());
        // A display in use starts the count over.
        assert_eq!(
            ignored(watch.update(hot, display(true), at(300)?)?)?,
            Level::Hot
        );
        assert!(!watch.is_hot());
        assert_eq!(watch.hot_for(at(300)?), None);
        assert!(counted(watch.update(hot, display(false), at(330)?)?)?.is_none());
        assert!(counted(watch.update(hot, display(false), at(629)?)?)?.is_none());
        assert!(matches!(
            counted(watch.update(hot, display(false), at(630)?)?)?,
            Some(Stop::Hot(_))
        ));
        // A lost limit fails even while a display is in use.
        assert!(matches!(
            watch.update(Heat::default(), display(true), at(630)?),
            Err(Error::HeatLost)
        ));
        Ok(())
    }

    #[test]
    fn a_display_in_use_during_a_cool_reading_starts_the_count_over() -> anyhow::Result<()> {
        let watch =
            HeatWatch::at_start(heat_of(Some(false), None), Duration::from_hours(1), unread)?
                .ok_or_else(|| anyhow::anyhow!("too hot doesn't stop awake"))?;
        let start = Instant::now();
        let at = |seconds| later(start, seconds);
        let (cool, hot) = (heat_of(Some(false), None), heat_of(Some(true), None));
        // Without a count, a cool reading doesn't read the display.
        assert!(counted(watch.update(cool, unread, at(0)?)?)?.is_none());
        assert!(counted(watch.update(hot, display(false), at(0)?)?)?.is_none());
        assert!(watch.is_hot());
        assert!(counted(watch.update(cool, display(false), at(3570)?)?)?.is_none());
        assert!(watch.is_hot());
        // Someone opened the lid at 59m30s, so the hour starts over.
        assert!(matches!(
            watch.update(cool, display(true), at(3570)?)?,
            Checked::Reset
        ));
        assert!(!watch.is_hot());
        // Without a count, there is nothing to reset.
        assert!(counted(watch.update(cool, unread, at(3570)?)?)?.is_none());
        assert!(counted(watch.update(hot, display(false), at(3600)?)?)?.is_none());
        assert!(counted(watch.update(hot, display(false), at(7199)?)?)?.is_none());
        assert!(matches!(
            counted(watch.update(hot, display(false), at(7200)?)?)?,
            Some(Stop::Hot(_))
        ));
        // The lid watch saw the lid open just now.
        assert!(matches!(
            watch.update_seen(cool, Seen::Open, unread, at(7230)?)?,
            Checked::Reset
        ));
        assert!(!watch.is_hot());
        Ok(())
    }

    #[test]
    fn a_reset_ends_a_running_count() -> anyhow::Result<()> {
        let watch = watch_from(heat_of(Some(false), None))?;
        let start = Instant::now();
        let at = |seconds| later(start, seconds);
        let hot = heat_of(Some(true), None);
        assert!(!watch.reset());
        assert!(counted(watch.update(hot, display(false), at(0)?)?)?.is_none());
        // The lid opened and closed between two heat readings.
        assert!(watch.reset());
        assert!(!watch.reset());
        assert!(counted(watch.update(hot, display(false), at(300)?)?)?.is_none());
        assert!(matches!(
            counted(watch.update(hot, display(false), at(600)?)?)?,
            Some(Stop::Hot(_))
        ));
        Ok(())
    }

    #[test]
    fn with_only_an_overheating_limit_a_display_in_use_ignores_it() -> anyhow::Result<()> {
        let now = Instant::now();
        let watch = watch_from(heat_of(None, Some(false)))?;
        assert!(counted(watch.update(heat_of(None, Some(false)), unread, now)?)?.is_none());
        assert_eq!(
            ignored(watch.update(heat_of(None, Some(true)), display(true), now)?)?,
            Level::Overheating
        );
        Ok(())
    }

    #[test]
    fn a_start_while_overheating_still_counts_too_hot_later() -> anyhow::Result<()> {
        let start = Instant::now();
        let at = |seconds| later(start, seconds);
        // On Linux, a zone overheats while the controller holds the only too-hot limit.
        let overheating = heat_of(Some(false), Some(true));
        let watch = HeatWatch::at_start(overheating, Duration::from_mins(5), display(true))?
            .ok_or_else(|| anyhow::anyhow!("heat doesn't stop awake at {overheating:?}"))?;
        assert!(matches!(
            watch,
            HeatWatch::TooHot {
                overheating: true,
                ..
            }
        ));
        let hot = heat_of(Some(true), Some(false));
        assert!(counted(watch.update(hot, display(false), at(0)?)?)?.is_none());
        assert!(matches!(
            counted(watch.update(hot, display(false), at(300)?)?)?,
            Some(Stop::Hot(_))
        ));
        Ok(())
    }

    #[test]
    fn an_open_lid_needs_no_look_for_a_display() -> anyhow::Result<()> {
        let watch = watch_from(heat_of(Some(false), Some(false)))?;
        let now = Instant::now();
        for (heat, level) in [
            (heat_of(Some(true), Some(false)), Level::Hot),
            (heat_of(Some(true), Some(true)), Level::Overheating),
        ] {
            assert_eq!(
                ignored(watch.update_seen(heat, Seen::Open, unread, now)?)?,
                level
            );
        }
        Ok(())
    }

    #[test]
    fn an_old_answer_needs_a_new_look_before_it_decides() -> anyhow::Result<()> {
        let watch = watch_from(heat_of(Some(false), Some(false)))?;
        let start = Instant::now();
        let at = |seconds| later(start, seconds);
        let (external, off) = (Seen::External(start), Seen::Off(start));
        let cool = heat_of(Some(false), Some(false));
        let hot = heat_of(Some(true), Some(false));

        // A cool computer decides nothing.
        for seen in [external, off] {
            assert!(counted(watch.update_seen(cool, seen, unread, at(0)?)?)?.is_none());
        }
        // An external display a moment ago is enough to ignore that the computer is too hot.
        assert_eq!(
            ignored(watch.update_seen(hot, external, unread, at(0)?)?)?,
            Level::Hot
        );

        // The count is about to start, but someone connected a display a moment ago.
        assert!(matches!(
            watch.update_seen(hot, off, unread, at(0)?),
            Err(Error::InUse(_))
        ));
        assert_eq!(
            ignored(watch.update_seen(hot, off, display(true), at(0)?)?)?,
            Level::Hot
        );
        assert!(!watch.is_hot());
        assert!(counted(watch.update_seen(hot, off, display(false), at(0)?)?)?.is_none());
        assert!(watch.is_hot());
        // While the count runs, the old answer is enough.
        assert!(counted(watch.update_seen(hot, off, unread, at(299)?)?)?.is_none());

        // The count is about to stop awake, but someone connected a display a moment ago.
        assert!(matches!(
            watch.update_seen(hot, off, unread, at(300)?),
            Err(Error::InUse(_))
        ));
        assert_eq!(
            ignored(watch.update_seen(hot, off, display(true), at(300)?)?)?,
            Level::Hot
        );
        // That display starts the count over.
        assert!(!watch.is_hot());
        assert!(counted(watch.update_seen(hot, off, display(false), at(330)?)?)?.is_none());
        assert!(matches!(
            counted(watch.update_seen(hot, off, display(false), at(630)?)?)?,
            Some(Stop::Hot(_))
        ));
        Ok(())
    }

    #[test]
    fn overheating_always_needs_a_new_look_with_the_lid_closed() -> anyhow::Result<()> {
        let watch = watch_from(heat_of(Some(false), Some(false)))?;
        let now = Instant::now();
        let overheating = heat_of(Some(true), Some(true));
        for seen in [Seen::External(now), Seen::Off(now)] {
            assert!(
                matches!(
                    watch.update_seen(overheating, seen, unread, now),
                    Err(Error::InUse(_))
                ),
                "{seen:?}"
            );
            assert_eq!(
                ignored(watch.update_seen(overheating, seen, display(true), now)?)?,
                Level::Overheating,
                "{seen:?}"
            );
            // Someone unplugged the display a moment ago, or none was there.
            assert!(
                matches!(
                    counted(watch.update_seen(overheating, seen, display(false), now)?)?,
                    Some(Stop::Overheating)
                ),
                "{seen:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn reports_each_ignored_level_once_until_heat_counts_again() {
        let ignored = Ignored::default();
        assert!(ignored.record(Level::Hot));
        assert!(!ignored.record(Level::Hot));
        // Overheating is news after too hot, but too hot isn't news after overheating.
        assert!(ignored.record(Level::Overheating));
        assert!(!ignored.record(Level::Overheating));
        assert!(!ignored.record(Level::Hot));
        ignored.end();
        assert!(ignored.record(Level::Overheating));
        assert!(!ignored.record(Level::Hot));
        assert_eq!(Level::Hot.to_string(), "too hot");
        assert_eq!(Level::Overheating.to_string(), "overheating");
    }
}
