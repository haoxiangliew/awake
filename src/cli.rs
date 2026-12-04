use std::ffi::OsString;
use std::time::Duration;

use clap::Parser;

use crate::power::{InvalidPercent, Percent};

const DEFAULT_HOT: &str = "5m";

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
/// In a terminal that resumes programs, such as Rex, awake comes back after the terminal restarts.
///
/// On macOS, awake runs as root through sudo, which asks for your password. If awake is killed, a
/// guard process re-enables sleep. If the guard is killed too, run awake --restore.
///
/// On Linux, awake holds a systemd-logind lock that ends when it exits. Over SSH, run sudo awake.
#[derive(Debug, Parser)]
#[command(name = "awake", version)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each one is a flag of the command line"
)]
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
        default_value = DEFAULT_HOT,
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

    /// Carry on an awake that the terminal ended. Terminals that resume programs run this.
    #[arg(
        long,
        value_name = "STATE",
        value_parser = parse_resume,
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
    resume: Option<Awake>,

    /// Write the resume state to stdout. awake passes this to the awake it runs as root.
    #[arg(long, hide = true)]
    report_state: bool,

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
            "display",
            "resume"
        ]
    )]
    restore: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Run {
    Awake(Awake),
    Restore,
}

// clap needs `Clone` for the value of `--resume`.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    pub(crate) display: DisplayMode,
    /// Whether the awake that started this one reports how to resume it.
    pub(crate) report_state: bool,
    pub(crate) lasted: Lasted,
}

/// Whether the display stays on at the start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayMode {
    Off,
    /// The display key had turned it on when awake was resumed. A display that can't stay on is
    /// only a warning.
    On,
    /// `--display`. awake fails if the display can't stay on.
    Required,
}

/// How long the `--unplugged` and `--hot` counts had run when awake was resumed, so a resume
/// doesn't start them over. Zero for a count that didn't run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Lasted {
    pub(crate) unplugged: Duration,
    pub(crate) hot: Duration,
}

impl Awake {
    /// The `--resume` value for these limits, such as `b66_doff_t3960_u1800_h300_soff`. It holds
    /// only letters, digits and `_`, so a terminal can match it as one ID. Durations are in
    /// whole seconds, which keeps it within 128 characters.
    pub(crate) fn resume_state(&self) -> String {
        let seconds = |duration: Duration| whole_seconds(duration).to_string();
        let or_off = |value: Option<String>| value.unwrap_or_else(|| "off".to_owned());
        let lasted = |key: char, lasted: Duration| {
            (!lasted.is_zero()).then(|| format!("{key}{}", seconds(lasted)))
        };
        let max_drain = self.max_drain.map(|limit| limit.get().to_string());
        let hot = (!self.ignore_heat).then(|| seconds(self.hot));
        let display = match self.display {
            DisplayMode::Off => "off",
            DisplayMode::On => "on",
            DisplayMode::Required => "must",
        };
        let mut fields = vec![
            format!("b{}", self.min_battery.get()),
            format!("d{}", or_off(max_drain)),
        ];
        fields.extend(self.timeout.map(|timeout| format!("t{}", seconds(timeout))));
        fields.push(format!("u{}", or_off(self.unplugged.map(seconds))));
        fields.extend(lasted('U', self.lasted.unplugged));
        fields.push(format!("h{}", or_off(hot)));
        fields.extend(lasted('H', self.lasted.hot));
        fields.push(format!("s{display}"));
        fields.join("_")
    }
}

