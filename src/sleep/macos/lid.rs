//! The lid, which macOS calls the clamshell. With sleep disabled, a closed lid can leave the
//! built-in display lit, so awake turns the display off itself, unless an external display is in
//! use.

use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use thiserror::Error;

use crate::system::command::{self, CommandError};
use crate::system::pmset;

const IOREG: &str = "/usr/sbin/ioreg";
const CLOSED: &str = "AppleClamshellState";

const SYSTEM_PROFILER: &str = "/usr/sbin/system_profiler";
const DISPLAYS: &str = "SPDisplaysDataType";

/// How often to look for an external display while the lid stays closed. `system_profiler` takes
/// about twenty times as long as `ioreg`.
const DISPLAYS_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub(crate) enum LidError {
    #[error(transparent)]
    Run(#[from] CommandError),

    #[error("`ioreg` reports no {CLOSED}")]
    NoState,

    #[error("invalid {CLOSED} value {0:?} from `ioreg`")]
    State(String),

    #[error("`system_profiler {DISPLAYS}` printed invalid JSON")]
    Json(#[source] serde_json::Error),

    #[error("can't find the displays in the output of `system_profiler {DISPLAYS}`")]
    Displays,
}

/// What awake last saw of the lid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Open,
    /// Closed, with an external display in use at this time.
    External(Instant),
    /// Closed, with no external display in use at this time. awake has turned the display off,
    /// and leaves it alone after that, so a screen sharing session can wake it.
    Off(Instant),
}

/// Turns the display off while the lid is closed and no external display is in use.
#[derive(Debug)]
pub(crate) struct Lid {
    seen: Seen,
}

impl Lid {
    /// `None` on a Mac without a lid. Also looks for an external display once, so a Mac where
    /// awake can't do that fails before awake disables sleep.
    pub(crate) fn find() -> Result<Option<Self>, LidError> {
        if is_closed()?.is_none() {
            return Ok(None);
        }
        has_external_display()?;
        Ok(Some(Self { seen: Seen::Open }))
    }

    /// Turns the display off if the lid is closed and no external display is in use. Does it once
    /// each time the lid closes or the external display goes away. Returns whether it did.
    pub(crate) fn watch(&mut self) -> Result<bool, LidError> {
        let closed = is_closed()?.ok_or(LidError::NoState)?;
        let now = Instant::now();
        if !self.should_look(closed, now) {
            return Ok(false);
        }
        if !self.should_turn_off(has_external_display()?, now) {
            return Ok(false);
        }
        // The lid may have opened while `system_profiler` ran.
        if !is_closed()?.ok_or(LidError::NoState)? {
            self.seen = Seen::Open;
            return Ok(false);
        }
        pmset::run(&["displaysleepnow"])?;
        Ok(true)
    }

    /// Records whether the lid is `closed`, and returns whether to look for an external display
    /// now.
    fn should_look(&mut self, closed: bool, now: Instant) -> bool {
        if !closed {
            self.seen = Seen::Open;
            return false;
        }
        match self.seen {
            Seen::Open => true,
            Seen::External(at) | Seen::Off(at) => {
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

/// `None` on a Mac without a lid.
fn is_closed() -> Result<Option<bool>, LidError> {
    parse_closed(&command::output(IOREG, &["-r", "-k", CLOSED, "-d", "1"])?)
}

/// Finds a line such as `"AppleClamshellState" = Yes`. `ioreg` prints nothing on a Mac without a
/// lid, which gives `None`.
fn parse_closed(output: &str) -> Result<Option<bool>, LidError> {
    if output.trim().is_empty() {
        return Ok(None);
    }
    let prefix = format!("\"{CLOSED}\" = ");
    let value = output
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix))
        .ok_or(LidError::NoState)?;
    match value {
        "Yes" => Ok(Some(true)),
        "No" => Ok(Some(false)),
        other => Err(LidError::State(other.to_owned())),
    }
}

fn has_external_display() -> Result<bool, LidError> {
    parse_external(&command::output(SYSTEM_PROFILER, &[DISPLAYS, "-json"])?)
}

/// Whether `system_profiler` lists a display in use that isn't built in. It lists the displays
/// under each graphics card, and leaves the built-in one out once the lid is closed and another
/// display is in use.
fn parse_external(output: &str) -> Result<bool, LidError> {
    let report: Value = serde_json::from_str(output).map_err(LidError::Json)?;
    let cards = report
        .get(DISPLAYS)
        .and_then(Value::as_array)
        .ok_or(LidError::Displays)?;
    let mut external = false;
    for card in cards {
        let card = card.as_object().ok_or(LidError::Displays)?;
        // A graphics card with no display in use has no list.
        let Some(displays) = card.get("spdisplays_ndrvs") else {
            continue;
        };
        for display in displays.as_array().ok_or(LidError::Displays)? {
            let display = display.as_object().ok_or(LidError::Displays)?;
            external |= is_in_use(display)? && !is_built_in(display)?;
        }
    }
    Ok(external)
}

/// Whether `display` is on. Some Macs also list each empty connector as a display.
fn is_in_use(display: &Map<String, Value>) -> Result<bool, LidError> {
    Ok(
        text(display, "spdisplays_status")? != Some("spdisplays_not_connected")
            && text(display, "spdisplays_online")? != Some("spdisplays_no"),
    )
}

fn is_built_in(display: &Map<String, Value>) -> Result<bool, LidError> {
    Ok(
        text(display, "spdisplays_connection_type")? == Some("spdisplays_internal")
            || text(display, "spdisplays_display_type")?
                .is_some_and(|kind| kind.starts_with("spdisplays_built-in")),
    )
}

/// The text of `display`'s `key` field, or `None` if it has no such field.
fn text<'a>(display: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, LidError> {
    display
        .get(key)
        .map(|value| value.as_str().ok_or(LidError::Displays))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_lid_state() -> anyhow::Result<()> {
        let ioreg = |closed| {
            format!(
                "+-o IOPMrootDomain  <class IOPMrootDomain, id 0x100000117>\n    {{\n      \
                 \"AppleClamshellCausesSleep\" = No\n      \
                 \"{CLOSED}\" = {closed}\n    }}\n"
            )
        };
        assert_eq!(parse_closed(&ioreg("Yes"))?, Some(true));
        assert_eq!(parse_closed(&ioreg("No"))?, Some(false));
        // A desktop Mac has no lid.
        assert_eq!(parse_closed("\n")?, None);
        assert!(matches!(
            parse_closed(&ioreg("Maybe")),
            Err(LidError::State(value)) if value == "Maybe"
        ));
        assert!(matches!(
            parse_closed("+-o IOPMrootDomain  <class IOPMrootDomain>\n"),
            Err(LidError::NoState)
        ));
        Ok(())
    }

    /// `system_profiler SPDisplaysDataType -json` with `displays` under one graphics card.
    fn profile(displays: &str) -> String {
        format!(
            r#"{{"SPDisplaysDataType": [
                {{"_name": "Apple M3 Pro", "spdisplays_ndrvs": [{displays}]}}
            ]}}"#
        )
    }

    const BUILT_IN: &str = r#"{
        "_name": "Color LCD",
        "spdisplays_connection_type": "spdisplays_internal",
        "spdisplays_display_type": "spdisplays_built-in-liquid-retina-xdr",
        "spdisplays_online": "spdisplays_yes"
    }"#;
    const EMPTY_CONNECTOR: &str = r#"{
        "_name": "spdisplays_display_connector",
        "spdisplays_status": "spdisplays_not_connected"
    }"#;
    const MONITOR: &str = r#"{
        "_name": "BenQ RD280UG",
        "spdisplays_main": "spdisplays_yes",
        "spdisplays_online": "spdisplays_yes"
    }"#;

    #[test]
    fn finds_an_external_display() -> anyhow::Result<()> {
        assert!(parse_external(&profile(MONITOR))?);
        assert!(parse_external(&profile(&format!("{BUILT_IN}, {MONITOR}")))?);
        assert!(!parse_external(&profile(BUILT_IN))?);
        assert!(!parse_external(&profile(&format!(
            "{BUILT_IN}, {EMPTY_CONNECTOR}"
        )))?);
        assert!(!parse_external(&profile(""))?);
        assert!(!parse_external(
            r#"{"SPDisplaysDataType": [{"_name": "Apple M3 Pro"}]}"#
        )?);
        assert!(matches!(parse_external("{}"), Err(LidError::Displays)));
        for malformed in [
            r#"{"SPDisplaysDataType": [null]}"#,
            r#"{"SPDisplaysDataType": [{"spdisplays_ndrvs": "none"}]}"#,
            r#"{"SPDisplaysDataType": [{"spdisplays_ndrvs": [null]}]}"#,
            r#"{"SPDisplaysDataType": [{"spdisplays_ndrvs": [{"spdisplays_online": 1}]}]}"#,
        ] {
            assert!(
                matches!(parse_external(malformed), Err(LidError::Displays)),
                "{malformed}"
            );
        }
        assert!(matches!(
            parse_external("Displays:"),
            Err(LidError::Json(_))
        ));
        Ok(())
    }

    #[test]
    fn looks_for_an_external_display_only_when_needed() {
        let start = Instant::now();
        let later = |seconds| start + Duration::from_secs(seconds);
        let mut lid = Lid { seen: Seen::Open };
        assert!(!lid.should_look(false, start));
        assert!(lid.should_look(true, start));

        // While the lid stays closed, awake looks again later, in case a display comes or goes.
        for seen in [Seen::External(start), Seen::Off(start)] {
            lid.seen = seen;
            assert!(!lid.should_look(true, later(29)));
            assert!(lid.should_look(true, later(30)));
        }

        assert!(!lid.should_look(false, later(31)));
        assert_eq!(lid.seen, Seen::Open);
        assert!(lid.should_look(true, later(32)));
    }

    #[test]
    fn turns_the_display_off_once_until_a_display_comes_and_goes() {
        let now = Instant::now();
        let mut lid = Lid { seen: Seen::Open };
        assert!(lid.should_turn_off(false, now));
        // It is off already, so awake leaves it alone.
        assert!(!lid.should_turn_off(false, now));
        assert!(!lid.should_turn_off(true, now));
        assert_eq!(lid.seen, Seen::External(now));
        // The external display went away with the lid still closed.
        assert!(lid.should_turn_off(false, now));
    }
}
