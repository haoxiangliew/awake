//! Whether the lid is closed. macOS calls the lid the clamshell.

use std::process::{Command, Stdio};

use thiserror::Error;

use super::Platform;
use super::command::{self, CommandError, TRUSTED_PATH};

const IOREG: &str = "/usr/sbin/ioreg";
const CLOSED: &str = "AppleClamshellState";

const BUSCTL: &str = "busctl";
const LOGIND: [&str; 5] = [
    "get-property",
    "org.freedesktop.login1",
    "/org/freedesktop/login1",
    "org.freedesktop.login1.Manager",
    "LidClosed",
];

#[derive(Debug, Error)]
pub(crate) enum LidError {
    #[error(transparent)]
    Ioreg(CommandError),

    #[error("`ioreg` reports no {CLOSED}")]
    NoState,

    #[error("invalid {CLOSED} value {0:?} from `ioreg`")]
    State(String),

    #[error(transparent)]
    Busctl(CommandError),

    #[error("invalid LidClosed value {0:?} from `busctl`")]
    Logind(String),
}

/// Always true on Linux, because logind doesn't say whether there is a lid.
pub(crate) fn exists(platform: Platform) -> Result<bool, LidError> {
    Ok(read(platform)?.is_some())
}

/// Fails on a Mac without a lid, so check that it [`exists`] first. On Linux, a computer without
/// a lid has an open one.
pub(crate) fn is_closed(platform: Platform) -> Result<bool, LidError> {
    read(platform)?.ok_or(LidError::NoState)
}

/// `None` on a Mac without a lid.
fn read(platform: Platform) -> Result<Option<bool>, LidError> {
    match platform {
        Platform::MacOs => {
            let output = command::output(IOREG, &["-r", "-k", CLOSED, "-d", "1"])
                .map_err(LidError::Ioreg)?;
            parse_ioreg(&output)
        }
        Platform::Linux => {
            let mut busctl = Command::new(BUSCTL);
            busctl.args(LOGIND).env("PATH", TRUSTED_PATH);
            let output = command::run(busctl, Stdio::null()).map_err(LidError::Busctl)?;
            parse_logind(&output).map(Some)
        }
    }
}

/// Finds a line such as `"AppleClamshellState" = Yes`. `ioreg` prints nothing on a Mac without a
/// lid, which gives `None`.
fn parse_ioreg(output: &str) -> Result<Option<bool>, LidError> {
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

/// `busctl` prints a boolean property as `b true`.
fn parse_logind(output: &str) -> Result<bool, LidError> {
    match output.trim() {
        "b true" => Ok(true),
        "b false" => Ok(false),
        other => Err(LidError::Logind(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_lid_state_from_ioreg() -> anyhow::Result<()> {
        let ioreg = |closed| {
            format!(
                "+-o IOPMrootDomain  <class IOPMrootDomain, id 0x100000117>\n    {{\n      \
                 \"AppleClamshellCausesSleep\" = No\n      \
                 \"{CLOSED}\" = {closed}\n    }}\n"
            )
        };
        assert_eq!(parse_ioreg(&ioreg("Yes"))?, Some(true));
        assert_eq!(parse_ioreg(&ioreg("No"))?, Some(false));
        // A desktop Mac has no lid.
        assert_eq!(parse_ioreg("\n")?, None);
        assert!(matches!(
            parse_ioreg(&ioreg("Maybe")),
            Err(LidError::State(value)) if value == "Maybe"
        ));
        assert!(matches!(
            parse_ioreg("+-o IOPMrootDomain  <class IOPMrootDomain>\n"),
            Err(LidError::NoState)
        ));
        Ok(())
    }

    #[test]
    fn parses_the_lid_state_from_logind() -> anyhow::Result<()> {
        assert!(parse_logind("b true\n")?);
        assert!(!parse_logind("b false\n")?);
        for invalid in ["", "true", "s \"closed\""] {
            assert!(
                matches!(parse_logind(invalid), Err(LidError::Logind(value)) if value == invalid),
                "{invalid:?}"
            );
        }
        Ok(())
    }
}