/// Rounds up, so a limit is never zero.
fn whole_seconds(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0))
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
    let report_state = cli.report_state;
    if let Some(awake) = cli.resume {
        return Ok(Run::Awake(Awake {
            report_state,
            ..awake
        }));
    }
    Ok(Run::Awake(Awake {
        min_battery: cli.min_battery,
        max_drain: cli.max_drain,
        timeout: cli.timeout,
        unplugged: cli.unplugged,
        hot: cli.hot,
        ignore_heat: cli.ignore_heat,
        display: if cli.display {
            DisplayMode::Required
        } else {
            DisplayMode::Off
        },
        report_state,
        lasted: Lasted::default(),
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

/// Reads what [`Awake::resume_state`] wrote. Each field is a letter and a value. The timeout and
/// the counts that had run may be missing.
fn parse_resume(state: &str) -> Result<Awake, String> {
    let [
        mut battery,
        mut drain,
        mut timeout,
        mut unplugged,
        mut unplugged_lasted,
        mut hot,
        mut hot_lasted,
        mut display,
    ] = [None; 8];
    for field in state.split('_') {
        let mut chars = field.chars();
        let value = match chars.next() {
            Some('b') => &mut battery,
            Some('d') => &mut drain,
            Some('t') => &mut timeout,
            Some('u') => &mut unplugged,
            Some('U') => &mut unplugged_lasted,
            Some('h') => &mut hot,
            Some('H') => &mut hot_lasted,
            Some('s') => &mut display,
            Some(_) | None => return Err(format!("unknown field {field:?}")),
        };
        if value.replace(chars.as_str()).is_some() {
            return Err(format!("field {field:?} repeats"));
        }
    }
    let ignore_heat = hot == Some("off");
    let hot = match hot {
        Some("off") => parse_duration(DEFAULT_HOT)?,
        hot => resume_field('h', hot, parse_seconds)?,
    };
    let optional = |key: char, value: Option<&str>| {
        value
            .map(|value| resume_field(key, Some(value), parse_seconds))
            .transpose()
    };
    Ok(Awake {
        min_battery: resume_field('b', battery, parse_percent)?,
        max_drain: resume_field('d', drain, parse_max_drain)?,
        timeout: optional('t', timeout)?,
        unplugged: resume_field('u', unplugged, |unplugged| match unplugged {
            "off" => Ok(None),
            limit => parse_seconds(limit).map(Some),
        })?,
        hot,
        ignore_heat,
        display: resume_field('s', display, |display| match display {
            "off" => Ok(DisplayMode::Off),
            "on" => Ok(DisplayMode::On),
            "must" => Ok(DisplayMode::Required),
            _ => Err("must be off, on or must".to_owned()),
        })?,
        report_state: false,
        lasted: Lasted {
            unplugged: optional('U', unplugged_lasted)?.unwrap_or_default(),
            hot: optional('H', hot_lasted)?.unwrap_or_default(),
        },
    })
}

fn parse_seconds(s: &str) -> Result<Duration, String> {
    match s.parse() {
        Ok(0) => Err("the duration must be longer than zero".to_owned()),
        Ok(seconds) => Ok(Duration::from_secs(seconds)),
        Err(_) => Err(format!("{s:?} is not a number of seconds")),
    }
}

fn resume_field<T>(
    key: char,
    value: Option<&str>,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Result<T, String> {
    let value = value.ok_or_else(|| format!("no \"{key}\" field"))?;
    parse(value).map_err(|err| format!("field \"{key}\": {err}"))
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
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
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
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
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
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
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
        let err = parse_err(&["--restore", "--resume", "b20_d20_u1800_h300_soff"])?;
        assert_eq!(err.kind(), ErrorKind::ArgumentConflict);
        Ok(())
    }

    #[test]
    fn resume_reads_back_the_limits_it_was_given() -> anyhow::Result<()> {
        let limits = Awake {
            min_battery: percent(66)?,
            max_drain: None,
            timeout: Some(Duration::from_mins(66)),
            unplugged: Some(Duration::from_mins(30)),
            hot: Duration::from_secs(90),
            ignore_heat: false,
            display: DisplayMode::On,
            report_state: false,
            lasted: Lasted {
                unplugged: Duration::from_mins(29),
                hot: Duration::from_mins(1),
            },
        };
        let state = "b66_doff_t3960_u1800_U1740_h90_H60_son";
        assert_eq!(limits.resume_state(), state);
        assert_eq!(parse_ok(&["--resume", state])?, Run::Awake(limits));

        let limits = Awake {
            min_battery: percent(100)?,
            max_drain: Some(percent(5)?),
            timeout: None,
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: true,
            display: DisplayMode::Required,
            report_state: false,
            lasted: Lasted::default(),
        };
        let state = "b100_d5_uoff_hoff_smust";
        assert_eq!(limits.resume_state(), state);
        assert_eq!(parse_ok(&["--resume", state])?, Run::Awake(limits));
        // The fields may come in any order.
        assert_eq!(
            parse_ok(&["--resume", "soff_hoff_uoff_d20_b20"])?,
            parse_ok(&["-u", "off", "--ignore-heat"])?
        );
        Ok(())
    }

    #[test]
    fn a_resume_state_is_one_id_of_at_most_128_characters() -> anyhow::Result<()> {
        let longest = Awake {
            min_battery: percent(100)?,
            max_drain: Some(percent(100)?),
            timeout: Some(Duration::MAX),
            unplugged: Some(Duration::MAX),
            hot: Duration::MAX,
            ignore_heat: false,
            display: DisplayMode::Required,
            report_state: false,
            lasted: Lasted {
                unplugged: Duration::MAX,
                hot: Duration::MAX,
            },
        };
        let state = longest.resume_state();
        assert!(state.len() <= 128, "{state}");
        assert!(
            state
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "{state}"
        );
        let Run::Awake(read) = parse_ok(&["--resume", &state])? else {
            anyhow::bail!("expected Run::Awake");
        };
        assert_eq!(read.hot, Duration::from_secs(u64::MAX));
        Ok(())
    }

    #[test]
    fn a_resume_state_rounds_a_limit_up_to_whole_seconds() -> anyhow::Result<()> {
        let limits = |hot| -> anyhow::Result<Awake> {
            Ok(Awake {
                min_battery: percent(20)?,
                max_drain: Some(percent(20)?),
                timeout: None,
                unplugged: Some(hot),
                hot,
                ignore_heat: false,
                display: DisplayMode::Off,
                report_state: false,
                lasted: Lasted::default(),
            })
        };
        for (hot, seconds) in [
            (Duration::from_millis(1), 1),
            (Duration::from_millis(1500), 2),
            (Duration::from_secs(300), 300),
        ] {
            let state = limits(hot)?.resume_state();
            assert_eq!(state, format!("b20_d20_u{seconds}_h{seconds}_soff"));
            assert_eq!(
                parse_ok(&["--resume", &state])?,
                Run::Awake(limits(Duration::from_secs(seconds))?)
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_a_bad_resume_state() -> anyhow::Result<()> {
        for state in [
            "",
            "b20",
            "b20_d20_u1800_h300",
            "b20_d20_u1800_h300_soff_x1",
            "b20_b30_d20_u1800_h300_soff",
            "b0_d20_u1800_h300_soff",
            "b20_d20_t0_u1800_h300_soff",
            "b20_d20_u1800_U0_h300_soff",
            "b20_d20_u1800_h300_Hoff_soff",
            "b20_d20_u1800_h300_smaybe",
            "b20_d20_u30m_h300_soff",
            "b20_d20_u1800_hsoon_soff",
            "b20__d20_u1800_h300_soff",
        ] {
            let err = parse_err(&["--resume", state])?;
            assert_eq!(err.kind(), ErrorKind::ValueValidation, "{state:?}");
        }
        let err = parse_err(&["--resume", "b20_d20_u1800_h300_soff", "-t", "1h"])?;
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
        assert_eq!(awake.display, DisplayMode::Required);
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
