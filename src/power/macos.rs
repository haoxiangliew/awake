//! The macOS power status, from `pmset -g batt`, and heat, from `powermetrics`.

use std::process::{Command, Stdio};

use thiserror::Error;

use super::{Heat, InvalidPercent, Percent, PowerStatus, Source};
use crate::system::command::{self, CommandError};
use crate::system::pmset;

/// An absolute path, so `sudo` and a changed `PATH` can't run another `powermetrics`.
const POWERMETRICS: &str = "/usr/bin/powermetrics";
const PRESSURE: &str = "Current pressure level:";

const BATTERY: &[&str] = &["-g", "batt"];

#[derive(Debug, Error)]
pub(crate) enum BatteryError {
    #[error(transparent)]
    Run(#[from] CommandError),

    #[error("can't read the output of `pmset {}`", BATTERY.join(" "))]
    Parse(#[source] ParseError),
}

/// Why `pmset -g batt` output doesn't make sense.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum ParseError {
    #[error("no \"drawing from\" line")]
    NoSource,

    #[error("unknown power source {0:?}")]
    UnknownSource(String),

    #[error("running on battery power, but no battery charge is listed")]
    NoCharge,

    #[error("invalid battery charge")]
    Charge(#[source] InvalidPercent),
}

#[derive(Debug, Error)]
pub(crate) enum HeatError {
    #[error(transparent)]
    Run(#[from] CommandError),

    #[error("no {PRESSURE:?} line in the output of `powermetrics`")]
    NoPressure,

    #[error("unknown thermal pressure level {0:?}")]
    UnknownPressure(String),
}

pub(crate) fn power_status() -> Result<PowerStatus, BatteryError> {
    parse_battery(&pmset::query(BATTERY)?).map_err(BatteryError::Parse)
}

/// Reads the thermal pressure with `powermetrics`, which needs root.
pub(crate) fn heat() -> Result<Heat, HeatError> {
    let mut powermetrics = Command::new(POWERMETRICS);
    powermetrics.args(["--samplers", "thermal", "-n", "1", "-i", "100"]);
    parse_heat(&command::run(powermetrics, Stdio::null())?)
}

/// Finds the level in `Current pressure level: Nominal`. macOS slows the computer from `Heavy` on.
fn parse_heat(output: &str) -> Result<Heat, HeatError> {
    let level = output
        .lines()
        .find_map(|line| line.trim().strip_prefix(PRESSURE))
        .ok_or(HeatError::NoPressure)?
        .trim();
    match level {
        "Nominal" | "Moderate" => Ok(Heat::Normal),
        "Heavy" | "Trapping" | "Sleeping" => Ok(Heat::Hot),
        "Undefined" => Ok(Heat::Unknown),
        other => Err(HeatError::UnknownPressure(other.to_owned())),
    }
}

/// Parses `pmset -g batt`, such as:
///
/// ```text
/// Now drawing from 'Battery Power'
///  -InternalBattery-0 (id=23461987)    85%; discharging; 3:45 remaining present: true
/// ```
///
/// A Mac without a battery lists no `InternalBattery` line.
fn parse_battery(output: &str) -> Result<PowerStatus, ParseError> {
    let source = output
        .lines()
        .find_map(|line| line.split_once("drawing from '"))
        .and_then(|(_, rest)| rest.split_once('\''))
        .ok_or(ParseError::NoSource)?
        .0;
    let source = match source {
        "AC Power" => Source::Ac,
        "Battery Power" => Source::Battery,
        "UPS Power" => Source::Ups,
        other => return Err(ParseError::UnknownSource(other.to_owned())),
    };

    let tokens: Vec<&str> = output
        .lines()
        .find(|line| line.contains("InternalBattery"))
        .map(|line| {
            line.split(|c: char| c.is_whitespace() || c == ';')
                .collect()
        })
        .unwrap_or_default();
    let battery = tokens
        .iter()
        .find(|token| token.ends_with('%'))
        .map(|token| token.parse::<Percent>())
        .transpose()
        .map_err(ParseError::Charge)?;
    let source = if source == Source::Ac && tokens.contains(&"discharging") {
        Source::WeakCharger
    } else {
        source
    };

    if source.may_drain() && battery.is_none() {
        return Err(ParseError::NoCharge);
    }
    Ok(PowerStatus { source, battery })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::power::percent;

    #[test]
    fn battery_on_ac() -> anyhow::Result<()> {
        let status = parse_battery(
            "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=23461987)\t100%; charged; 0:00 remaining present: true\n",
        )?;
        assert_eq!(status.source, Source::Ac);
        assert_eq!(status.battery, Some(percent(100)?));
        Ok(())
    }

    #[test]
    fn battery_discharging() -> anyhow::Result<()> {
        let status = parse_battery(
            "Now drawing from 'Battery Power'\n \
             -InternalBattery-0 (id=23461987)\t7%; discharging; 0:21 remaining present: true\n",
        )?;
        assert_eq!(status.source, Source::Battery);
        assert_eq!(status.battery, Some(percent(7)?));
        Ok(())
    }

    #[test]
    fn battery_held_on_ac() -> anyhow::Result<()> {
        let status = parse_battery(
            "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=1)\t80%; AC attached; not charging present: true\n",
        )?;
        assert_eq!(status.battery, Some(percent(80)?));
        Ok(())
    }

    #[test]
    fn battery_draining_on_ac() -> anyhow::Result<()> {
        let status = parse_battery(
            "Now drawing from 'AC Power'\n \
             -InternalBattery-0 (id=1)\t45%; discharging; 2:10 remaining present: true\n",
        )?;
        assert_eq!(status.source, Source::WeakCharger);
        assert_eq!(status.battery, Some(percent(45)?));
        Ok(())
    }

    #[test]
    fn thermal_pressure() -> anyhow::Result<()> {
        let output = |level| {
            format!(
                "*** Sampled system activity ***\n\n\
                 **** Thermal pressure ****\n\n\
                 {PRESSURE} {level}\n"
            )
        };
        for (level, heat) in [
            ("Nominal", Heat::Normal),
            ("Moderate", Heat::Normal),
            ("Heavy", Heat::Hot),
            ("Trapping", Heat::Hot),
            ("Sleeping", Heat::Hot),
            ("Undefined", Heat::Unknown),
        ] {
            assert_eq!(parse_heat(&output(level))?, heat, "{level}");
        }
        assert!(matches!(
            parse_heat(&output("Warm")),
            Err(HeatError::UnknownPressure(level)) if level == "Warm"
        ));
        assert!(matches!(parse_heat(""), Err(HeatError::NoPressure)));
        Ok(())
    }

    #[test]
    fn desktop_has_no_battery() -> anyhow::Result<()> {
        let status = parse_battery("Now drawing from 'AC Power'\n")?;
        assert_eq!(status.source, Source::Ac);
        assert_eq!(status.battery, None);
        let status = parse_battery(
            "Now drawing from 'UPS Power'\n \
             -CP1500PFCLCDa (id=2)\t95%; discharging; (no estimate) present: true\n",
        )?;
        assert_eq!(status.source, Source::Ups);
        assert_eq!(status.battery, None);
        Ok(())
    }

    #[test]
    fn battery_rejects_bad_output() {
        assert_eq!(parse_battery(""), Err(ParseError::NoSource));
        assert_eq!(
            parse_battery("Now drawing from 'Solar Power'\n"),
            Err(ParseError::UnknownSource("Solar Power".to_owned()))
        );
        assert_eq!(
            parse_battery("Now drawing from 'Battery Power'\n"),
            Err(ParseError::NoCharge)
        );
        assert!(matches!(
            parse_battery(
                "Now drawing from 'Battery Power'\n -InternalBattery-0 (id=1)\t250%; discharging\n"
            ),
            Err(ParseError::Charge(_))
        ));
    }
}
