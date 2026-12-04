use std::ffi::OsString;
use std::time::Duration;

use clap::Parser;

use crate::power::{InvalidPercent, Percent};

/// Keep the computer awake, even with the lid closed.
///
/// awake stops and re-enables sleep on Ctrl-C, Ctrl-\, Ctrl-Z, SIGTTIN, SIGTERM, SIGHUP, SIGUSR1,
/// SIGUSR2 or SIGALRM, and at the limits below. It checks the limits every 30 seconds.
///
/// Closing the terminal stops awake, even under nohup. To keep it running, start it in tmux or
/// screen.
///
/// Press d to keep the display on, and again to let it sleep.
///
/// On macOS, run awake with sudo. If awake is killed, a guard process re-enables sleep. If the
/// guard is killed too, run sudo awake --restore.
///
/// On Linux, awake holds a systemd-logind lock that ends when it exits. Over SSH, run sudo awake.
#[derive(Debug, Parser)]
#[command(name = "awake", version)]
struct Cli {
    /// Stop below this charge on battery power. awake won't start below it.
    #[arg(
        short = 'b',
        long,
        value_name = "PERCENT",
        default_value = "20",
        value_parser = parse_percent
    )]
    min_battery: Percent,

    /// Stop once the battery has drained this much since awake started, or "off" for no limit.
    ///
    /// With 20, an awake that starts at 85% stops at 65%. Charging doesn't restart the count.
    #[arg(
        short = 'd',
        long,
        value_name = "PERCENT",
        default_value = "20",
        value_parser = parse_max_drain
    )]
    // clap treats a plain `Option` as optional, so the full path lets `parse_max_drain` return
    // `None` for `off`.
    max_drain: ::std::option::Option<Percent>,

    /// Stop after this long, such as 45m or 2h30m.
    #[arg(short, long, value_name = "DURATION", value_parser = parse_duration)]
    timeout: Option<Duration>,

    /// Stop after this long on battery power with the lid closed, or "off" for no limit.
    ///
    /// Plugging in or opening the lid restarts the count.
    #[arg(
        short,
        long,
        value_name = "DURATION",
        default_value = "30m",
        value_parser = parse_unplugged
    )]
    // As for `max_drain`.
    unplugged: ::std::option::Option<Duration>,

    /// Stop after the computer has been too hot for this long, or at once when it overheats,
    /// while no display is in use.
    ///
    /// A display is in use while the lid is open, or while an external display is connected, even
    /// asleep. A computer without a lid counts as open, so heat never stops awake there.
    #[arg(
        long,
        value_name = "DURATION",
        default_value = "5m",
        value_parser = parse_duration,
        conflicts_with = "ignore_heat"
    )]
    hot: Duration,

    /// Keep running when the computer gets too hot or overheats.
    #[arg(long)]
    ignore_heat: bool,

    /// Keep the display on too, or fail. Press d while awake runs to switch.
    #[arg(long)]
    display: bool,

    /// Re-enable sleep after awake was killed. Only macOS needs it.
    #[arg(
        long,
        conflicts_with_all = [
            "min_battery",
            "max_drain",
            "timeout",
            "unplugged",
            "hot",
            "ignore_heat",
            "display"
        ]
    )]
    restore: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Run {
    Awake(Awake),
    Restore,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Awake {
    /// At least 1%.
    pub(crate) min_battery: Percent,
    /// At least 1%, or `None` for `off`.
    pub(crate) max_drain: Option<Percent>,
    /// Longer than zero.
    pub(crate) timeout: Option<Duration>,
    /// Longer than zero, or `None` for `off`.
    pub(crate) unplugged: Option<Duration>,
    /// Longer than zero.
    pub(crate) hot: Duration,
    pub(crate) ignore_heat: bool,
    /// Whether the display stays on at the start.
    pub(crate) display: bool,
}

/// The first of `args` is the program name. `--help` and `--version` are errors too.
pub(crate) fn parse<I, T>(args: I) -> Result<Run, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    if cli.restore {
        return Ok(Run::Restore);
    }
    Ok(Run::Awake(Awake {
        min_battery: cli.min_battery,
        max_drain: cli.max_drain,
        timeout: cli.timeout,
        unplugged: cli.unplugged,
        hot: cli.hot,
        ignore_heat: cli.ignore_heat,
        display: cli.display,
    }))
}

/// Rejects 0. A `--min-battery` of 0 would never stop awake, and a `--max-drain` of 0 would stop
/// it at once.
fn parse_percent(s: &str) -> Result<Percent, String> {
    let percent: Percent = s.parse().map_err(|err: InvalidPercent| err.to_string())?;
    if percent.get() == 0 {
        return Err("the limit must be at least 1%".to_owned());
    }
    Ok(percent)
}

fn parse_max_drain(s: &str) -> Result<Option<Percent>, String> {
    if s == "off" {
        return Ok(None);
    }
    parse_percent(s).map(Some)
}

fn parse_unplugged(s: &str) -> Result<Option<Duration>, String> {
    if s == "off" {
        return Ok(None);
    }
    parse_duration(s).map(Some)
}

