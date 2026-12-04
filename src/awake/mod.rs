//! Blocks sleep, waits for a reason to stop, then unblocks sleep.

mod controls;
mod error;
mod front;
mod heat;
mod resume;
mod signals;
mod terminal;

use std::cell::Cell;
use std::fmt;
use std::os::fd::{AsFd as _, BorrowedFd};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use humantime::format_duration;

use self::controls::Controls;
pub(crate) use self::error::Error;
use self::heat::{Checked, HeatPlan, HeatWatch, Ignored};
use self::signals::{Signal, StopSignals, Wake};
use crate::cli::{Awake, Lasted};
use crate::power::{self, Percent, PowerStatus, Source};
use crate::sleep::macos::{Lid, Look};
use crate::sleep::{self, Blocking, SleepBlock, macos};
use crate::system::report::{Tone, clock_in, report, report_error};
use crate::system::{Platform, display, lid};

const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Shorter than [`CHECK_INTERVAL`], so the display turns off soon after the lid closes.
const LID_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug)]
enum Stop {
    Signal(Signal),
    TimeUp,
    BatteryLow {
        charge: Percent,
        min: Percent,
    },
    Drained {
        charge: Percent,
        lost: Percent,
    },
    Unplugged(Duration),
    Hot(Duration),
    Overheating,
    /// Only for an awake that runs as root.
    FrontGone,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal(signal) => write!(f, "stopped by {signal}"),
            Self::TimeUp => f.write_str("time is up"),
            Self::BatteryLow { charge, min } => write!(f, "battery {charge}, below {min}"),
            Self::Drained { charge, lost } => {
                write!(f, "battery {charge}, {lost} drained")
            }
            Self::Unplugged(limit) => {
                write!(f, "unplugged {}, lid closed", format_duration(*limit))
            }
            Self::Hot(limit) => write!(f, "too hot for {}", format_duration(*limit)),
            Self::Overheating => f.write_str("overheating"),
            Self::FrontGone => f.write_str("the awake you started is gone"),
        }
    }
}

impl Stop {
    /// A stop that someone asked for is no alarm.
    fn tone(&self) -> Tone {
        match self {
            Self::Signal(_) | Self::TimeUp | Self::FrontGone => Tone::Strong,
            Self::BatteryLow { .. }
            | Self::Drained { .. }
            | Self::Unplugged(_)
            | Self::Hot(_)
            | Self::Overheating => Tone::Alarm,
        }
    }
}

/// Times how long something has lasted without a break.
#[derive(Debug, Default)]
struct Spell {
    since: Cell<Option<Instant>>,
    /// How long it had lasted when awake was resumed.
    before: Cell<Duration>,
}

impl Spell {
    /// Carries on a spell that had lasted `before` when awake was resumed. The spell ends at
    /// the first check that finds a break.
    fn resume(&self, before: Duration) {
        self.before.set(before);
    }

    fn is_running(&self) -> bool {
        self.since.get().is_some() || !self.before.get().is_zero()
    }

    /// How long it has lasted at `until`. `None` unless it runs.
    fn lasted(&self, until: Instant) -> Option<Duration> {
        let since_start = self.since.get().map_or(Duration::ZERO, |since| {
            until.saturating_duration_since(since)
        });
        self.is_running()
            .then(|| self.before.get().saturating_add(since_start))
    }

    fn run(&self, now: Instant) -> Duration {
        let since = self.since.get().unwrap_or(now);
        self.since.set(Some(since));
        self.before
            .get()
            .saturating_add(now.saturating_duration_since(since))
    }

    fn end(&self) {
        self.since.set(None);
        self.before.set(Duration::ZERO);
    }
}

#[derive(Debug)]
struct Drain {
    limit: Percent,
    /// The first charge awake read. Charging doesn't raise it.
    start: Cell<Option<Percent>>,
}

impl Drain {
    fn new(limit: Percent) -> Self {
        Self {
            limit,
            start: Cell::new(None),
        }
    }

