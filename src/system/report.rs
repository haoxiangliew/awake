//! Status lines on stderr, each stamped with the local time.
//!
//! In a terminal, a line starts with the time of day, a line marks each new day, and color shows
//! what a line means. Elsewhere, such as in a log file, a line starts with the full date, time and
//! UTC offset, without color. `NO_COLOR` or `TERM=dumb` turns color off.
//!
//! In color, a command between backticks is cyan and loses its backticks.

use std::env;
use std::error::Error as StdError;
use std::fmt::{self, Display};
use std::io::{self, IsTerminal as _, Write as _};
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use super::write_stalls;

// `strftime` formats. They are valid, so formatting with them can't fail.
const TIME: &str = "%H:%M:%S";
const TIME_UTC: &str = "%H:%M:%S UTC";
const DAY: &str = "%a %b %-d";
const FULL: &str = "%Y-%m-%dT%H:%M:%S%:z";

const DIM: &str = "2";
const BOLD: &str = "1";
const ALARM: &str = "1;31";
const COMMAND: &str = "36";

/// What a line means, shown by its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tone {
    Plain,
    /// Away from a limit, such as on AC power or cooled down.
    Good,
    /// Toward a limit, such as on battery power or too hot.
    Warning,
    /// awake stopped for a limit.
    Alarm,
    /// awake started, or stopped when asked to.
    Strong,
}

