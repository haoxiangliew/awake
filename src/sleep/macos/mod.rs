//! The macOS sleep block is the system-wide `disablesleep` switch of `pmset`.
//!
//! `pmset -a disablesleep 1` stops every kind of system sleep, including on lid close, until
//! `pmset -a disablesleep 0`. The setting outlives the process that set it, so a [guard] process
//! turns it on, then back off once awake exits, even by SIGKILL. Changing it needs root.

mod guard;
mod lid;
mod lock;

use std::io;
use std::mem;
use std::process::ExitStatus;
use std::time::Duration;

use thiserror::Error;

use self::guard::{Guard, Switch};
pub(crate) use self::lid::{Lid, LidError};
use self::lock::{LOCK, RunLock};
use crate::Chain;
use crate::system::command::{CommandError, Stderr};
use crate::system::pmset::{self, PMSET};

const SETTINGS: &str = "-g";
const PMSET_SWITCH: Switch<'static> = Switch {
    program: PMSET,
    args: &["-a", "disablesleep"],
    check: check_enabled,
    query: [PMSET, SETTINGS],
};

pub(crate) const RESTORE_HINT: &str =
    "sleep may still be disabled. Run `sudo awake --restore` to retry";

#[derive(Debug, Error)]
pub(crate) enum PmsetError {
    #[error(transparent)]
    Run(#[from] CommandError),

    #[error("can't read the output of `pmset {SETTINGS}`")]
    Parse(#[source] ParseError),

    /// The guard's `disablesleep 1` may still take effect. The guard re-enables sleep after it,
    /// unless something killed the guard.
    #[error(transparent)]
    DisableTimedOut(CommandError),

    #[error("`pmset` accepted `disablesleep 1`, but sleep is still enabled")]
    NotApplied,

    #[error("`pmset` accepted `disablesleep 0`, but sleep is still disabled")]
    StillDisabled,

    #[error("{}, and re-enabling sleep failed too", Chain(first))]
    RetryFailed {
        first: Box<PmsetError>,
        #[source]
        retry: Box<PmsetError>,
    },

    #[error("something else re-enabled sleep with `pmset -a disablesleep 0`")]
    Reenabled,

    #[error("another awake is already running")]
    Running,

    #[error("can't lock {LOCK}")]
    Lock(#[source] io::Error),

    #[error("can't run the process that re-enables sleep if awake is killed")]
    Guard(#[source] io::Error),

    #[error("the process that re-enables sleep if awake is killed exited with {status}{stderr}")]
    GuardExited { status: ExitStatus, stderr: Stderr },

    #[error(
        "the process that re-enables sleep if awake is killed didn't finish within {}",
        humantime::format_duration(*.0)
    )]
    GuardTimedOut(Duration),
}

impl PmsetError {
    fn retry_failed(first: Self, retry: Self) -> Self {
        Self::RetryFailed {
            first: Box::new(first),
            retry: Box::new(retry),
        }
    }

    /// Returns `first` after awake tried to re-enable sleep because of it, or both errors if that
    /// failed too.
    fn after_restore(first: Self, restore: Result<(), Self>) -> Self {
        match restore {
            Ok(()) => first,
            Err(retry) => Self::retry_failed(first, retry),
        }
    }
}

/// Why `pmset -g` output doesn't make sense.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum ParseError {
    #[error("no \"System-wide power settings\" line")]
    NoSettings,

    #[error("invalid SleepDisabled value {0:?}")]
    SleepDisabled(String),
}

/// Turns `disablesleep` off, unless another awake is running. Needs root.
pub(crate) fn restore() -> Result<(), PmsetError> {
    PMSET_SWITCH.restore(&RunLock::acquire()?)
}

fn is_sleep_disabled() -> Result<bool, PmsetError> {
    parse_sleep_disabled(&pmset::run(&[SETTINGS])?).map_err(PmsetError::Parse)
}

/// Checks that sleep is enabled. Call it while holding [`LOCK`], so another awake can't disable
/// sleep between the restore and the check.
fn check_enabled() -> Result<(), PmsetError> {
    if is_sleep_disabled()? {
        Err(PmsetError::StillDisabled)
    } else {
        Ok(())
    }
}

/// System sleep stays disabled while this lives. Dropping it re-enables sleep and reports a
/// failure on stderr. Call [`restore`](Self::restore) to handle the failure instead.
#[derive(Debug)]
#[must_use = "sleep is re-enabled as soon as this is dropped"]
pub(crate) struct SleepDisabled {
    restorer: Restorer,
    was_disabled: bool,
    /// Held until sleep is re-enabled, so another awake can't disable it first.
    lock: RunLock,
}

/// Who re-enables sleep when awake stops.
#[derive(Debug)]
enum Restorer {
    /// The guard, once awake closes its socket.
    Guard(Guard),
    /// awake, because the guard has exited.
    Awake,
    /// Nobody, because awake already re-enabled sleep or gave up.
    Done,
}

impl SleepDisabled {
    /// Turns `disablesleep` on and checks that it took. Needs root.
    pub(crate) fn new() -> Result<Self, PmsetError> {
        let lock = RunLock::acquire()?;
        let was_disabled = is_sleep_disabled()?;
        let guard = Guard::disable(&lock, &PMSET_SWITCH)?;
        let disabled = Self {
            restorer: Restorer::Guard(guard),
            was_disabled,
            lock,
        };
        match is_sleep_disabled() {
            Ok(true) => Ok(disabled),
            Ok(false) => Err(PmsetError::after_restore(
                PmsetError::NotApplied,
                disabled.restore(),
            )),
            Err(err) => Err(PmsetError::after_restore(err, disabled.restore())),
        }
    }

