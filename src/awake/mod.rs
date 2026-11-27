//! The foreground run: block sleep, wait for a reason to stop, then unblock sleep.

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

/// How often to check the battery, the heat and the block.
const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// How often to look at the lid on a Mac, so the display turns off soon after it closes.
const LID_INTERVAL: Duration = Duration::from_secs(5);

/// Why awake stopped without an error.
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
    Hot,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal => f.write_str("stopped"),
            Self::TimeUp => f.write_str("time is up"),
            Self::BatteryLow { charge, min } => write!(f, "battery at {charge}, below {min}"),
            Self::Unplugged(limit) => write!(f, "unplugged for {}", format_duration(*limit)),
            Self::Hot => f.write_str("the computer is too hot"),
        }
    }
}

/// Tracks time on battery power for `--unplugged`.
#[derive(Debug)]
struct Unplugged {
    limit: Duration,
    /// When the count started, or `None` when the last check didn't find battery power.
    since: Cell<Option<Instant>>,
}

impl Unplugged {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            since: Cell::new(None),
        }
    }

    /// Records `source` at `now`, and returns the stop once the computer has run on battery power
    /// for `limit`. An unknown source restarts the count, because the computer may be plugged in.
    fn update(&self, source: Source, now: Instant) -> Option<Stop> {
        if source != Source::Battery {
            self.since.set(None);
            return None;
        }
        let since = self.since.get().unwrap_or(now);
        self.since.set(Some(since));
        (now.saturating_duration_since(since) >= self.limit).then_some(Stop::Unplugged(self.limit))
    }
}

/// How [`block_sleep`] ended.
#[derive(Debug)]
enum Start {
    Blocked(SleepBlock),
    /// A stop came before sleep was blocked.
    Stopped(Stop),
}

#[derive(Debug)]
struct Watch<'a> {
    platform: Platform,
    signals: &'a StopSignals,
    deadline: Option<Instant>,
    /// In `Watch`, so the count also runs while logind decides.
    unplugged: Option<Unplugged>,
    /// Whether to stop when the computer gets too hot.
    heat: bool,
    args: &'a Awake,
}

impl Watch<'_> {
    /// Reads the power status, and the stop if the battery is below its limit or has drained for
    /// `--unplugged`.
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

    /// Like [`battery`](Self::battery), but also stops if the computer is too hot.
    fn power(&self) -> Result<(PowerStatus, Option<Stop>), Error> {
        let (status, stop) = self.battery()?;
        if stop.is_some() || !self.heat {
            return Ok((status, stop));
        }
        let heat = power::heat(self.platform).map_err(Error::Heat)?;
        Ok((status, heat_stop(heat)?))
    }

    fn time_is_up(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| deadline <= Instant::now())
    }

    /// Waits until `ready` is readable, which returns `None`, or for a stop. Every
    /// [`CHECK_INTERVAL`], runs `check`, which can stop awake too.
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

    /// Waits for a stop. Every `interval`, runs `check`, which can stop awake too.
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
    let heat = !args.ignore_heat && checks_heat(platform)?;
    let watch = Watch {
        platform,
        signals: &signals,
        deadline,
        unplugged: args.unplugged.map(Unplugged::new),
        heat,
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
        stop @ (Stop::TimeUp | Stop::BatteryLow { .. } | Stop::Unplugged(_) | Stop::Hot) => {
            report(format_args!("{stop}, {released}"));
        }
    }
    Ok(())
}

/// The stop for a `heat` read after start. Fails if the reading is gone, because awake said it
/// stops when too hot.
fn heat_stop(heat: Heat) -> Result<Option<Stop>, Error> {
    match heat {
        Heat::Normal => Ok(None),
        Heat::Hot => Ok(Some(Stop::Hot)),
        Heat::Unknown => Err(Error::HeatLost),
    }
}