    fn update(&self, status: PowerStatus) -> Option<Stop> {
        let charge = status.battery?;
        let start = self.start.get().unwrap_or(charge);
        self.start.set(Some(start));
        let lost = start.checked_sub(charge)?;
        (status.source.may_drain() && lost >= self.limit).then_some(Stop::Drained { charge, lost })
    }

    /// The `--min-battery` and `--max-drain` that stop a resumed awake at the same charge. `min`
    /// is the `--min-battery` of this awake.
    ///
    /// A resumed awake would count the drain from the charge it starts at. So once awake has
    /// read a charge, the drain limit becomes a `--min-battery`.
    fn resumed(&self, min: Percent) -> (Percent, Option<Percent>) {
        if self.start.get().is_none() {
            return (min, Some(self.limit));
        }
        // `--min-battery` stops awake below its charge, and the drain limit at its charge.
        let above = |floor: Percent| Percent::capped(floor.get().saturating_add(1));
        (self.floor(min).map_or(min, above), None)
    }

    /// The charge where awake stops. `None` before the first charge, or if `--min-battery` stops
    /// awake first.
    fn floor(&self, min: Percent) -> Option<Percent> {
        let floor = self.start.get()?.checked_sub(self.limit)?;
        (floor >= min).then_some(floor)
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
enum Start {
    Blocked(SleepBlock),
    Stopped(Stop),
}

#[derive(Debug)]
struct Watch<'a> {
    platform: Platform,
    signals: &'a StopSignals,
    deadline: Option<Instant>,
    drain: Option<Drain>,
    /// `None` without a limit, or on a Mac without a lid. In `Watch`, so the count also runs while
    /// logind decides.
    unplugged: Option<Unplugged>,
    heat_plan: HeatPlan,
    /// Starts over when the computer is too hot with no display in use.
    ignored_heat: Ignored,
    args: &'a Awake,
}

impl Watch<'_> {
    fn battery(&self) -> Result<(PowerStatus, Option<Stop>), Error> {
        let status = power::status(self.platform).map_err(Error::Status)?;
        let min = self.args.min_battery;
        if let Some(charge) = status.below(min) {
            return Ok((status, Some(Stop::BatteryLow { charge, min })));
        }
        if let Some(stop) = self.drain.as_ref().and_then(|drain| drain.update(status)) {
            return Ok((status, Some(stop)));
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

    fn lasted(&self, now: Instant) -> Lasted {
        let unplugged = self
            .unplugged
            .as_ref()
            .and_then(|unplugged| unplugged.closed_on_battery.lasted(now));
        let hot = match &self.heat_plan {
            HeatPlan::Watched(watch) => watch.hot_for(now),
            HeatPlan::Ignored | HeatPlan::NoLid | HeatPlan::NoLimits => None,
        };
        Lasted {
            unplugged: unplugged.unwrap_or_default(),
            hot: hot.unwrap_or_default(),
        }
    }

    fn power(&self, lid: Option<&mut Lid>) -> Result<(PowerStatus, Option<Stop>), Error> {
        let (status, stop) = self.battery()?;
        if stop.is_some() {
            return Ok((status, stop));
        }
        Ok((status, self.heat(lid)?))
    }

    /// `lid` is the lid watch on a Mac with a lid, once it has read the lid.
    fn heat(&self, lid: Option<&mut Lid>) -> Result<Option<Stop>, Error> {
        let HeatPlan::Watched(watch) = &self.heat_plan else {
            return Ok(None);
        };
        let heat = power::heat(self.platform).map_err(Error::Heat)?;
        let now = Instant::now();
        let hot_for = watch.hot_for(now);
        let checked = if let Some(lid) = lid {
            let seen = lid.seen();
            let in_use = || {
                watch_lid(lid, Look::Now)?;
                Ok(lid.display_in_use())
            };
            watch.update_seen(heat, seen, in_use, now)?
        } else {
            let in_use = || display::in_use(self.platform).map_err(Error::InUse);
            watch.update(heat, in_use, now)?
        };
        Ok(self.report_heat(watch, checked, hot_for))
    }

    /// `hot_for` is how long the computer had been too hot before this reading.
    fn report_heat(
        &self,
        watch: &HeatWatch,
        checked: Checked,
        hot_for: Option<Duration>,
    ) -> Option<Stop> {
        let stop = match checked {
            Checked::Ignored(level) => {
                if self.ignored_heat.record(level) {
                    report(
                        Tone::Warning,
                        format_args!("{level} · ignored, display in use"),
                    );
                }
                return None;
            }
            Checked::Reset => {
                report_reset();
                return None;
            }
            Checked::Counted(stop) => stop,
        };
        match (hot_for, watch.is_hot()) {
            (None, true) => {
                self.ignored_heat.end();
                report(Tone::Warning, self.too_hot());
            }
            (Some(hot_for), false) => report(
                Tone::Good,
                format_args!("cooled down after {}", span(hot_for)),
            ),
            (None, false) | (Some(_), true) => {}
        }
        stop
    }

    /// Ends the `--hot` count when the lid watch sees a display in use between heat readings.
    fn display_seen(&self, lid: &Lid) {
        if let HeatPlan::Watched(watch) = &self.heat_plan
            && lid.display_in_use()
            && watch.reset()
        {
            report_reset();
        }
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

    /// Checks every `interval`. Also wakes for a key, which doesn't move the next check.
    fn until_stop(
        &self,
        interval: Duration,
        controls: &mut Controls,
        mut check: impl FnMut(&mut Controls) -> Result<Option<Stop>, Error>,
    ) -> Result<Stop, Error> {
        let mut next_check = Instant::now() + interval;
        loop {
            let until_check = next_check.saturating_duration_since(Instant::now());
            let Some(timeout) = next_wait(self.deadline, until_check) else {
                return Ok(Stop::TimeUp);
            };
            match self.signals.wait(controls.keys(), timeout)? {
                Wake::Signal(signal) => return Ok(Stop::Signal(signal)),
                Wake::Ready => {
                    if let Some(stop) = controls.take_keys(self)? {
                        return Ok(stop);
                    }
                }
                Wake::Timeout => {}
            }
            if self.time_is_up() {
                return Ok(Stop::TimeUp);
            }
            // Reached after a key too, so a held key can't put the check off.
            if Instant::now() < next_check {
                continue;
            }
            next_check = Instant::now() + interval;
            if let Some(stop) = check(controls)? {
                return Ok(stop);
            }
        }
    }
}

/// On macOS, an awake that isn't root runs itself as root, and exits like that one.
pub(crate) fn run(args: &Awake) -> Result<ExitCode, Error> {
    let platform = Platform::current().ok_or(Error::Unsupported)?;
    if !platform.has_permissions() {
        return front::run(true);
    }
    keep_awake_until_stop(platform, args).map(|()| ExitCode::SUCCESS)
}

fn keep_awake_until_stop(platform: Platform, args: &Awake) -> Result<(), Error> {
    // Listen for signals first, so a signal during setup stops awake the normal way.
    let signals = StopSignals::listen()?;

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
    // On Linux, only heat and the `--unplugged` count need the lid. macOS also turns the display
    // off.
    let has_lid = match platform {
        Platform::Linux if args.ignore_heat && args.unplugged.is_none() => false,
        Platform::MacOs | Platform::Linux => lid::exists(platform).map_err(Error::Lid)?,
    };
    let heat_plan = if args.ignore_heat {
        HeatPlan::Ignored
    } else if !has_lid {
        HeatPlan::NoLid
    } else {
        let heat = power::heat(platform).map_err(Error::Heat)?;
        let in_use = || display::in_use(platform).map_err(Error::InUse);
        let watch = HeatWatch::at_start(heat, args.hot, in_use)?;
        watch.map_or(HeatPlan::NoLimits, |watch| {
            watch.resume(args.lasted.hot);
            HeatPlan::Watched(watch)
        })
    };
    // Without a lid, the lid is never closed, so the count would never run.
    let unplugged = args.unplugged.filter(|_| has_lid).map(Unplugged::new);
    if let Some(unplugged) = &unplugged {
        unplugged.closed_on_battery.resume(args.lasted.unplugged);
    }
    let watch = Watch {
        platform,
        signals: &signals,
        deadline,
        drain: args.max_drain.map(Drain::new),
        unplugged,
        heat_plan,
        ignored_heat: Ignored::default(),
        args,
    };
    if let (_, Some(Stop::BatteryLow { charge, min })) = watch.battery()? {
        return Err(Error::BatteryLow { charge, min });
    }

    let lid = sleep::watch_lid(platform, has_lid).map_err(Error::Display)?;
    let mut block = match block_sleep(&watch)? {
        Start::Blocked(block) => block,
        Start::Stopped(stop) => {
            report(stop.tone(), format_args!("{stop} · sleep not disabled"));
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
    let mut controls = Controls::new(args);
    let stopped = keep_awake(&watch, &mut block, lid, &mut controls);
    let released = block.released();
    // Unblock sleep before anything else, even if waiting failed.
    let release = block.release();
    let ended = controls.end(stopped.as_ref().ok());
    if let Err(err) = release {
        match &stopped {
            Ok(stop) => report(stop.tone(), stop),
            Err(stopped) => report_error(stopped),
        }
        if let Err(ended) = &ended {
            report_error(ended);
        }
        return Err(err.into());
    }
    let stop = stopped?;
    let ran = span(started.elapsed());
    report(stop.tone(), format_args!("{stop} · ran {ran} · {released}"));
    ended
}

pub(crate) fn restore() -> Result<ExitCode, Error> {
    let platform = Platform::current().ok_or(Error::Unsupported)?;
    if !platform.has_permissions() {
        return front::run(false);
    }
    match platform {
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
    Ok(ExitCode::SUCCESS)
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
    if let Some(stop) = watch.until_ready(pending.as_fd(), || Ok(watch.power(None)?.1))? {
        return Ok(Start::Stopped(stop));
    }
    let inhibitor = pending.finish().map_err(|err| Error::Disable(err.into()))?;
    Ok(Start::Blocked(SleepBlock::Inhibit(inhibitor)))
}

/// Logind may take a while to grant the lock, so this reads the power status again. It reads the
/// heat after the start message, so a report that the computer is too hot follows it, unless a
/// check reported it while logind decided.
fn keep_awake(
    watch: &Watch<'_>,
    block: &mut SleepBlock,
    lid: Option<Lid>,
    controls: &mut Controls,
) -> Result<Stop, Error> {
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
            watch.drain.as_ref(),
            watch.unplugged_limit(),
            status,
            &watch.heat_plan,
            ends_at.as_deref(),
            controls.key_help().as_deref(),
        ),
    );
    let (tone, power) = describe_power(status);
    report(tone, power);
    if let Some(stop) = controls.start_display(watch)? {
        return Ok(stop);
    }
    if let Some(stop) = controls.report_resume(watch) {
        return Ok(stop);
    }
    // The lid watch hasn't looked for a display yet.
    if let Some(stop) = watch.heat(None)? {
        return Ok(stop);
    }
    watch_block(watch, block, lid, status.source, controls)
}

/// Lists what stops awake, one per line, such as:
///
/// ```text
/// awake 0.1.0 · sleep disabled · Ctrl-C to stop
/// stops  below 20% on battery
///        at 65%, 20% drained
///        after 5m too hot, no display
///        when overheating, no display
/// keys   d keeps the display on
/// ```
///
/// `ends_at` is the clock time of the `--timeout`. `keys` is what the display key does, if it
/// works.
fn start_message(
    args: &Awake,
    drain: Option<&Drain>,
    unplugged: Option<Duration>,
    status: PowerStatus,
    heat: &HeatPlan,
    ends_at: Option<&str>,
    keys: Option<&str>,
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
    if let Some(drain) = drain {
        let limit = drain.limit;
        if drain.start.get().is_none() {
            stops.push(format!("after {limit} drained"));
        } else if let Some(floor) = drain.floor(args.min_battery) {
            stops.push(format!("at {floor}, {limit} drained"));
        }
    }
    // The `--unplugged` count never runs on an unknown power source.
    if let Some(limit) = unplugged.filter(|_| status.source != Source::Unknown) {
        stops.push(format!(
            "after {} unplugged, lid closed",
            format_duration(limit)
        ));
    }
    let overheating = || "when overheating, no display".to_owned();
    let heat_note = match heat {
        HeatPlan::Watched(HeatWatch::TooHot {
            overheating: reported,
            ..
        }) => {
            stops.push(format!(
                "after {} too hot, no display",
                format_duration(args.hot)
            ));
            stops.extend(reported.then(overheating));
            None
        }
        HeatPlan::Watched(HeatWatch::OnlyOverheating) => {
            stops.push(overheating());
            Some("only overheating reported")
        }
        HeatPlan::Ignored => Some("ignored by --ignore-heat"),
        HeatPlan::NoLid => Some("not watched, no lid"),
        HeatPlan::NoLimits => Some("not watched, no thermal limits"),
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
    lines.extend(keys.map(|keys| format!("keys   {keys}")));
    lines.join("\n")
}

fn watch_block(
    watch: &Watch<'_>,
    block: &mut SleepBlock,
    mut lid: Option<Lid>,
    mut source: Source,
    controls: &mut Controls,
) -> Result<Stop, Error> {
    let interval = if lid.is_some() {
        LID_INTERVAL
    } else {
        CHECK_INTERVAL
    };
    let mut checked = Instant::now();
    watch.until_stop(interval, controls, |controls| {
        if let Some(lid) = &mut lid {
            watch_lid(lid, Look::WhenDue)?;
            watch.display_seen(lid);
        }
        if checked.elapsed() < CHECK_INTERVAL {
            return Ok(None);
        }
        checked = Instant::now();
        block.check().map_err(Error::check)?;
        let (status, stop) = watch.power(lid.as_mut())?;
        controls.check_display()?;
        let stop = stop.or_else(|| controls.report_resume(watch));
        if stop.is_none() && status.source != source {
            source = status.source;
            let (tone, change) = power_change(
                status,
                watch.args,
                watch.drain.as_ref(),
                watch.unplugged_limit(),
            );
            report(tone, change);
        }
        Ok(stop)
    })
}

fn report_reset() {
    report(Tone::Good, "hot count reset, display in use");
}

fn watch_lid(lid: &mut Lid, look: Look) -> Result<(), Error> {
    if lid.watch(look).map_err(Error::Display)? {
        report(Tone::Plain, "lid closed · display off");
    }
    Ok(())
}

/// `None` once the deadline has passed.
fn next_wait(deadline: Option<Instant>, interval: Duration) -> Option<Duration> {
    let Some(deadline) = deadline else {
        return Some(interval);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    (!left.is_zero()).then(|| left.min(interval))
}

/// Of the two battery limits, names the one that stops awake first.
fn power_change(
    status: PowerStatus,
    args: &Awake,
    drain: Option<&Drain>,
    unplugged: Option<Duration>,
) -> (Tone, String) {
    let (tone, power) = describe_power(status);
    if !status.source.may_drain() {
        return (tone, power);
    }
    let min = args.min_battery;
    let battery = match drain.and_then(|drain| drain.floor(min)) {
        Some(floor) => format!("at {floor}"),
        None => format!("below {min}"),
    };
    let unplugged = unplugged
        .filter(|_| status.source == Source::Battery)
        .map(|limit| format!(" or after {} lid closed", format_duration(limit)))
        .unwrap_or_default();
    (tone, format!("{power} · stops {battery}{unplugged}"))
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
    use super::heat::HotSpell;
    use super::*;
    use crate::cli::DisplayMode;
    use crate::power::percent;

    const STARTED: &str = concat!(
        "awake ",
        env!("CARGO_PKG_VERSION"),
        " · sleep disabled · Ctrl-C to stop"
    );

    #[test]
    fn a_passed_deadline_stops_before_blocking_sleep() -> anyhow::Result<()> {
        let signals = StopSignals::listen()?;
        let args = Awake {
            min_battery: percent(20)?,
            max_drain: None,
            timeout: Some(Duration::from_nanos(1)),
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: false,
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
        };
        let watch = Watch {
            // Blocking sleep on Linux needs `systemd-inhibit`, so it fails if this tries.
            platform: Platform::Linux,
            signals: &signals,
            deadline: Some(Instant::now()),
            drain: None,
            unplugged: None,
            heat_plan: HeatPlan::NoLimits,
            ignored_heat: Ignored::default(),
            args: &args,
        };
        assert!(matches!(block_sleep(&watch)?, Start::Stopped(Stop::TimeUp)));
        Ok(())
    }

    #[test]
    fn the_start_message_leaves_out_an_unplugged_limit_that_cant_apply() -> anyhow::Result<()> {
        let args = Awake {
            min_battery: percent(20)?,
            max_drain: None,
            timeout: None,
            unplugged: Some(Duration::from_mins(30)),
            hot: Duration::from_mins(10),
            ignore_heat: false,
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
        };
        let on = |source| PowerStatus {
            source,
            battery: None,
        };
        let too_hot = |overheating| {
            HeatPlan::Watched(HeatWatch::TooHot {
                spell: HotSpell::new(args.hot),
                overheating,
            })
        };
        let unplugged = args.unplugged;
        let stops = |unplugged, source, heat: HeatPlan| -> anyhow::Result<String> {
            let message = start_message(&args, None, unplugged, on(source), &heat, None, None);
            let stops = message
                .strip_prefix(&format!("{STARTED}\n"))
                .ok_or_else(|| anyhow::anyhow!("{message:?} doesn't start with {STARTED:?}"))?;
            Ok(stops.to_owned())
        };
        assert_eq!(
            stops(unplugged, Source::Ac, too_hot(true))?,
            "stops  below 20% on battery\n       after 30m unplugged, lid closed\n       \
             after 10m too hot, no display\n       when overheating, no display"
        );
        assert_eq!(
            stops(unplugged, Source::Unknown, HeatPlan::NoLimits)?,
            "stops  below 20% on battery\n\
             heat   not watched, no thermal limits"
        );
        // Heat never stops awake on a Mac without a lid, so awake doesn't read it.
        assert_eq!(
            stops(None, Source::Ac, HeatPlan::NoLid)?,
            "stops  below 20% on battery\nheat   not watched, no lid"
        );
        // With `--unplugged off`, there is no unplugged limit.
        assert_eq!(
            stops(None, Source::Battery, too_hot(true))?,
            "stops  below 20% on battery\n       after 10m too hot, no display\n       \
             when overheating, no display"
        );
        // Nothing reports overheating, so awake doesn't say that it stops then.
        assert_eq!(
            stops(unplugged, Source::Unknown, too_hot(false))?,
            "stops  below 20% on battery\n       after 10m too hot, no display"
        );
        assert_eq!(
            stops(
                unplugged,
                Source::Unknown,
                HeatPlan::Watched(HeatWatch::OnlyOverheating)
            )?,
            "stops  below 20% on battery\n       when overheating, no display\n\
             heat   only overheating reported"
        );
        Ok(())
    }

    #[test]
    fn the_start_message_names_the_timeout_and_ignored_heat() -> anyhow::Result<()> {
        let args = Awake {
            min_battery: percent(20)?,
            max_drain: None,
            timeout: Some(Duration::from_mins(150)),
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: true,
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
        };
        let status = PowerStatus {
            source: Source::Ac,
            battery: None,
        };
        assert_eq!(
            start_message(
                &args,
                None,
                None,
                status,
                &HeatPlan::Ignored,
                Some("23:40:03"),
                Some("d keeps the display on")
            ),
            format!(
                "{STARTED}\nstops  at 23:40:03, after 2h 30m\n       below 20% on battery\n\
                 heat   ignored by --ignore-heat\nkeys   d keeps the display on"
            )
        );
        Ok(())
    }

    fn on_battery(charge: u8) -> anyhow::Result<PowerStatus> {
        Ok(PowerStatus {
            source: Source::Battery,
            battery: Some(percent(charge)?),
        })
    }

    #[test]
    fn stops_once_the_battery_has_lost_the_limit_since_the_start() -> anyhow::Result<()> {
        let drain = Drain::new(percent(20)?);
        let stop_at = |status| drain.update(status).map(|stop| stop.to_string());
        let on_ac = |charge| -> anyhow::Result<PowerStatus> {
            Ok(PowerStatus {
                source: Source::Ac,
                battery: Some(percent(charge)?),
            })
        };
        // Without a charge, there is no start yet.
        let no_charge = PowerStatus {
            source: Source::Ac,
            battery: None,
        };
        assert_eq!(stop_at(no_charge), None);
        assert_eq!(drain.floor(percent(20)?), None);

        assert_eq!(stop_at(on_ac(85)?), None);
        assert_eq!(drain.floor(percent(20)?), Some(percent(65)?));
        // Charging doesn't raise the start.
        assert_eq!(stop_at(on_ac(100)?), None);
        assert_eq!(stop_at(on_battery(66)?), None);
        assert_eq!(
            stop_at(on_battery(65)?),
            Some("battery 65%, 20% drained".to_owned())
        );
        assert_eq!(
            stop_at(on_battery(60)?),
            Some("battery 60%, 25% drained".to_owned())
        );
        // The battery doesn't drain on AC power.
        assert_eq!(stop_at(on_ac(60)?), None);
        Ok(())
    }

    #[test]
    fn the_drain_limit_has_no_floor_below_the_battery_limit() -> anyhow::Result<()> {
        for (start, min, floor) in [(85, 20, Some(65)), (40, 20, Some(20)), (39, 20, None)] {
            let drain = Drain::new(percent(20)?);
            assert!(drain.update(on_battery(start)?).is_none());
            assert_eq!(
                drain.floor(percent(min)?),
                floor.map(percent).transpose()?,
                "{start}"
            );
        }
        Ok(())
    }

    #[test]
    fn the_start_message_names_a_drain_limit_that_can_apply() -> anyhow::Result<()> {
        let args = Awake {
            min_battery: percent(20)?,
            max_drain: Some(percent(20)?),
            timeout: None,
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: true,
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
        };
        let stops = |start: Option<u8>| -> anyhow::Result<String> {
            let drain = Drain::new(percent(20)?);
            let status = match start {
                Some(charge) => on_battery(charge)?,
                None => PowerStatus {
                    source: Source::Ac,
                    battery: None,
                },
            };
            assert!(drain.update(status).is_none());
            let heat = HeatPlan::Ignored;
            Ok(start_message(
                &args,
                Some(&drain),
                None,
                status,
                &heat,
                None,
                None,
            ))
        };
        let heat = "heat   ignored by --ignore-heat";
        assert_eq!(
            stops(Some(85))?,
            format!(
                "{STARTED}\nstops  below 20% on battery\n       \
                 at 65%, 20% drained\n{heat}"
            )
        );
        // The battery limit stops awake first.
        assert_eq!(
            stops(Some(30))?,
            format!("{STARTED}\nstops  below 20% on battery\n{heat}")
        );
        // No battery has reported a charge yet.
        assert_eq!(
            stops(None)?,
            format!(
                "{STARTED}\nstops  below 20% on battery\n       \
                 after 20% drained\n{heat}"
            )
        );
        Ok(())
    }

    #[test]
    fn a_change_to_battery_power_names_the_battery_limit_that_stops_first() -> anyhow::Result<()> {
        let args = Awake {
            min_battery: percent(20)?,
            max_drain: Some(percent(20)?),
            timeout: None,
            unplugged: Some(Duration::from_mins(30)),
            hot: Duration::from_mins(5),
            ignore_heat: false,
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
        };
        let change = |start, drain: Option<&Drain>| -> anyhow::Result<String> {
            let status = on_battery(start)?;
            if let Some(drain) = drain {
                assert!(drain.update(status).is_none());
            }
            Ok(power_change(status, &args, drain, args.unplugged).1)
        };
        let drain = || -> anyhow::Result<Drain> { Ok(Drain::new(percent(20)?)) };
        assert_eq!(
            change(85, Some(&drain()?))?,
            "on battery power, 85% · stops at 65% or after 30m lid closed"
        );
        assert_eq!(
            change(30, Some(&drain()?))?,
            "on battery power, 30% · stops below 20% or after 30m lid closed"
        );
        assert_eq!(
            change(85, None)?,
            "on battery power, 85% · stops below 20% or after 30m lid closed"
        );
        Ok(())
    }

    #[test]
    fn a_resumed_awake_stops_at_the_same_charge() -> anyhow::Result<()> {
        let min = percent(20)?;
        let drain = Drain::new(percent(20)?);
        // No battery has reported a charge yet, so the drain still counts from the first one.
        assert_eq!(drain.resumed(min), (min, Some(percent(20)?)));
        // awake stops at 65%, whatever the charge is when it is resumed.
        for charge in [85, 79, 90, 70] {
            assert!(drain.update(on_battery(charge)?).is_none(), "{charge}");
            assert_eq!(drain.resumed(min), (percent(66)?, None), "{charge}");
        }
        assert!(drain.update(on_battery(66)?).is_none());
        assert!(drain.update(on_battery(65)?).is_some());
        assert!(on_battery(66)?.below(percent(66)?).is_none());
        assert!(on_battery(65)?.below(percent(66)?).is_some());

        // `--min-battery` stops awake first, or the battery can't drain this much.
        for (start, limit) in [(39, 20), (30, 20), (15, 20)] {
            let drain = Drain::new(percent(limit)?);
            assert!(drain.update(on_battery(start)?).is_none(), "{start}");
            assert_eq!(drain.resumed(min), (min, None), "{start}");
        }
        // The drain limit stops awake at 20%, and `--min-battery` below 20%.
        let drain = Drain::new(percent(20)?);
        assert!(drain.update(on_battery(40)?).is_none());
        assert_eq!(drain.resumed(min), (percent(21)?, None));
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
    fn a_resumed_awake_carries_on_the_unplugged_count() -> anyhow::Result<()> {
        let start = Instant::now();
        let after = |minutes| {
            start
                .checked_add(Duration::from_mins(minutes))
                .ok_or_else(|| anyhow::anyhow!("{minutes} minutes overflow"))
        };
        let resumed = || {
            let unplugged = Unplugged::new(Duration::from_hours(1));
            unplugged.closed_on_battery.resume(Duration::from_mins(50));
            unplugged
        };
        let stop_at = |unplugged: &Unplugged, source, minutes| -> anyhow::Result<bool> {
            let stop = unplugged.update(source, || Ok(true), after(minutes)?)?;
            Ok(stop.is_some())
        };
        let lasted = |unplugged: &Unplugged, minutes| -> anyhow::Result<Option<Duration>> {
            Ok(unplugged.closed_on_battery.lasted(after(minutes)?))
        };

        let unplugged = resumed();
        assert_eq!(lasted(&unplugged, 0)?, Some(Duration::from_mins(50)));
        assert!(!stop_at(&unplugged, Source::Battery, 0)?);
        assert!(!stop_at(&unplugged, Source::Battery, 9)?);
        assert_eq!(lasted(&unplugged, 9)?, Some(Duration::from_mins(59)));
        assert!(stop_at(&unplugged, Source::Battery, 10)?);

        // The computer was plugged in while awake was gone, so the count starts over.
        let unplugged = resumed();
        assert!(!stop_at(&unplugged, Source::Ac, 0)?);
        assert_eq!(lasted(&unplugged, 0)?, None);
        assert!(!stop_at(&unplugged, Source::Battery, 5)?);
        assert!(!stop_at(&unplugged, Source::Battery, 64)?);
        assert!(stop_at(&unplugged, Source::Battery, 65)?);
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
