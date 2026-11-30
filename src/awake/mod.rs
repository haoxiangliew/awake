//! Blocks sleep, waits for a reason to stop, then unblocks sleep.

mod error;
mod signals;

use std::cell::Cell;
use std::fmt;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::time::{Duration, Instant};

use humantime::format_duration;

pub(crate) use self::error::Error;
use self::signals::{StopSignals, Wake};
use crate::cli::Awake;
use crate::power::{self, Heat, Percent, PowerStatus, Source};
use crate::sleep::macos::Lid;
use crate::sleep::{self, Blocking, SleepBlock, macos};
use crate::system::Platform;
use crate::{report, report_error};

const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Shorter than [`CHECK_INTERVAL`], so the display turns off soon after the lid closes.
const LID_INTERVAL: Duration = Duration::from_secs(5);

/// How long the computer must stay cooler before it no longer counts as too hot for `--hot`. A
/// computer that is slowed down hovers around its limit, so a single cooler reading isn't a break.
const COOL_LIMIT: Duration = Duration::from_mins(1);

#[derive(Debug)]
enum Stop {
    Signal,
    TimeUp,
    /// The battery fell below `min` while it may have been draining.
    BatteryLow {
        charge: Percent,
        min: Percent,
    },
    /// The computer ran on battery power for this long without a break.
    Unplugged(Duration),
    /// The computer stayed too hot for this long.
    Hot(Duration),
    Overheating,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal => f.write_str("stopped"),
            Self::TimeUp => f.write_str("time is up"),
            Self::BatteryLow { charge, min } => write!(f, "battery at {charge}, below {min}"),
            Self::Unplugged(limit) => write!(f, "unplugged for {}", format_duration(*limit)),
            Self::Hot(limit) => write!(
                f,
                "the computer was too hot for {}",
                format_duration(*limit)
            ),
            Self::Overheating => f.write_str("the computer is overheating"),
        }
    }
}

/// Times how long something has lasted without a break.
#[derive(Debug, Default)]
struct Spell {
    since: Cell<Option<Instant>>,
}

impl Spell {
    fn is_running(&self) -> bool {
        self.since.get().is_some()
    }

    /// Starts the count at `now` unless it is running, and returns how long it has run.
    fn run(&self, now: Instant) -> Duration {
        let since = self.since.get().unwrap_or(now);
        self.since.set(Some(since));
        now.saturating_duration_since(since)
    }

    fn end(&self) {
        self.since.set(None);
    }
}

#[derive(Debug)]
struct Unplugged {
    limit: Duration,
    on_battery: Spell,
}

impl Unplugged {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            on_battery: Spell::default(),
        }
    }

    /// An unknown source restarts the count, because the computer may be plugged in.
    fn update(&self, source: Source, now: Instant) -> Option<Stop> {
        if source != Source::Battery {
            self.on_battery.end();
            return None;
        }
        (self.on_battery.run(now) >= self.limit).then_some(Stop::Unplugged(self.limit))
    }
}

#[derive(Debug)]
struct HotSpell {
    limit: Duration,
    /// Runs from the first hot reading until the computer has been cooler for [`COOL_LIMIT`].
    hot: Spell,
    cool: Spell,
}

impl HotSpell {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            hot: Spell::default(),
            cool: Spell::default(),
        }
    }

    fn is_hot(&self) -> bool {
        self.hot.is_running()
    }

    /// Cooler readings end the count only once they span [`COOL_LIMIT`], and never stop awake.
    fn update(&self, hot: bool, now: Instant) -> Option<Stop> {
        if hot {
            self.cool.end();
            return (self.hot.run(now) >= self.limit).then_some(Stop::Hot(self.limit));
        }
        if self.hot.is_running() && self.cool.run(now) >= COOL_LIMIT {
            self.hot.end();
            self.cool.end();
        }
        None
    }
}