fn parse_duration(s: &str) -> Result<Duration, String> {
    let duration = humantime::parse_duration(s).map_err(|err| err.to_string())?;
    if duration.is_zero() {
        return Err("the duration must be longer than zero".to_owned());
    }
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;
    use clap::error::ErrorKind;

    use super::*;
    use crate::power::percent;

    fn parse_ok(args: &[&str]) -> anyhow::Result<Run> {
        Ok(parse(std::iter::once("awake").chain(args.iter().copied()))?)
    }

    fn parse_err(args: &[&str]) -> anyhow::Result<clap::Error> {
        match parse(std::iter::once("awake").chain(args.iter().copied())) {
            Ok(run) => anyhow::bail!("{args:?} parsed as {run:?}"),
            Err(err) => Ok(err),
        }
    }

    fn awake(min_battery: u8, timeout: Option<Duration>) -> anyhow::Result<Run> {
        Ok(Run::Awake(Awake {
            min_battery: percent(min_battery)?,
            max_drain: Some(percent(20)?),
            timeout,
            unplugged: Some(Duration::from_mins(30)),
            hot: Duration::from_mins(5),
            ignore_heat: false,
            display: false,
        }))
    }

    #[test]
    fn clap_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn defaults_to_a_battery_a_drain_an_unplugged_and_a_hot_limit() -> anyhow::Result<()> {
        assert_eq!(parse_ok(&[])?, awake(20, None)?);
        Ok(())
    }

    #[test]
    fn battery_and_time_limits_together() -> anyhow::Result<()> {
        let expected = awake(35, Some(Duration::from_mins(150)))?;
        assert_eq!(
            parse_ok(&["--min-battery", "35", "--timeout", "2h 30m"])?,
            expected
        );
        assert_eq!(parse_ok(&["-b", "35%", "-t", "2h30m"])?, expected);
        assert_eq!(
            parse_ok(&["-t", "45m"])?,
            awake(20, Some(Duration::from_mins(45)))?
        );
        Ok(())
    }

    #[test]
    fn rejects_bad_limits() -> anyhow::Result<()> {
        for args in [
            &["-b", "0"][..],
            &["-b", "101"],
            &["-b", "half"],
            &["-d", "0"],
            &["-d", "101"],
            &["-d", "never"],
            &["-t", "0s"],
            &["-t", "90"],
            &["-t", "soon"],
            &["-u", "0s"],
            &["-u", "90"],
            &["-u", "never"],
            &["--hot", "0s"],
            &["--hot", "90"],
            &["--hot", "off"],
        ] {
            let err = parse_err(args)?;
            assert_eq!(err.kind(), ErrorKind::ValueValidation, "{args:?}");
            assert_ne!(err.exit_code(), 0);
        }
        Ok(())
    }

    #[test]
    fn an_unplugged_limit() -> anyhow::Result<()> {
        let expected = Run::Awake(Awake {
            min_battery: percent(20)?,
            max_drain: Some(percent(20)?),
            timeout: None,
            unplugged: Some(Duration::from_hours(1)),
            hot: Duration::from_mins(5),
            ignore_heat: false,
            display: false,
        });
        assert_eq!(parse_ok(&["--unplugged", "1h"])?, expected);
        assert_eq!(parse_ok(&["-u", "60m"])?, expected);
        let off = Run::Awake(Awake {
            min_battery: percent(20)?,
            max_drain: Some(percent(20)?),
            timeout: None,
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: false,
            display: false,
        });
        assert_eq!(parse_ok(&["-u", "off"])?, off);
        Ok(())
    }

    #[test]
    fn a_drain_limit() -> anyhow::Result<()> {
        for (args, max_drain) in [
            (&["--max-drain", "35"][..], Some(percent(35)?)),
            (&["-d", "35%"], Some(percent(35)?)),
            (&["-d", "off"], None),
        ] {
            let Run::Awake(awake) = parse_ok(args)? else {
                anyhow::bail!("expected Run::Awake");
            };
            assert_eq!(awake.max_drain, max_drain, "{args:?}");
        }
        Ok(())
    }

    #[test]
    fn restore_takes_no_limits() -> anyhow::Result<()> {
        assert_eq!(parse_ok(&["--restore"])?, Run::Restore);
        let err = parse_err(&["--restore", "-t", "1h"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        let err = parse_err(&["--restore", "-b", "50"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        let err = parse_err(&["--restore", "-d", "50"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        let err = parse_err(&["--restore", "-u", "1h"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        let err = parse_err(&["--restore", "--hot", "10m"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        let err = parse_err(&["--restore", "--ignore-heat"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        Ok(())
    }

    #[test]
    fn a_hot_limit() -> anyhow::Result<()> {
        let Run::Awake(awake) = parse_ok(&["--hot", "10m"])? else {
            anyhow::bail!("expected Run::Awake");
        };
        assert_eq!(awake.hot, Duration::from_mins(10));
        // Nothing would count the time if heat doesn't stop awake.
        let err = parse_err(&["--hot", "10m", "--ignore-heat"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        Ok(())
    }

    #[test]
    fn keeping_the_display_on() -> anyhow::Result<()> {
        let Run::Awake(awake) = parse_ok(&["--display"])? else {
            anyhow::bail!("expected Run::Awake");
        };
        assert!(awake.display);
        let err = parse_err(&["--restore", "--display"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        Ok(())
    }

    #[test]
    fn ignoring_heat() -> anyhow::Result<()> {
        let Run::Awake(awake) = parse_ok(&["--ignore-heat"])? else {
            anyhow::bail!("expected Run::Awake");
        };
        assert!(awake.ignore_heat);
        Ok(())
    }
}
