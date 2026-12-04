//! Keeping the display on while awake runs, which `--display` and the `d` key turn on and off.
//!
//! On macOS, `caffeinate -d` holds an assertion that stops the display from sleeping when idle.
//! `-w` ends it with awake, even on SIGKILL. On Linux, a logind idle lock asks the desktop to keep
//! the screen on, and ends with awake like the sleep lock.

use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::Instant;

use thiserror::Error;

use super::linux::{InhibitError, Inhibitor, Lock, Pending};
use crate::system::Platform;
use crate::system::command::{self, RESUME_TOKEN, Stderr};

const CAFFEINATE: &str = "/usr/bin/caffeinate";

#[derive(Debug, Error)]
pub(crate) enum KeepOnError {
    #[error("can't run `caffeinate`")]
    Caffeinate(#[source] io::Error),

    #[error("`caffeinate` exited with {status}{stderr}")]
    CaffeinateExited { status: ExitStatus, stderr: Stderr },

    #[error(transparent)]
    Inhibit(#[from] InhibitError),
}

/// macOS keeps the display on at once. On Linux, logind answers later.
#[derive(Debug)]
pub(crate) enum KeepingOn {
    On(DisplayOn),
    Pending(Pending),
}

pub(crate) fn keep_on(platform: Platform) -> Result<KeepingOn, KeepOnError> {
    match platform {
        Platform::MacOs => {
            let caffeinate = caffeinate(Command::new(CAFFEINATE))?;
            Ok(KeepingOn::On(DisplayOn::Caffeinate(caffeinate)))
        }
        Platform::Linux => Ok(KeepingOn::Pending(Inhibitor::start(Lock::Idle)?)),
    }
}

/// Runs `command`, which must act like `caffeinate`, until awake exits.
fn caffeinate(mut command: Command) -> Result<Child, KeepOnError> {
    command
        .arg("-d")
        .arg("-w")
        .arg(std::process::id().to_string())
        .env_remove(RESUME_TOKEN)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // Its own process group, so Ctrl-C in the terminal reaches only awake.
        .process_group(0)
        .spawn()
        .map_err(KeepOnError::Caffeinate)
}

#[derive(Debug)]
#[must_use = "the display may sleep as soon as this is dropped"]
pub(crate) enum DisplayOn {
    Caffeinate(Child),
    Idle(Inhibitor),
}

impl DisplayOn {
    /// Fails once the display may sleep again.
    pub(crate) fn check(&mut self) -> Result<(), KeepOnError> {
        match self {
            Self::Caffeinate(child) => {
                match Stderr::try_wait(child).map_err(KeepOnError::Caffeinate)? {
                    Some((status, stderr)) => Err(KeepOnError::CaffeinateExited { status, stderr }),
                    None => Ok(()),
                }
            }
            Self::Idle(inhibitor) => Ok(inhibitor.check()?),
        }
    }
}

impl Drop for DisplayOn {
    fn drop(&mut self) {
        // The idle lock releases itself when dropped.
        if let Self::Caffeinate(child) = self {
            // An error means the process already ended.
            drop(child.kill());
            // This only reaps the process, and not for long, because a process stuck in the
            // kernel can ignore SIGKILL.
            drop(Stderr::wait_until(child, Instant::now() + command::TIMEOUT));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn fake(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script, "caffeinate"]);
        command
    }

    #[test]
    fn keeps_the_display_on_until_dropped() -> anyhow::Result<()> {
        // Stops itself, so it only ends when it is killed.
        let mut on = DisplayOn::Caffeinate(caffeinate(fake("kill -STOP $$"))?);
        on.check()?;
        let started = Instant::now();
        drop(on);
        // Dropping it waits for it to end, which takes `command::TIMEOUT` unless it is killed.
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn fails_once_caffeinate_has_exited() -> anyhow::Result<()> {
        let mut child = caffeinate(fake(r#"echo "$*" >&2; exit 3"#))?;
        child.wait()?;
        let mut on = DisplayOn::Caffeinate(child);
        match on.check() {
            Err(KeepOnError::CaffeinateExited { status, stderr }) => {
                assert_eq!(status.code(), Some(3));
                // The display, for as long as awake runs.
                assert_eq!(
                    stderr.to_string(),
                    format!(": -d -w {}", std::process::id())
                );
                Ok(())
            }
            other => anyhow::bail!("expected CaffeinateExited, got {other:?}"),
        }
    }
}