/// Which heat stops awake, by the limits the system reported at the start.
#[derive(Debug)]
enum HeatWatch {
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
    /// it.
    fn at_start(heat: Heat, hot_limit: Duration) -> Result<Option<Self>, Error> {
        match (heat.hot, heat.overheating) {
            (_, Some(true)) => Err(Error::Overheating),
            (None, None) => Ok(None),
            (None, Some(false)) => Ok(Some(Self::OnlyOverheating)),
            (Some(_), overheating) => Ok(Some(Self::TooHot {
                spell: HotSpell::new(hot_limit),
                overheating: overheating.is_some(),
            })),
        }
    }

    fn is_hot(&self) -> bool {
        matches!(self, Self::TooHot { spell, .. } if spell.is_hot())
    }

    /// Fails if a limit that awake said it watches is gone.
    fn update(&self, heat: Heat, now: Instant) -> Result<Option<Stop>, Error> {
        if heat.overheating == Some(true) {
            return Ok(Some(Stop::Overheating));
        }
        match self {
            Self::OnlyOverheating => heat.overheating.map(|_| None).ok_or(Error::HeatLost),
            Self::TooHot { spell, overheating } => {
                if *overheating && heat.overheating.is_none() {
                    return Err(Error::HeatLost);
                }
                let hot = heat.hot.ok_or(Error::HeatLost)?;
                Ok(spell.update(hot, now))
            }
        }
    }
}

#[derive(Debug)]
enum Start {
    Blocked(SleepBlock),
    Stopped(Stop),
}

#[derive(Debug)]
struct Watch<'a> {
    platform: Platform,
    signals: &'a StopSignals,
    deadline: Option<Instant>,
    /// In `Watch`, so the count also runs while logind decides.
    unplugged: Option<Unplugged>,
    /// `None` when heat doesn't stop awake.
    watched_heat: Option<HeatWatch>,
    args: &'a Awake,
}

impl Watch<'_> {
    fn battery(&self) -> Result<(PowerStatus, Option<Stop>), Error> {
        let status = power::status(self.platform).map_err(Error::Status)?;
        let min = self.args.min_battery;
        let low = status
            .below(min)
            .map(|charge| Stop::BatteryLow { charge, min });
        let stop = low.or_else(|| {
            let unplugged = self.unplugged.as_ref()?;
            unplugged.update(status.source, Instant::now())
        });
        Ok((status, stop))
    }

    fn power(&self) -> Result<(PowerStatus, Option<Stop>), Error> {
        let (status, stop) = self.battery()?;
        if stop.is_some() {
            return Ok((status, stop));
        }
        Ok((status, self.heat()?))
    }

    fn heat(&self) -> Result<Option<Stop>, Error> {
        let Some(watch) = &self.watched_heat else {
            return Ok(None);
        };
        let heat = power::heat(self.platform).map_err(Error::Heat)?;
        let was_hot = watch.is_hot();
        let stop = watch.update(heat, Instant::now())?;
        match (was_hot, watch.is_hot()) {
            (false, true) => report(format_args!(
                "the computer is too hot. awake stops if it stays too hot for {}",
                format_duration(self.args.hot)
            )),
            (true, false) => report("the computer cooled down"),
            _ => {}
        }
        Ok(stop)
    }

    fn time_is_up(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| deadline <= Instant::now())
    }

    /// `None` once `ready` is readable.
    fn until_ready(
        &self,
        ready: BorrowedFd<'_>,
        mut check: impl FnMut() -> Result<Option<Stop>, Error>,
    ) -> Result<Option<Stop>, Error> {
        loop {
            let Some(timeout) = next_wait(self.deadline, CHECK_INTERVAL) else {
                return Ok(Some(Stop::TimeUp));
            };
            match self.signals.wait(Some(ready), timeout)? {
                Wake::Signal => return Ok(Some(Stop::Signal)),
                Wake::Ready => return Ok(None),
                Wake::Timeout => {}
            }
            if self.time_is_up() {
                return Ok(Some(Stop::TimeUp));
            }
            if let Some(stop) = check()? {
                return Ok(Some(stop));
            }
        }
    }

    fn until_stop(
        &self,
        interval: Duration,
        mut check: impl FnMut() -> Result<Option<Stop>, Error>,
    ) -> Result<Stop, Error> {
        loop {
            let Some(timeout) = next_wait(self.deadline, interval) else {
                return Ok(Stop::TimeUp);
            };
            if self.signals.wait(None, timeout)? == Wake::Signal {
                return Ok(Stop::Signal);
            }
            if self.time_is_up() {
                return Ok(Stop::TimeUp);
            }
            if let Some(stop) = check()? {
                return Ok(stop);
            }
        }
    }
}

