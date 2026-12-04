//! Blocking system sleep. [`system`](crate::system) shows how macOS and Linux differ.

pub(crate) mod display;
pub(crate) mod linux;
pub(crate) mod macos;

use thiserror::Error;

use self::linux::{InhibitError, Inhibitor, Lock, Pending};
use self::macos::{Lid, PmsetError, SleepDisabled};
use crate::system::Platform;
use crate::system::display::DisplayError;

#[derive(Debug, Error)]
pub(crate) enum SleepError {
    #[error(transparent)]
    Pmset(#[from] PmsetError),

    #[error(transparent)]
    Inhibit(#[from] InhibitError),
}

impl SleepError {
    /// Whether sleep is no longer blocked, rather than awake failing to check.
    pub(crate) fn is_lost(&self) -> bool {
        match self {
            Self::Pmset(err) => {
                matches!(err, PmsetError::Reenabled)
            }
            Self::Inhibit(err) => matches!(err, InhibitError::Exited { .. }),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum ReleaseError {
    #[error(transparent)]
    Pmset(PmsetError),

    #[error(transparent)]
    Inhibit(linux::ReleaseError),
}

/// Only macOS needs awake to turn the display off. Looking for an external display takes a moment,
/// so awake does this before its last check for a stop.
pub(crate) fn watch_lid(platform: Platform, has_lid: bool) -> Result<Option<Lid>, DisplayError> {
    match platform {
        Platform::MacOs if has_lid => Lid::new().map(Some),
        Platform::MacOs | Platform::Linux => Ok(None),
    }
}

/// macOS blocks sleep at once. On Linux, logind answers later.
pub(crate) fn block(platform: Platform) -> Result<Blocking, SleepError> {
    match platform {
        Platform::MacOs => Ok(Blocking::Blocked(SleepBlock::Pmset(SleepDisabled::new()?))),
        Platform::Linux => Ok(Blocking::Pending(Inhibitor::start(Lock::Sleep)?)),
    }
}

#[derive(Debug)]
pub(crate) enum Blocking {
    Blocked(SleepBlock),
    Pending(Pending),
}

#[derive(Debug)]
#[must_use = "sleep is unblocked as soon as this is dropped"]
pub(crate) enum SleepBlock {
    Pmset(SleepDisabled),
    Inhibit(Inhibitor),
}

impl SleepBlock {
    /// Whether something else had already disabled sleep in a way awake will undo. Only macOS
    /// has such a setting. Linux locks belong to their holders, and awake leaves them alone.
    pub(crate) fn was_disabled(&self) -> bool {
        match self {
            Self::Pmset(disabled) => disabled.was_disabled(),
            Self::Inhibit(_) => false,
        }
    }

    /// [`SleepError::is_lost`] tells a lost block from a failed check.
    pub(crate) fn check(&mut self) -> Result<(), SleepError> {
        match self {
            Self::Pmset(disabled) => Ok(disabled.check()?),
            Self::Inhibit(inhibitor) => Ok(inhibitor.check()?),
        }
    }

    /// What awake reports once it unblocks sleep. On Linux, another process may still block
    /// sleep.
    pub(crate) fn released(&self) -> &'static str {
        match self {
            Self::Pmset(_) => "sleep re-enabled",
            Self::Inhibit(_) => "sleep lock released",
        }
    }

    pub(crate) fn release(self) -> Result<(), ReleaseError> {
        match self {
            Self::Pmset(disabled) => disabled.restore().map_err(ReleaseError::Pmset),
            Self::Inhibit(inhibitor) => inhibitor.release().map_err(ReleaseError::Inhibit),
        }
    }
}
