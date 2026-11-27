//! Why a run of awake failed, as the user sees it.

use std::time::Duration;

use thiserror::Error;

use super::signals::SignalsError;
use crate::power::{Percent, PowerError};
use crate::sleep::linux::{self, InhibitError};
use crate::sleep::macos::{LidError, PmsetError, RESTORE_HINT};
use crate::sleep::{ReleaseError, SleepError};

#[derive(Debug, Error)]
pub(crate) enum Error {
    #[error("awake only supports macOS and Linux")]
    Unsupported,

    #[error("changing sleep settings needs root")]
    NotRoot,

    #[error(transparent)]
    Signals(#[from] SignalsError),

    #[error("refusing to start on battery power at {charge}, below the limit of {min}")]
    BatteryLow { charge: Percent, min: Percent },

    #[error("a timeout of {} is too long", humantime::format_duration(*.0))]
    TimeoutTooLong(Duration),

    #[error("can't read the power status")]
    Status(#[source] PowerError),

    #[error("refusing to start, because the computer is too hot")]
    TooHot,

    #[error("can't read how hot the computer is")]
    Heat(#[source] PowerError),

    #[error("the computer no longer reports its thermal limits")]
    HeatLost,

    #[error("can't disable sleep")]
    Disable(#[source] SleepError),

    #[error("sleep is no longer disabled")]
    Lost(#[source] SleepError),

    #[error("can't check that sleep is still disabled")]
    Check(#[source] SleepError),

    #[error("can't watch the lid")]
    Lid(#[source] LidError),

    /// Nothing would re-enable sleep if awake were killed, so awake stops.
    #[error(transparent)]
    GuardExited(SleepError),

    /// Sleep may still be disabled after awake exits.
    #[error("can't re-enable sleep")]
    Restore(#[source] PmsetError),

    /// The lock is gone anyway, because awake closed its pipe.
    #[error("can't release the sleep lock")]
    Release(#[source] linux::ReleaseError),
}

impl Error {
    /// The error for a failed [`SleepBlock::check`](crate::sleep::SleepBlock::check).
    pub(crate) fn check(err: SleepError) -> Self {
        if err.is_lost() {
            Self::Lost(err)
        } else if matches!(err, SleepError::Pmset(PmsetError::GuardExited { .. })) {
            Self::GuardExited(err)
        } else {
            Self::Check(err)
        }
    }

    /// What the user can do about the error, printed after it.
    pub(crate) fn hint(&self) -> Option<&'static str> {
        match self {
            Self::NotRoot => Some("run the same command with sudo"),
            Self::TooHot => Some("let it cool down, or pass --ignore-heat"),
            Self::Heat(_) | Self::HeatLost => Some("pass --ignore-heat to run without this check"),
            Self::Restore(PmsetError::Running) => Some(
                "the running awake re-enables sleep when it stops. If none is running, run `sudo \
                 pmset -a disablesleep 0`",
            ),
            Self::Restore(_)
            | Self::Disable(SleepError::Pmset(
                PmsetError::RetryFailed { .. } | PmsetError::DisableTimedOut(_),
            )) => Some(RESTORE_HINT),
            Self::Disable(SleepError::Inhibit(InhibitError::Failed { .. })) => Some(
                "awake needs systemd-logind. If polkit denies the lock, such as over SSH, run \
                 awake with sudo",
            ),
            Self::Unsupported
            | Self::Signals(_)
            | Self::BatteryLow { .. }
            | Self::TimeoutTooLong(_)
            | Self::Status(_)
            | Self::Disable(_)
            | Self::Lost(_)
            | Self::Check(_)
            | Self::Lid(_)
            | Self::GuardExited(_)
            | Self::Release(_) => None,
        }
    }
}

impl From<ReleaseError> for Error {
    fn from(err: ReleaseError) -> Self {
        match err {
            ReleaseError::Pmset(err) => Self::Restore(err),
            ReleaseError::Inhibit(linux::ReleaseError::Lost(err)) => Self::Lost(err.into()),
            ReleaseError::Inhibit(
                err @ (linux::ReleaseError::Wait(_) | linux::ReleaseError::TimedOut(_)),
            ) => Self::Release(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::command::CommandError;

    #[test]
    fn a_timed_out_disable_hints_at_restore() {
        let timed_out = CommandError::TimedOut {
            command: "pmset -a disablesleep 1".to_owned(),
            timeout: Duration::from_secs(10),
        };
        let err = Error::Disable(SleepError::Pmset(PmsetError::DisableTimedOut(timed_out)));
        assert_eq!(err.hint(), Some(RESTORE_HINT));
    }
}