pub(crate) fn run(args: &Awake) -> Result<(), Error> {
    // Listen for signals first, so a signal during setup stops awake the normal way.
    let signals = StopSignals::listen()?;
    let platform = current_platform()?;

    let deadline = args
        .timeout
        .map(|timeout| {
            Instant::now()
                .checked_add(timeout)
                .ok_or(Error::TimeoutTooLong(timeout))
        })
        .transpose()?;
    let watched_heat = if args.ignore_heat {
        None
    } else {
        checks_heat(platform, args.hot)?
    };
    let watch = Watch {
        platform,
        signals: &signals,
        deadline,
        unplugged: args.unplugged.map(Unplugged::new),
        watched_heat,
        args,
    };
    if let (_, Some(Stop::BatteryLow { charge, min })) = watch.battery()? {
        return Err(Error::BatteryLow { charge, min });
    }

    let lid = sleep::find_lid(platform).map_err(Error::Lid)?;
    let mut block = match block_sleep(&watch)? {
        Start::Blocked(block) => block,
        Start::Stopped(stop) => {
            report(format_args!("{stop} before sleep was disabled"));
            return Ok(());
        }
    };
    if block.was_disabled() {
        report("sleep was already disabled. awake re-enables it when it stops");
    }
    let stopped = keep_awake(&watch, &mut block, lid);
    let released = block.released();
    // Unblock sleep before anything else, even if waiting failed.
    if let Err(err) = block.release() {
        match &stopped {
            Ok(stop) => report(stop),
            Err(stopped) => report_error(stopped),
        }
        return Err(err.into());
    }
    match stopped? {
        Stop::Signal => report(released),
        stop @ (Stop::TimeUp
        | Stop::BatteryLow { .. }
        | Stop::Unplugged(_)
        | Stop::Hot(_)
        | Stop::Overheating) => {
            report(format_args!("{stop}, {released}"));
        }
    }
    Ok(())
}

fn checks_heat(platform: Platform, hot_limit: Duration) -> Result<Option<HeatWatch>, Error> {
    let heat = power::heat(platform).map_err(Error::Heat)?;
    let watch = HeatWatch::at_start(heat, hot_limit)?;
    match watch {
        None => report("this computer reports no thermal limits, so heat doesn't stop awake"),
        Some(HeatWatch::OnlyOverheating) => report(
            "this computer doesn't report when it is too hot, so only overheating stops awake",
        ),
        Some(HeatWatch::TooHot { .. }) => {}
    }
    Ok(watch)
}

pub(crate) fn restore() -> Result<(), Error> {
    match current_platform()? {
        Platform::MacOs => {
            macos::restore().map_err(Error::Restore)?;
            report("sleep re-enabled");
        }
        Platform::Linux => {
            report("nothing to restore. On Linux, the sleep lock ends with awake");
        }
    }
    Ok(())
}

fn current_platform() -> Result<Platform, Error> {
    let platform = Platform::current().ok_or(Error::Unsupported)?;
    if platform.has_permissions() {
        Ok(platform)
    } else {
        Err(Error::NotRoot)
    }
}

