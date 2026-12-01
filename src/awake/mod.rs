//! Blocks sleep, waits for a reason to stop, then unblocks sleep.

mod error;
mod signals;

use std::cell::Cell;
use std::fmt;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::time::{Duration, Instant};

use humantime::format_duration;

pub(crate) use self::error::Error;
use self::signals::{Signal, StopSignals, Wake};
use crate::cli::Awake;
use crate::power::{self, Heat, Percent, PowerStatus, Source};
use crate::sleep::macos::Lid;
use crate::sleep::{self, Blocking, SleepBlock, macos};
use crate::system::report::{Tone, clock_in, report, report_error};
use crate::system::{Platform, lid};

const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Shorter than [`CHECK_INTERVAL`], so the display turns off soon after the lid closes.
const LID_INTERVAL: Duration = Duration::from_secs(5);

/// How long the computer must stay cooler before it no longer counts as too hot for `--hot`. A
/// computer that is slowed down hovers around its limit, so a single cooler reading isn't a break.
const COOL_LIMIT: Duration = Duration::from_mins(1);

#[derive(Debug)]
enum Stop {
    Signal(Signal),
    TimeUp,
    BatteryLow { charge: Percent, min: Percent },
    Unplugged(Duration),
    Hot(Duration),
    Overheating,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal(signal) => write!(f, "stopped by {signal}"),
            Self::TimeUp => f.write_str("time is up"),
            Self::BatteryLow { charge, min } => write!(f, "battery {charge}, below {min}"),
            Self::Unplugged(limit) => {
                write!(f, "unplugged {}, lid closed", format_duration(*limit))
            }
            Self::Hot(limit) => write!(f, "too hot for {}", format_duration(*limit)),
            Self::Overheating => f.write_str("overheating"),
        }
    }
}

impl Stop {
    /// A stop that someone asked for is no alarm.
    fn tone(&self) -> Tone {
        match self {
            Self::Signal(_) | Self::TimeUp => Tone::Strong,
            Self::BatteryLow { .. } | Self::Unplugged(_) | Self::Hot(_) | Self::Overheating => {
                Tone::Alarm
            }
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
    closed_on_battery: Spell,
}

impl Unplugged {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            closed_on_battery: Spell::default(),
        }
    }