/// Whether awake can stop when the computer gets too hot. Fails if it already is.
fn checks_heat(platform: Platform) -> Result<bool, Error> {
    match power::heat(platform).map_err(Error::Heat)? {
        Heat::Normal => Ok(true),
        Heat::Hot => Err(Error::TooHot),
        Heat::Unknown => {
            report("this computer reports no thermal limits, so heat doesn't stop awake");
            Ok(false)
        }
    }
}

/// Re-enables sleep after awake was killed before it could. Only macOS needs this.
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

/// Blocks sleep. On Linux, waits for logind's answer, unless a stop comes first.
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

/// Reports the start and waits. Logind may take a while to grant the lock, so this reads the
/// power status again first.
fn keep_awake(watch: &Watch<'_>, block: &mut SleepBlock, lid: Option<Lid>) -> Result<Stop, Error> {
    let (status, low) = watch.power()?;
    if let Some(stop) = low {
        return Ok(stop);
    }
    report(start_message(watch.args, status, watch.heat));
    report(describe_power(status));
    watch_block(watch, block, lid, status.source)
}

fn start_message(args: &Awake, status: PowerStatus, heat: bool) -> String {
    let (duration, sooner) = match args.timeout {
        Some(timeout) => (format!(" for {}", format_duration(timeout)), " sooner"),
        None => (String::new(), ""),
    };
    let low = format!("below {} on battery power", args.min_battery);
    // The `--unplugged` count never runs on an unknown power source.
    let unplugged = unplugged_stop(args).filter(|_| status.source != Source::Unknown);
    let hot = heat.then_some("when too hot");
    let stops = match (unplugged.as_deref(), hot) {
        (None, None) => format!("on Ctrl-C or {low}"),
        (Some(last), None) | (None, Some(last)) => format!("on Ctrl-C, {low}, or {last}"),
        (Some(unplugged), Some(hot)) => format!("on Ctrl-C, {low}, {unplugged}, or {hot}"),
    };
    format!("sleep disabled{duration}. Stops{sooner} {stops}")
}

/// Waits for a stop. Every [`CHECK_INTERVAL`], also checks that sleep is still blocked, and
/// reports power source changes. On a Mac with a lid, every [`LID_INTERVAL`], turns the display
/// off if the lid is closed.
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

/// How long to wait before the next check, at most `interval`. `None` once the deadline has
/// passed.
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
    use crate::power::percent;

    #[test]
    fn a_passed_deadline_stops_before_blocking_sleep() -> anyhow::Result<()> {
        let signals = StopSignals::listen()?;
        let args = Awake {
            min_battery: percent(20)?,
            timeout: Some(Duration::from_nanos(1)),
            unplugged: None,
            ignore_heat: false,
        };
        let watch = Watch {
            // Blocking sleep on Linux needs `systemd-inhibit`, so it fails if this tries.
            platform: Platform::Linux,
            signals: &signals,
            deadline: Some(Instant::now()),
            unplugged: None,
            heat: false,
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
            ignore_heat: false,
        };
        let on = |source| PowerStatus {
            source,
            battery: None,
        };
        assert_eq!(
            start_message(&args, on(Source::Ac), false),
            "sleep disabled. Stops on Ctrl-C, below 20% on battery power, or after 30m unplugged"
        );
        assert_eq!(
            start_message(&args, on(Source::Unknown), false),
            "sleep disabled. Stops on Ctrl-C or below 20% on battery power"
        );
        assert_eq!(
            start_message(&args, on(Source::Ac), true),
            "sleep disabled. Stops on Ctrl-C, below 20% on battery power, after 30m unplugged, or \
             when too hot"
        );
        Ok(())
    }

    #[test]
    fn a_lost_heat_reading_fails() -> anyhow::Result<()> {
        assert!(heat_stop(Heat::Normal)?.is_none());
        assert!(matches!(heat_stop(Heat::Hot)?, Some(Stop::Hot)));
        assert!(matches!(heat_stop(Heat::Unknown), Err(Error::HeatLost)));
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