/// On Linux, waits for logind's answer, unless a stop comes first.
fn block_sleep(watch: &Watch<'_>) -> Result<Start, Error> {
    // Stop before touching sleep settings if a stop came during setup.
    if watch.time_is_up() {
        return Ok(Start::Stopped(Stop::TimeUp));
    }
    if watch.signals.wait(None, Duration::ZERO)? == Wake::Signal {
        return Ok(Start::Stopped(Stop::Signal));
    }
    let pending = match sleep::block(watch.platform).map_err(Error::Disable)? {
        Blocking::Blocked(block) => return Ok(Start::Blocked(block)),
        Blocking::Pending(pending) => pending,
    };
    if let Some(stop) = watch.until_ready(pending.as_fd(), || Ok(watch.power()?.1))? {
        return Ok(Start::Stopped(stop));
    }
    let inhibitor = pending.finish().map_err(|err| Error::Disable(err.into()))?;
    Ok(Start::Blocked(SleepBlock::Inhibit(inhibitor)))
}

/// Logind may take a while to grant the lock, so this reads the power status again. It reads the
/// heat after the start message, so a report that the computer is too hot follows it, unless a
/// check reported it while logind decided.
fn keep_awake(watch: &Watch<'_>, block: &mut SleepBlock, lid: Option<Lid>) -> Result<Stop, Error> {
    let (status, low) = watch.battery()?;
    if let Some(stop) = low {
        return Ok(stop);
    }
    report(start_message(
        watch.args,
        status,
        watch.watched_heat.as_ref(),
    ));
    report(describe_power(status));
    if let Some(stop) = watch.heat()? {
        return Ok(stop);
    }
    watch_block(watch, block, lid, status.source)
}

fn start_message(args: &Awake, status: PowerStatus, heat: Option<&HeatWatch>) -> String {
    let (duration, sooner) = match args.timeout {
        Some(timeout) => (format!(" for {}", format_duration(timeout)), " sooner"),
        None => (String::new(), ""),
    };
    let low = format!("below {} on battery power", args.min_battery);
    // The `--unplugged` count never runs on an unknown power source.
    let unplugged = unplugged_stop(args).filter(|_| status.source != Source::Unknown);
    let hot = heat.map(|heat| match heat {
        HeatWatch::TooHot { overheating, .. } => {
            let or_overheating = if *overheating { " or overheating" } else { "" };
            format!(
                "when too hot for {}{or_overheating}",
                format_duration(args.hot)
            )
        }
        HeatWatch::OnlyOverheating => "when overheating".to_owned(),
    });
    let stops = match (unplugged.as_deref(), hot.as_deref()) {
        (None, None) => format!("on Ctrl-C or {low}"),
        (Some(last), None) | (None, Some(last)) => format!("on Ctrl-C, {low}, or {last}"),
        (Some(unplugged), Some(hot)) => format!("on Ctrl-C, {low}, {unplugged}, or {hot}"),
    };
    format!("sleep disabled{duration}. Stops{sooner} {stops}")
}

fn watch_block(
    watch: &Watch<'_>,
    block: &mut SleepBlock,
    mut lid: Option<Lid>,
    mut source: Source,
) -> Result<Stop, Error> {
    let interval = if lid.is_some() {
        LID_INTERVAL
    } else {
        CHECK_INTERVAL
    };
    let mut checked = Instant::now();
    watch.until_stop(interval, || {
        if let Some(lid) = &mut lid
            && lid.watch().map_err(Error::Lid)?
        {
            report("the lid is closed, so awake turned the display off");
        }
        if checked.elapsed() < CHECK_INTERVAL {
            return Ok(None);
        }
        checked = Instant::now();
        block.check().map_err(Error::check)?;
        let (status, stop) = watch.power()?;
        if stop.is_none() && status.source != source {
            source = status.source;
            report(power_change(status, watch.args));
        }
        Ok(stop)
    })
}

