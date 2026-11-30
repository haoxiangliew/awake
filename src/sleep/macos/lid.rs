//! The lid, which macOS calls the clamshell. With sleep disabled, a closed lid can leave the
//! built-in display lit, so awake turns the display off itself, unless an external display is in
//! use.

use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use thiserror::Error;

use crate::system::command::{self, CommandError};
use crate::system::lid::{self, LidError};
use crate::system::{Platform, pmset};

const SYSTEM_PROFILER: &str = "/usr/sbin/system_profiler";
const DISPLAYS: &str = "SPDisplaysDataType";

/// How often to look for an external display while the lid stays closed. `system_profiler` takes
/// about twenty times as long as `ioreg`.
const DISPLAYS_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub(crate) enum DisplayError {
    #[error(transparent)]
    Lid(#[from] LidError),

    #[error(transparent)]
    Run(#[from] CommandError),

    #[error("`system_profiler {DISPLAYS}` printed invalid JSON")]
    Json(#[source] serde_json::Error),

    #[error("can't find the displays in the output of `system_profiler {DISPLAYS}`")]
    Displays,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Open,
    /// Closed, with an external display in use at this time.
    External(Instant),
    /// Closed, with no external display in use at this time. awake has turned the display off,
    /// and leaves it alone after that, so a screen sharing session can wake it.
    Off(Instant),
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
    pub(crate) fn watch(&mut self) -> Result<bool, DisplayError> {
        let closed = lid::is_closed(Platform::MacOs)?;
        let now = Instant::now();
        if !self.should_look(closed, now) {
            return Ok(false);
        }
        if !self.should_turn_off(has_external_display()?, now) {
            return Ok(false);
        }
        // The lid may have opened while `system_profiler` ran.
        if !lid::is_closed(Platform::MacOs)? {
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

fn has_external_display() -> Result<bool, DisplayError> {
    parse_external(&command::output(SYSTEM_PROFILER, &[DISPLAYS, "-json"])?)
}

/// Whether `system_profiler` lists a display in use that isn't built in. It lists the displays
/// under each graphics card, and leaves the built-in one out once the lid is closed and another
/// display is in use.
fn parse_external(output: &str) -> Result<bool, DisplayError> {
    let report: Value = serde_json::from_str(output).map_err(DisplayError::Json)?;
    let cards = report
        .get(DISPLAYS)
        .and_then(Value::as_array)
        .ok_or(DisplayError::Displays)?;
    let mut external = false;
    for card in cards {
        let card = card.as_object().ok_or(DisplayError::Displays)?;
        // A graphics card with no display in use has no list.
        let Some(displays) = card.get("spdisplays_ndrvs") else {
            continue;
        };
        for display in displays.as_array().ok_or(DisplayError::Displays)? {
            let display = display.as_object().ok_or(DisplayError::Displays)?;
            external |= is_in_use(display)? && !is_built_in(display)?;
        }
    }
    Ok(external)
}

/// Some Macs also list each empty connector as a display.
fn is_in_use(display: &Map<String, Value>) -> Result<bool, DisplayError> {
    Ok(
        text(display, "spdisplays_status")? != Some("spdisplays_not_connected")
            && text(display, "spdisplays_online")? != Some("spdisplays_no"),
    )
}

fn is_built_in(display: &Map<String, Value>) -> Result<bool, DisplayError> {
    Ok(
        text(display, "spdisplays_connection_type")? == Some("spdisplays_internal")
            || text(display, "spdisplays_display_type")?
                .is_some_and(|kind| kind.starts_with("spdisplays_built-in")),
    )
}

fn text<'a>(display: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, DisplayError> {
    display
        .get(key)
        .map(|value| value.as_str().ok_or(DisplayError::Displays))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(matches!(parse_external("{}"), Err(DisplayError::Displays)));
        for malformed in [
            r#"{"SPDisplaysDataType": [null]}"#,
            r#"{"SPDisplaysDataType": [{"spdisplays_ndrvs": "none"}]}"#,
            r#"{"SPDisplaysDataType": [{"spdisplays_ndrvs": [null]}]}"#,
            r#"{"SPDisplaysDataType": [{"spdisplays_ndrvs": [{"spdisplays_online": 1}]}]}"#,
        ] {
            assert!(
                matches!(parse_external(malformed), Err(DisplayError::Displays)),
                "{malformed}"
            );
        }
        assert!(matches!(
            parse_external("Displays:"),
            Err(DisplayError::Json(_))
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