    /// An open lid restarts the count, because someone is using the computer. So does an unknown
    /// source, because the computer may be plugged in.
    fn update(
        &self,
        source: Source,
        lid_closed: impl FnOnce() -> Result<bool, Error>,
        now: Instant,
    ) -> Result<Option<Stop>, Error> {
        if source != Source::Battery || !lid_closed()? {
            self.closed_on_battery.end();
            return Ok(None);
        }
        let ran = self.closed_on_battery.run(now);
        Ok((ran >= self.limit).then_some(Stop::Unplugged(self.limit)))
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

    /// How long the computer has been too hot, up to the cooler readings since. `None` unless it
    /// is too hot.
    fn hot_for(&self, now: Instant) -> Option<Duration> {
        let since = self.hot.since.get()?;
        let until = self.cool.since.get().unwrap_or(now);
        Some(until.saturating_duration_since(since))
    }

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

    fn hot_for(&self, now: Instant) -> Option<Duration> {
        match self {
            Self::TooHot { spell, .. } => spell.hot_for(now),
            Self::OnlyOverheating => None,
        }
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
    /// `None` without a limit, or on a Mac without a lid. In `Watch`, so the count also runs while
    /// logind decides.
    unplugged: Option<Unplugged>,
    watched_heat: Option<HeatWatch>,
    args: &'a Awake,
}

impl Watch<'_> {
    fn battery(&self) -> Result<(PowerStatus, Option<Stop>), Error> {
        let status = power::status(self.platform).map_err(Error::Status)?;
        let min = self.args.min_battery;
        if let Some(charge) = status.below(min) {
            return Ok((status, Some(Stop::BatteryLow { charge, min })));
        }
        let Some(unplugged) = &self.unplugged else {
            return Ok((status, None));
        };
        let lid_closed = || lid::is_closed(self.platform).map_err(Error::Lid);
        Ok((
            status,
            unplugged.update(status.source, lid_closed, Instant::now())?,
        ))
    }

    fn unplugged_limit(&self) -> Option<Duration> {
        self.unplugged.as_ref().map(|unplugged| unplugged.limit)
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
        let now = Instant::now();
        let hot_for = watch.hot_for(now);
        let stop = watch.update(heat, now)?;
        match (hot_for, watch.is_hot()) {
            (None, true) => report(Tone::Warning, self.too_hot()),
            (Some(hot_for), false) => report(
                Tone::Good,
                format_args!("cooled down after {}", span(hot_for)),
            ),
            (None, false) | (Some(_), true) => {}
        }
        Ok(stop)
    }

    /// awake stops at the first check after the time this names.
    fn too_hot(&self) -> String {
        let limit = self.args.hot;
        let after = clock_in(limit).unwrap_or_else(|| format_duration(limit).to_string());
        format!("too hot · stops after {after} if it stays hot")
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
                Wake::Signal(signal) => return Ok(Some(Stop::Signal(signal))),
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
            if let Wake::Signal(signal) = self.signals.wait(None, timeout)? {
                return Ok(Stop::Signal(signal));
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

    // The time awake ran counts from here, like the `--timeout`.
    let started = Instant::now();
    let deadline = args
        .timeout
        .map(|timeout| {
            started
                .checked_add(timeout)
                .ok_or(Error::TimeoutTooLong(timeout))
        })
        .transpose()?;
    let watched_heat = if args.ignore_heat {
        None
    } else {
        let heat = power::heat(platform).map_err(Error::Heat)?;
        HeatWatch::at_start(heat, args.hot)?
    };
    // On Linux, only the `--unplugged` count needs the lid. macOS also turns the display off.
    let has_lid = match (platform, args.unplugged) {
        (Platform::Linux, None) => false,
        (Platform::MacOs, _) | (Platform::Linux, Some(_)) => {
            lid::exists(platform).map_err(Error::Lid)?
        }
    };
    // Without a lid, the lid is never closed, so the count would never run.
    let unplugged = args.unplugged.filter(|_| has_lid).map(Unplugged::new);
    let watch = Watch {
        platform,
        signals: &signals,
        deadline,
        unplugged,
        watched_heat,
        args,
    };
    if let (_, Some(Stop::BatteryLow { charge, min })) = watch.battery()? {
        return Err(Error::BatteryLow { charge, min });
    }

    let lid = sleep::watch_lid(platform, has_lid).map_err(Error::Display)?;
    let mut block = match block_sleep(&watch)? {
        Start::Blocked(block) => block,
        Start::Stopped(stop) => {
            report(
                stop.tone(),
                format_args!("{stop} before sleep was disabled"),
            );
            return Ok(());
        }
    };
    // Said before any check can stop awake, because awake re-enables sleep either way.
    if block.was_disabled() {
        report(
            Tone::Warning,
            "sleep already disabled · re-enabled when awake stops",
        );
    }
    let stopped = keep_awake(&watch, &mut block, lid);
    let released = block.released();
    // Unblock sleep before anything else, even if waiting failed.
    if let Err(err) = block.release() {
        match &stopped {
            Ok(stop) => report(stop.tone(), stop),
            Err(stopped) => report_error(stopped),
        }
        return Err(err.into());
    }
    let stop = stopped?;
    let ran = span(started.elapsed());
    report(stop.tone(), format_args!("{stop} · ran {ran} · {released}"));
    Ok(())
}

pub(crate) fn restore() -> Result<(), Error> {
    match current_platform()? {
        Platform::MacOs => {
            macos::restore().map_err(Error::Restore)?;
            report(Tone::Good, "sleep re-enabled");
        }
        Platform::Linux => {
            report(
                Tone::Plain,
                "nothing to restore · on Linux the lock ends with awake",
            );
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
    if watch.time_is_up() {
        return Ok(Start::Stopped(Stop::TimeUp));
    }
    if let Wake::Signal(signal) = watch.signals.wait(None, Duration::ZERO)? {
        return Ok(Start::Stopped(Stop::Signal(signal)));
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
    let ends_at = watch
        .deadline
        .and_then(|deadline| clock_in(deadline.saturating_duration_since(Instant::now())));
    report(
        Tone::Strong,
        start_message(
            watch.args,
            watch.unplugged_limit(),
            status,
            watch.watched_heat.as_ref(),
            ends_at.as_deref(),
        ),
    );
    let (tone, power) = describe_power(status);
    report(tone, power);
    if let Some(stop) = watch.heat()? {
        return Ok(stop);
    }
    watch_block(watch, block, lid, status.source)
}

/// Lists what stops awake, one per line, such as:
///
/// ```text
/// awake 0.1.0 · sleep disabled · Ctrl-C to stop
/// stops  below 20% on battery
///        after 5m too hot
///        when overheating
/// ```
///
/// `ends_at` is the clock time of the `--timeout`.
fn start_message(
    args: &Awake,
    unplugged: Option<Duration>,
    status: PowerStatus,
    heat: Option<&HeatWatch>,
    ends_at: Option<&str>,
) -> String {
    let mut stops = Vec::new();
    if let Some(timeout) = args.timeout {
        let after = format!("after {}", format_duration(timeout));
        stops.push(match ends_at {
            Some(at) => format!("at {at}, {after}"),
            None => after,
        });
    }
    stops.push(format!("below {} on battery", args.min_battery));
    // The `--unplugged` count never runs on an unknown power source.
    if let Some(limit) = unplugged.filter(|_| status.source != Source::Unknown) {
        stops.push(format!(
            "after {} unplugged, lid closed",
            format_duration(limit)
        ));
    }
    let overheating = || "when overheating".to_owned();
    let heat_note = match heat {
        Some(HeatWatch::TooHot {
            overheating: reported,
            ..
        }) => {
            stops.push(format!("after {} too hot", format_duration(args.hot)));
            stops.extend(reported.then(overheating));
            None
        }
        Some(HeatWatch::OnlyOverheating) => {
            stops.push(overheating());
            Some("only overheating is reported")
        }
        None if args.ignore_heat => Some("ignored by --ignore-heat"),
        None => Some("not watched, no thermal limits reported"),
    };

    let mut lines = vec![format!(
        "awake {} · sleep disabled · Ctrl-C to stop",
        env!("CARGO_PKG_VERSION")
    )];
    let labels = std::iter::once("stops").chain(std::iter::repeat(""));
    lines.extend(
        labels
            .zip(&stops)
            .map(|(label, stop)| format!("{label:<5}  {stop}")),
    );
    lines.extend(heat_note.map(|note| format!("heat   {note}")));
    lines.join("\n")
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
            && lid.watch().map_err(Error::Display)?
        {
            report(Tone::Plain, "lid closed · display off");
        }
        if checked.elapsed() < CHECK_INTERVAL {
            return Ok(None);
        }
        checked = Instant::now();
        block.check().map_err(Error::check)?;
        let (status, stop) = watch.power()?;
        if stop.is_none() && status.source != source {
            source = status.source;
            let (tone, change) = power_change(status, watch.args, watch.unplugged_limit());
            report(tone, change);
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

/// On a source that may drain, also names the limits that now apply.
fn power_change(status: PowerStatus, args: &Awake, unplugged: Option<Duration>) -> (Tone, String) {
    let (tone, power) = describe_power(status);
    if !status.source.may_drain() {
        return (tone, power);
    }
    let unplugged = unplugged
        .filter(|_| status.source == Source::Battery)
        .map(|limit| format!(" or after {} lid closed", format_duration(limit)))
        .unwrap_or_default();
    (
        tone,
        format!("{power} · stops below {}{unplugged}", args.min_battery),
    )
}

fn describe_power(status: PowerStatus) -> (Tone, String) {
    let tone = if status.source.may_drain() {
        Tone::Warning
    } else {
        Tone::Good
    };
    (tone, status.to_string())
}

/// A length of time to the second, such as `3m27s`, or to the minute from an hour on, such as
/// `3h02m`.
fn span(duration: Duration) -> String {
    let seconds = duration.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power::{heat_of, percent};

    const STARTED: &str = concat!(
        "awake ",
        env!("CARGO_PKG_VERSION"),
        " · sleep disabled · Ctrl-C to stop"
    );

    fn later(start: Instant, seconds: u64) -> anyhow::Result<Instant> {
        start
            .checked_add(Duration::from_secs(seconds))
            .ok_or_else(|| anyhow::anyhow!("{seconds} seconds overflow"))
    }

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
        let unplugged = args.unplugged;
        let stops = |unplugged, source, heat: Option<&HeatWatch>| -> anyhow::Result<String> {
            let message = start_message(&args, unplugged, on(source), heat, None);
            let stops = message
                .strip_prefix(&format!("{STARTED}\n"))
                .ok_or_else(|| anyhow::anyhow!("{message:?} doesn't start with {STARTED:?}"))?;
            Ok(stops.to_owned())
        };
        assert_eq!(
            stops(unplugged, Source::Ac, Some(&too_hot(true)))?,
            "stops  below 20% on battery\n       after 30m unplugged, lid closed\n       \
             after 10m too hot\n       when overheating"
        );
        assert_eq!(
            stops(unplugged, Source::Unknown, None)?,
            "stops  below 20% on battery\n\
             heat   not watched, no thermal limits reported"
        );
        // A Mac without a lid has no unplugged limit.
        assert_eq!(
            stops(None, Source::Battery, Some(&too_hot(true)))?,
            "stops  below 20% on battery\n       after 10m too hot\n       when overheating"
        );
        // Nothing reports overheating, so awake doesn't say that it stops then.
        assert_eq!(
            stops(unplugged, Source::Unknown, Some(&too_hot(false)))?,
            "stops  below 20% on battery\n       after 10m too hot"
        );
        assert_eq!(
            stops(
                unplugged,
                Source::Unknown,
                Some(&HeatWatch::OnlyOverheating)
            )?,
            "stops  below 20% on battery\n       when overheating\n\
             heat   only overheating is reported"
        );
        Ok(())
    }

    #[test]
    fn the_start_message_names_the_timeout_and_ignored_heat() -> anyhow::Result<()> {
        let args = Awake {
            min_battery: percent(20)?,
            timeout: Some(Duration::from_mins(150)),
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: true,
        };
        let status = PowerStatus {
            source: Source::Ac,
            battery: None,
        };
        assert_eq!(
            start_message(&args, None, status, None, Some("23:40:03")),
            format!(
                "{STARTED}\nstops  at 23:40:03, after 2h 30m\n       below 20% on battery\n\
                 heat   ignored by --ignore-heat"
            )
        );
        Ok(())
    }

    #[test]
    fn spans_round_down_to_the_second_or_minute() {
        for (seconds, span_of) in [
            (0, "0s"),
            (59, "59s"),
            (207, "3m27s"),
            (3599, "59m59s"),
            (3600, "1h00m"),
            (10_957, "3h02m"),
        ] {
            assert_eq!(span(Duration::from_secs(seconds)), span_of);
        }
        assert_eq!(span(Duration::from_millis(1999)), "1s");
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
    fn stops_after_the_battery_drains_with_the_lid_closed_for_the_limit() -> anyhow::Result<()> {
        let unplugged = Unplugged::new(Duration::from_hours(1));
        let start = Instant::now();
        let stop_at = |source, closed, minutes| -> anyhow::Result<Option<String>> {
            let now = start
                .checked_add(Duration::from_mins(minutes))
                .ok_or_else(|| anyhow::anyhow!("{minutes} minutes overflow"))?;
            let stop = unplugged.update(source, || Ok(closed), now)?;
            Ok(stop.map(|stop| stop.to_string()))
        };
        let reached = Some("unplugged 1h, lid closed".to_owned());

        assert_eq!(stop_at(Source::Ac, true, 0)?, None);
        // Someone is using the computer, so the count doesn't run.
        assert_eq!(stop_at(Source::Battery, false, 5)?, None);
        assert_eq!(stop_at(Source::Battery, false, 300)?, None);
        assert_eq!(stop_at(Source::Battery, true, 310)?, None);
        assert_eq!(stop_at(Source::Battery, true, 369)?, None);
        assert_eq!(stop_at(Source::Battery, true, 370)?, reached);
        // A check that doesn't find battery power or a closed lid restarts the count.
        for (restart, source, closed) in [
            (380, Source::Ups, true),
            (460, Source::Unknown, true),
            (540, Source::Battery, false),
        ] {
            assert_eq!(stop_at(source, closed, restart)?, None);
            assert_eq!(stop_at(Source::Battery, true, restart + 10)?, None);
            assert_eq!(stop_at(Source::Battery, true, restart + 69)?, None);
            assert_eq!(stop_at(Source::Battery, true, restart + 70)?, reached);
        }
        Ok(())
    }

    #[test]
    fn reads_the_lid_only_on_battery_power() -> anyhow::Result<()> {
        let unplugged = Unplugged::new(Duration::from_mins(30));
        let now = Instant::now();
        for source in [Source::Ac, Source::Ups, Source::Unknown] {
            let lid = || Err(Error::Lid(lid::LidError::NoState));
            assert!(unplugged.update(source, lid, now)?.is_none(), "{source:?}");
        }
        assert!(matches!(
            unplugged.update(
                Source::Battery,
                || Err(Error::Lid(lid::LidError::NoState)),
                now
            ),
            Err(Error::Lid(_))
        ));
        Ok(())
    }
}