/// `None` once the deadline has passed.
fn next_wait(deadline: Option<Instant>, interval: Duration) -> Option<Duration> {
    let Some(deadline) = deadline else {
        return Some(interval);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    (!left.is_zero()).then(|| left.min(interval))
}

fn power_change(status: PowerStatus, args: &Awake) -> String {
    if !status.source.may_drain() {
        return describe_power(status);
    }
    let unplugged = unplugged_stop(args)
        .filter(|_| status.source == Source::Battery)
        .map(|unplugged| format!(" or {unplugged}"))
        .unwrap_or_default();
    format!(
        "{}. Stops below {}{unplugged}",
        describe_power(status),
        args.min_battery,
    )
}

fn unplugged_stop(args: &Awake) -> Option<String> {
    args.unplugged
        .map(|limit| format!("after {} unplugged", format_duration(limit)))
}

fn describe_power(status: PowerStatus) -> String {
    format!("the computer is now {status}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power::{heat_of, percent};

    #[test]
    fn a_passed_deadline_stops_before_blocking_sleep() -> anyhow::Result<()> {
        let signals = StopSignals::listen()?;
        let args = Awake {
            min_battery: percent(20)?,
            timeout: Some(Duration::from_nanos(1)),
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: false,
        };
        let watch = Watch {
            // Blocking sleep on Linux needs `systemd-inhibit`, so it fails if this tries.
            platform: Platform::Linux,
            signals: &signals,
            deadline: Some(Instant::now()),
            unplugged: None,
            watched_heat: None,
            args: &args,
        };
        assert!(matches!(block_sleep(&watch)?, Start::Stopped(Stop::TimeUp)));
        Ok(())
    }

    #[test]
    fn the_start_message_leaves_out_an_unplugged_limit_that_cant_apply() -> anyhow::Result<()> {
        let args = Awake {
            min_battery: percent(20)?,
            timeout: None,
            unplugged: Some(Duration::from_mins(30)),
            hot: Duration::from_mins(10),
            ignore_heat: false,
        };
        let on = |source| PowerStatus {
            source,
            battery: None,
        };
        let too_hot = |overheating| HeatWatch::TooHot {
            spell: HotSpell::new(args.hot),
            overheating,
        };
        assert_eq!(
            start_message(&args, on(Source::Ac), None),
            "sleep disabled. Stops on Ctrl-C, below 20% on battery power, or after 30m unplugged"
        );
        assert_eq!(
            start_message(&args, on(Source::Unknown), None),
            "sleep disabled. Stops on Ctrl-C or below 20% on battery power"
        );
        assert_eq!(
            start_message(&args, on(Source::Ac), Some(&too_hot(true))),
            "sleep disabled. Stops on Ctrl-C, below 20% on battery power, after 30m unplugged, or \
             when too hot for 10m or overheating"
        );
        // Nothing reports overheating, so awake doesn't say that it stops then.
        assert_eq!(
            start_message(&args, on(Source::Unknown), Some(&too_hot(false))),
            "sleep disabled. Stops on Ctrl-C, below 20% on battery power, or when too hot for 10m"
        );
        assert_eq!(
            start_message(
                &args,
                on(Source::Unknown),
                Some(&HeatWatch::OnlyOverheating)
            ),
            "sleep disabled. Stops on Ctrl-C, below 20% on battery power, or when overheating"
        );
        Ok(())
    }

    #[test]
    fn stops_after_the_computer_stays_too_hot_for_the_limit() -> anyhow::Result<()> {
        let spell = HotSpell::new(Duration::from_mins(5));
        let start = Instant::now();
        let stop_at = |hot, seconds| -> anyhow::Result<Option<String>> {
            let now = start
                .checked_add(Duration::from_secs(seconds))
                .ok_or_else(|| anyhow::anyhow!("{seconds} seconds overflow"))?;
            Ok(spell.update(hot, now).map(|stop| stop.to_string()))
        };
        let reached = Some("the computer was too hot for 5m".to_owned());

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

    fn watch_from(heat: Heat) -> anyhow::Result<HeatWatch> {
        HeatWatch::at_start(heat, Duration::from_mins(5))?
            .ok_or_else(|| anyhow::anyhow!("heat doesn't stop awake at {heat:?}"))
    }

    #[test]
    fn the_limits_at_the_start_decide_which_heat_stops_awake() -> anyhow::Result<()> {
        let limit = Duration::from_mins(5);
        assert!(HeatWatch::at_start(Heat::default(), limit)?.is_none());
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
                    HeatWatch::at_start(heat_of(hot, Some(true)), limit),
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
            watch
                .update(heat_of(Some(false), Some(false)), now)?
                .is_none()
        );
        // Linux doesn't read the controller's limit once a zone overheats.
        for overheating in [heat_of(Some(true), Some(true)), heat_of(None, Some(true))] {
            assert!(
                matches!(watch.update(overheating, now)?, Some(Stop::Overheating)),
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
                matches!(watch.update(lost, now), Err(Error::HeatLost)),
                "{lost:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn without_an_overheating_limit_too_hot_still_stops() -> anyhow::Result<()> {
        let now = Instant::now();
        let watch = watch_from(heat_of(Some(false), None))?;
        assert!(watch.update(heat_of(Some(false), None), now)?.is_none());
        assert!(watch.update(heat_of(Some(true), None), now)?.is_none());
        assert!(watch.is_hot());
        let later = now
            .checked_add(Duration::from_mins(5))
            .ok_or_else(|| anyhow::anyhow!("5 minutes overflow"))?;
        assert!(matches!(
            watch.update(heat_of(Some(true), None), later)?,
            Some(Stop::Hot(limit)) if limit == Duration::from_mins(5)
        ));
        // An overheating limit that shows up later still stops awake.
        assert!(matches!(
            watch.update(heat_of(Some(false), Some(true)), now)?,
            Some(Stop::Overheating)
        ));
        assert!(matches!(
            watch.update(Heat::default(), now),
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
                watch.update(heat_of(hot, Some(false)), now)?.is_none(),
                "{hot:?}"
            );
            assert!(!watch.is_hot(), "{hot:?}");
        }
        assert!(matches!(
            watch.update(heat_of(None, Some(true)), now)?,
            Some(Stop::Overheating)
        ));
        // The zone with the overheating limit is gone, even if something else reports heat.
        for lost in [Heat::default(), heat_of(Some(true), None)] {
            assert!(
                matches!(watch.update(lost, now), Err(Error::HeatLost)),
                "{lost:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn stops_after_the_battery_drains_for_the_limit() -> anyhow::Result<()> {
        let unplugged = Unplugged::new(Duration::from_hours(1));
        let start = Instant::now();
        let stop_at = |source, minutes| -> anyhow::Result<Option<String>> {
            let now = start
                .checked_add(Duration::from_mins(minutes))
                .ok_or_else(|| anyhow::anyhow!("{minutes} minutes overflow"))?;
            Ok(unplugged.update(source, now).map(|stop| stop.to_string()))
        };
        let reached = Some("unplugged for 1h".to_owned());

        assert_eq!(stop_at(Source::Ac, 0)?, None);
        assert_eq!(stop_at(Source::Battery, 10)?, None);
        assert_eq!(stop_at(Source::Battery, 69)?, None);
        assert_eq!(stop_at(Source::Battery, 70)?, reached);
        // A check that doesn't find battery power restarts the count.
        for (restart, source) in [(80, Source::Ups), (160, Source::Unknown)] {
            assert_eq!(stop_at(source, restart)?, None);
            assert_eq!(stop_at(Source::Battery, restart + 10)?, None);
            assert_eq!(stop_at(Source::Battery, restart + 69)?, None);
            assert_eq!(stop_at(Source::Battery, restart + 70)?, reached);
        }
        Ok(())
    }
}
