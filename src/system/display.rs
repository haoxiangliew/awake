//! Whether a display is in use, so someone may be using the computer. The built-in display counts
//! while the lid is open.

use serde_json::{Map, Value};
use thiserror::Error;

use super::Platform;
use super::command::{self, CommandError};
use super::lid::{self, LidError};

const SYSTEM_PROFILER: &str = "/usr/sbin/system_profiler";
const DISPLAYS: &str = "SPDisplaysDataType";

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

/// Fails on a Mac without a lid, as [`lid::is_closed`] does.
pub(crate) fn in_use(platform: Platform) -> Result<bool, DisplayError> {
    match platform {
        Platform::MacOs => {
            Ok(!lid::is_closed(platform)? || external_while_closed()?.unwrap_or(true))
        }
        Platform::Linux => Ok(!lid::is_closed(platform)? || lid::is_docked()?),
    }
}

/// Only for macOS, with the lid closed. `None` if the lid opened while `system_profiler` ran.
pub(crate) fn external_while_closed() -> Result<Option<bool>, DisplayError> {
    let external = has_external_display()?;
    Ok(lid::is_closed(Platform::MacOs)?.then_some(external))
}

/// Only for macOS. `system_profiler` takes about twenty times as long as `ioreg`.
pub(crate) fn has_external_display() -> Result<bool, DisplayError> {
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
}