impl Tone {
    /// The SGR parameters of its color.
    fn code(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            Self::Good => Some("32"),
            Self::Warning => Some("33"),
            Self::Alarm => Some(ALARM),
            Self::Strong => Some(BOLD),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Status(Tone),
    Error,
    Hint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Style {
    /// Short timestamps, and a line for each new day.
    terminal: bool,
    color: bool,
}

impl Style {
    fn detect() -> Self {
        let terminal = io::stderr().is_terminal();
        let no_color = env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        let dumb = env::var_os("TERM").is_some_and(|term| term == "dumb");
        Self {
            terminal,
            color: terminal && !no_color && !dumb,
        }
    }
}

static STYLE: LazyLock<Style> = LazyLock::new(Style::detect);

/// Read once, because finding the system's time zone reads files, and `TZ` can name one that
/// blocks.
static ZONE: OnceLock<Result<TimeZone, jiff::Error>> = OnceLock::new();

/// The day of the last line written, to tell when a new day starts.
static LAST_DAY: Mutex<Option<Date>> = Mutex::new(None);

/// Call this before awake handles signals or blocks sleep. Ctrl-C then still ends a lookup that
/// hangs, and no later report hangs with sleep blocked.
///
/// If the lookup fails, awake still runs and marks each time as UTC, because the times it shows
/// don't decide when it stops.
pub(crate) fn load_time_zone() {
    if let Err(err) = ZONE.get_or_init(TimeZone::try_system) {
        report(
            Tone::Warning,
            format_args!("no local time zone, times are in UTC: {}", Chain(err)),
        );
    }
}

/// Without the local time zone, the time is in the unknown one, which shows as UTC.
fn now(look_up: bool) -> ZonedDateTime {
    let zone = if look_up {
        Some(ZONE.get_or_init(TimeZone::try_system))
    } else {
        ZONE.get()
    };
    let zone = match zone {
        Some(Ok(zone)) => zone.clone(),
        Some(Err(_)) | None => TimeZone::unknown(),
    };
    Timestamp::now().to_zoned_datetime(zone)
}

/// Skips the rest of `message` once a write would stall awake, because a stalled awake keeps
/// sleep blocked without checking its limits. Lines after the first are dimmed and line up under
/// the first.
pub(crate) fn report(tone: Tone, message: impl Display) {
    print(Kind::Status(tone), &message.to_string());
}

/// Unlike [`report`], never skipped, and never waits for the time zone.
pub(crate) fn report_error(err: &dyn StdError) {
    print(Kind::Error, &Chain(err).to_string());
}

/// Never skipped, like [`report_error`].
pub(crate) fn report_hint(hint: &str) {
    print(Kind::Hint, hint);
}

/// The local time `after` from now, such as `22:47:11`, with the day unless it is today. `None`
/// if that is too far off to show.
pub(crate) fn clock_in(after: Duration) -> Option<String> {
    let now = now(true);
    Some(clock(&now, &now.checked_add(after).ok()?))
}

fn clock(now: &ZonedDateTime, then: &ZonedDateTime) -> String {
    if then.date() == now.date() {
        time_of_day(then)
    } else {
        format!("{}, {}", then.strftime(DAY), time_of_day(then))
    }
}

/// Marked as UTC if the local time zone is unknown, so it doesn't read as local time.
fn time_of_day(time: &ZonedDateTime) -> String {
    let format = if time.time_zone().is_unknown() {
        TIME_UTC
    } else {
        TIME
    };
    time.strftime(format).to_string()
}

/// Writes each line on its own, because [`write_stalls`] only promises that a short write
/// doesn't stall. Status lines are far shorter than the 512 bytes a pipe takes at once.
///
/// Only a status line may be skipped or wait for a time zone lookup. An error or a hint must
/// reach the user, such as one that says sleep may still be disabled.
fn print(kind: Kind, message: &str) {
    let is_status = match kind {
        Kind::Status(_) => true,
        Kind::Error | Kind::Hint => false,
    };
    let now = now(is_status);
    let today = now.date();
    let mut last_day = LAST_DAY.lock().unwrap_or_else(PoisonError::into_inner);
    let new_day = last_day.is_some_and(|day| day != today);
    let rendered = render(*STYLE, &now, new_day, kind, message);
    let mut stderr = io::stderr().lock();
    for line in rendered.split_inclusive('\n') {
        // If stderr is gone, there is nowhere left to report to.
        if (is_status && write_stalls(&stderr)) || stderr.write_all(line.as_bytes()).is_err() {
            return;
        }
        // Set after the first line, so a report cut short doesn't repeat the day line.
        *last_day = Some(today);
    }
}

fn render(style: Style, now: &ZonedDateTime, new_day: bool, kind: Kind, message: &str) -> String {
    let paint = |code: Option<&str>, text: &str| match code {
        Some(code) if style.color && !text.is_empty() => format!("\x1b[{code}m{text}\x1b[0m"),
        Some(_) | None => text.to_owned(),
    };
    // A backtick without a pair stays, because a failed command's output can hold one.
    let paint_commands = |code: Option<&str>, text: &str| {
        if !style.color {
            return text.to_owned();
        }
        let mut painted = String::new();
        let mut rest = text;
        while let Some((before, after)) = rest.split_once('`')
            && let Some((command, after)) = after.split_once('`')
        {
            painted.push_str(&paint(code, before));
            painted.push_str(&paint(Some(COMMAND), command));
            rest = after;
        }
        painted.push_str(&paint(code, rest));
        painted
    };
    let mut out = String::new();
    if style.terminal && new_day {
        out.push_str(&paint(Some(DIM), &format!("── {} ──", now.strftime(DAY))));
        out.push('\n');
    }
    let stamp = if style.terminal {
        time_of_day(now)
    } else {
        now.strftime(FULL).to_string()
    };
    out.push_str(&paint(Some(DIM), &stamp));
    out.push_str("  ");

    let mut lines = message.lines();
    let first = lines.next().unwrap_or_default();
    let first = match kind {
        Kind::Status(tone) => paint_commands(tone.code(), first),
        Kind::Error => format!(
            "{} {}",
            paint(Some(ALARM), "error:"),
            paint_commands(None, first)
        ),
        Kind::Hint => format!(
            "{} {}",
            paint(Some(BOLD), "hint:"),
            paint_commands(None, first)
        ),
    };
    out.push_str(&first);
    out.push('\n');
    let indent = " ".repeat(stamp.chars().count() + 2);
    for line in lines {
        out.push_str(&indent);
        out.push_str(&paint_commands(Some(DIM), line));
        out.push('\n');
    }
    out
}

/// An error and its sources, as `error: source: source`.
pub(crate) struct Chain<'a>(pub(crate) &'a dyn StdError);

impl Display for Chain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(err) = source {
            write!(f, ": {err}")?;
            source = err.source();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use jiff::tz::{TimeZone, offset};

    use super::*;

    fn at(month: i8, day: i8, hour: i8, minute: i8, second: i8) -> anyhow::Result<ZonedDateTime> {
        Ok(date(2026, month, day)
            .at(hour, minute, second, 0)
            .to_zoned_datetime(TimeZone::fixed(offset(-8)))?)
    }

    fn rendered(style: Style, new_day: bool, kind: Kind, message: &str) -> anyhow::Result<String> {
        Ok(render(
            style,
            &at(11, 30, 21, 10, 3)?,
            new_day,
            kind,
            message,
        ))
    }

    const TERMINAL: Style = Style {
        terminal: true,
        color: false,
    };

    const LOG: Style = Style {
        terminal: false,
        color: false,
    };