    /// Whether something else had already disabled sleep. awake re-enables it anyway.
    pub(crate) fn was_disabled(&self) -> bool {
        self.was_disabled
    }

    pub(crate) fn check(&mut self) -> Result<(), PmsetError> {
        if let Restorer::Guard(guard) = &mut self.restorer
            && let Err(err) = guard.check_alive()
        {
            self.restorer = Restorer::Awake;
            return Err(err);
        }
        if is_sleep_disabled()? {
            Ok(())
        } else {
            Err(PmsetError::Reenabled)
        }
    }

    pub(crate) fn restore(mut self) -> Result<(), PmsetError> {
        self.finish()
    }

    /// Re-enables sleep, and tries once more if that fails.
    fn finish(&mut self) -> Result<(), PmsetError> {
        match mem::replace(&mut self.restorer, Restorer::Done) {
            Restorer::Guard(guard) => guard.restore(&self.lock, &PMSET_SWITCH),
            Restorer::Awake => PMSET_SWITCH.restore_twice(&self.lock),
            Restorer::Done => Ok(()),
        }
    }
}

impl Drop for SleepDisabled {
    fn drop(&mut self) {
        if let Err(err) = self.finish() {
            crate::report_error(&err);
            crate::report_hint(RESTORE_HINT);
        }
    }
}

/// Finds ` SleepDisabled  1` in `pmset -g`, after its `System-wide power settings:` line. The
/// `SleepDisabled` line can be missing while sleep is enabled.
fn parse_sleep_disabled(output: &str) -> Result<bool, ParseError> {
    let mut lines = output
        .lines()
        .skip_while(|line| line.trim_end() != "System-wide power settings:");
    if lines.next().is_none() {
        return Err(ParseError::NoSettings);
    }
    let Some(value) = lines.find_map(|line| {
        let mut tokens = line.split_whitespace();
        (tokens.next() == Some("SleepDisabled")).then(|| tokens.next().unwrap_or_default())
    }) else {
        return Ok(false);
    };
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        other => Err(ParseError::SleepDisabled(other.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_failed_shows_the_first_error_s_cause() {
        let err = PmsetError::RetryFailed {
            first: Box::new(PmsetError::Guard(io::Error::other("broken socket"))),
            retry: Box::new(PmsetError::StillDisabled),
        };
        assert_eq!(
            Chain(&err).to_string(),
            "can't run the process that re-enables sleep if awake is killed: broken socket, and \
             re-enabling sleep failed too: `pmset` accepted `disablesleep 0`, but sleep is still \
             disabled"
        );
    }

    #[test]
    fn sleep_disabled_flag() {
        let enabled = "System-wide power settings:\nCurrently in use:\n standby              1\n";
        assert_eq!(parse_sleep_disabled(enabled), Ok(false));
        let disabled = "System-wide power settings:\n SleepDisabled\t\t1\nCurrently in use:\n";
        assert_eq!(parse_sleep_disabled(disabled), Ok(true));
        let header = "System-wide power settings:\n";
        assert_eq!(
            parse_sleep_disabled(&format!("{header} SleepDisabled\t\t0\n")),
            Ok(false)
        );
        assert_eq!(
            parse_sleep_disabled(&format!("{header} SleepDisabled\n")),
            Err(ParseError::SleepDisabled(String::new()))
        );
        assert_eq!(parse_sleep_disabled(""), Err(ParseError::NoSettings));
        assert_eq!(
            parse_sleep_disabled("Currently in use:\n standby              1\n"),
            Err(ParseError::NoSettings)
        );
    }
}
