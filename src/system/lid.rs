//! Whether the lid is closed, and on Linux whether the computer is docked. macOS calls the lid the
//! clamshell.

use std::fs;
use std::io;
use std::num::ParseIntError;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use thiserror::Error;

use super::Platform;
use super::command::{self, CommandError, TRUSTED_PATH};

const IOREG: &str = "/usr/sbin/ioreg";
const CLOSED: &str = "AppleClamshellState";

const INPUT: &str = "/sys/class/input";

const BUSCTL: &str = "busctl";
const LOGIND: [&str; 4] = [
    "get-property",
    "org.freedesktop.login1",
    "/org/freedesktop/login1",
    "org.freedesktop.login1.Manager",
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

    #[error("invalid {property} value {value:?} from `busctl`")]
    Logind {
        property: &'static str,
        value: String,
    },

    #[error("can't read {}", .path.display())]
    Input {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("invalid switches {value:?} in {}", .path.display())]
    Switches {
        path: PathBuf,
        value: String,
        #[source]
        source: ParseIntError,
    },
}

/// On Linux, logind reads the lid from an input device with a lid switch.
pub(crate) fn exists(platform: Platform) -> Result<bool, LidError> {
    match platform {
        Platform::MacOs => Ok(read(platform)?.is_some()),
        Platform::Linux => has_lid_switch(Path::new(INPUT)),
    }
}

/// Fails on a Mac without a lid, so check that it [`exists`] first. On Linux, logind reports a
/// computer without a lid as open.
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
        Platform::Linux => logind("LidClosed").map(Some),
    }
}

/// Only for Linux. logind counts the computer as docked while a docking station or an external
/// display is connected.
pub(crate) fn is_docked() -> Result<bool, LidError> {
    logind("Docked")
}

fn logind(property: &'static str) -> Result<bool, LidError> {
    let mut busctl = Command::new(BUSCTL);
    busctl.args(LOGIND).arg(property).env("PATH", TRUSTED_PATH);
    let output = command::run(busctl, Stdio::null()).map_err(LidError::Busctl)?;
    parse_logind(property, &output)
}

/// `capabilities/sw` is a bitmap in hex words, lowest last. The lid switch is bit 0. A missing
/// directory or file has no switches, but an empty file is invalid.
fn has_lid_switch(root: &Path) -> Result<bool, LidError> {
    let input_error = |path: &Path| {
        let path = path.to_owned();
        move |source| LidError::Input { path, source }
    };
    let devices = match fs::read_dir(root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        devices => devices.map_err(input_error(root))?,
    };
    for device in devices {
        let path = device
            .map_err(input_error(root))?
            .path()
            .join("capabilities/sw");
        let switches = match fs::read_to_string(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            switches => switches.map_err(input_error(&path))?,
        };
        let lowest = switches.split_whitespace().next_back().unwrap_or_default();
        let bits = u64::from_str_radix(lowest, 16).map_err(|source| LidError::Switches {
            value: switches.trim().to_owned(),
            path,
            source,
        })?;
        if bits & 1 == 1 {
            return Ok(true);
        }
    }
    Ok(false)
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
fn parse_logind(property: &'static str, output: &str) -> Result<bool, LidError> {
    match output.trim() {
        "b true" => Ok(true),
        "b false" => Ok(false),
        other => Err(LidError::Logind {
            property,
            value: other.to_owned(),
        }),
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

    fn input(devices: &[(&str, Option<&str>)]) -> anyhow::Result<tempfile::TempDir> {
        let root = tempfile::tempdir()?;
        for (name, switches) in devices {
            let device = root.path().join(name);
            fs::create_dir(&device)?;
            if let Some(switches) = switches {
                fs::create_dir(device.join("capabilities"))?;
                fs::write(device.join("capabilities/sw"), format!("{switches}\n"))?;
            }
        }
        Ok(root)
    }

    #[test]
    fn finds_a_lid_switch_among_the_input_devices() -> anyhow::Result<()> {
        // Headphone and HDMI jacks are switches too, on other bits.
        let jacks = [
            ("input11", Some("140")),
            ("input14", Some("4")),
            ("event0", None),
        ];
        let desktop = input(&jacks)?;
        assert!(!has_lid_switch(desktop.path())?);
        let laptop = input(&[&jacks[..], &[("input0", Some("1"))]].concat())?;
        assert!(has_lid_switch(laptop.path())?);
        let wide = input(&[("input3", Some("1 0"))])?;
        assert!(!has_lid_switch(wide.path())?);
        assert!(!has_lid_switch(&desktop.path().join("missing"))?);
        for value in ["lid", "", " "] {
            let invalid = input(&[("input0", Some(value))])?;
            assert!(
                matches!(
                    has_lid_switch(invalid.path()),
                    Err(LidError::Switches { value: read, .. }) if read == value.trim()
                ),
                "{value:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn parses_the_lid_state_from_logind() -> anyhow::Result<()> {
        assert!(parse_logind("LidClosed", "b true\n")?);
        assert!(!parse_logind("Docked", "b false\n")?);
        for invalid in ["", "true", "s \"closed\""] {
            let err = parse_logind("LidClosed", invalid);
            assert!(
                matches!(
                    &err,
                    Err(LidError::Logind { property: "LidClosed", value }) if value == invalid
                ),
                "{invalid:?}"
            );
        }
        assert_eq!(
            parse_logind("Docked", "b maybe")
                .map_err(|err| err.to_string())
                .err()
                .as_deref(),
            Some("invalid Docked value \"b maybe\" from `busctl`")
        );
        Ok(())
    }
}