    const COLOR: Style = Style {
        terminal: true,
        color: true,
    };

    #[test]
    fn a_terminal_shows_the_time_of_day() -> anyhow::Result<()> {
        assert_eq!(
            rendered(
                TERMINAL,
                false,
                Kind::Status(Tone::Good),
                "on AC power, 86%"
            )?,
            "21:10:03  on AC power, 86%\n"
        );
        assert_eq!(
            rendered(TERMINAL, true, Kind::Hint, "run the same command with sudo")?,
            "── Mon Nov 30 ──\n21:10:03  hint: run the same command with sudo\n"
        );
        Ok(())
    }

    #[test]
    fn a_log_shows_the_full_date_and_no_day_lines() -> anyhow::Result<()> {
        assert_eq!(
            rendered(LOG, true, Kind::Error, "can't read the power status")?,
            "2026-11-30T21:10:03-08:00  error: can't read the power status\n"
        );
        Ok(())
    }

    #[test]
    fn later_lines_line_up_under_the_first() -> anyhow::Result<()> {
        assert_eq!(
            rendered(
                TERMINAL,
                false,
                Kind::Status(Tone::Strong),
                "sleep disabled\nstops  below 20%\n       after 30m"
            )?,
            "21:10:03  sleep disabled\n          stops  below 20%\n                 after 30m\n"
        );
        Ok(())
    }

    #[test]
    fn color_shows_the_tone() -> anyhow::Result<()> {
        assert_eq!(
            rendered(COLOR, false, Kind::Status(Tone::Warning), "too hot\nstops")?,
            "\x1b[2m21:10:03\x1b[0m  \x1b[33mtoo hot\x1b[0m\n          \x1b[2mstops\x1b[0m\n"
        );
        assert_eq!(
            rendered(COLOR, false, Kind::Status(Tone::Plain), "lid closed")?,
            "\x1b[2m21:10:03\x1b[0m  lid closed\n"
        );
        assert_eq!(
            rendered(COLOR, false, Kind::Error, "lost")?,
            "\x1b[2m21:10:03\x1b[0m  \x1b[1;31merror:\x1b[0m lost\n"
        );
        Ok(())
    }

    #[test]
    fn a_command_is_cyan_only_in_color() -> anyhow::Result<()> {
        let hint = "run `sudo awake --restore` to retry";
        assert_eq!(
            rendered(COLOR, false, Kind::Hint, hint)?,
            "\x1b[2m21:10:03\x1b[0m  \x1b[1mhint:\x1b[0m run \x1b[36msudo awake --restore\x1b[0m to \
             retry\n"
        );
        assert_eq!(
            rendered(TERMINAL, false, Kind::Hint, hint)?,
            "21:10:03  hint: run `sudo awake --restore` to retry\n"
        );
        // The line's own color resumes after the command, and a lone backtick stays.
        assert_eq!(
            rendered(
                COLOR,
                false,
                Kind::Status(Tone::Warning),
                "`a` failed: it's ` here"
            )?,
            "\x1b[2m21:10:03\x1b[0m  \x1b[36ma\x1b[0m\x1b[33m failed: it's ` here\x1b[0m\n"
        );
        Ok(())
    }

    #[test]
    fn a_clock_shows_the_day_unless_it_is_today() -> anyhow::Result<()> {
        let now = at(11, 30, 21, 10, 3)?;
        assert_eq!(clock(&now, &at(11, 30, 22, 47, 11)?), "22:47:11");
        assert_eq!(clock(&now, &at(12, 1, 0, 2, 0)?), "Tue Dec 1, 00:02:00");
        Ok(())
    }

    #[test]
    fn times_in_an_unknown_time_zone_say_utc() -> anyhow::Result<()> {
        let at = |day, hour| {
            date(2026, 12, day)
                .at(hour, 10, 3, 0)
                .to_zoned_datetime(TimeZone::unknown())
        };
        let now = at(1, 5)?;
        assert_eq!(clock(&now, &at(1, 6)?), "06:10:03 UTC");
        assert_eq!(clock(&now, &at(2, 0)?), "Wed Dec 2, 00:10:03 UTC");
        let status = Kind::Status(Tone::Plain);
        assert_eq!(
            render(TERMINAL, &now, true, status, "lid closed\ndisplay off"),
            "── Tue Dec 1 ──\n05:10:03 UTC  lid closed\n              display off\n"
        );
        assert_eq!(
            render(LOG, &now, false, status, "lid closed"),
            "2026-12-01T05:10:03+00:00  lid closed\n"
        );
        Ok(())
    }
}
