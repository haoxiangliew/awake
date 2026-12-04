//! The Linux sleep block is a systemd-logind inhibitor lock, held through `systemd-inhibit`.
//!
//! `systemd-inhibit` takes the lock and runs a shell that prints a newline to show the lock is
//! held, then runs `cat`, which waits on a pipe from awake. Closing the pipe ends `cat`, and with
//! it the lock. If awake dies, even by SIGKILL, the kernel closes the pipe, so the lock can't
//! outlive it.
//!
//! Polkit lets an active local session take the lock without root. Other sessions, such as SSH,
//! need root, because `systemd-inhibit` can only ask for a password on a terminal, and its stdin
//! is a pipe.

use std::io::{self, Read as _};
use std::io::{PipeReader, PipeWriter};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::system::command::{self, RESUME_TOKEN, Stderr, TRUSTED_PATH};

const PROGRAM: &str = "systemd-inhibit";

/// What a lock blocks. Each lock is its own `systemd-inhibit`, so awake can drop the idle lock and
/// keep the sleep lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lock {
    /// Sleep, and suspend on lid close.
    Sleep,
    /// Idle actions. Desktops that honor it, such as KDE Plasma, keep the screen on.
    Idle,
}

impl Lock {
    fn args(self) -> [&'static str; 7] {
        let (what, why) = match self {
            Self::Sleep => ("--what=sleep:handle-lid-switch", "--why=awake is running"),
            Self::Idle => ("--what=idle", "--why=awake keeps the display on"),
        };
        [
            what,
            "--who=awake",
            why,
            "--mode=block",
            "/bin/sh",
            "-c",
            // `cat` must not keep `systemd-inhibit`'s stderr open. Otherwise, if
            // `systemd-inhibit` dies, reading its stderr waits for `cat`, which waits for awake.
            "echo && exec cat >/dev/null 2>&1",
        ]
    }
}

#[derive(Debug, Error)]
pub(crate) enum InhibitError {
    #[error("can't find `systemd-inhibit`, which awake needs to block sleep on Linux")]
    NotFound,

    #[error("can't run `systemd-inhibit`")]
    Spawn(#[source] io::Error),

    #[error("`systemd-inhibit` failed with {status}{stderr}")]
    Failed { status: ExitStatus, stderr: Stderr },

    #[error(
        "`systemd-inhibit` gave no answer and didn't exit within {}",
        humantime::format_duration(*.0)
    )]
    TimedOut(Duration),

    /// The lock process ended while awake still needed it, so sleep is no longer blocked.
    #[error("`systemd-inhibit` exited with {status}{stderr}")]
    Exited { status: ExitStatus, stderr: Stderr },

    #[error("can't talk to `systemd-inhibit`")]
    Io(#[source] io::Error),
}

/// The lock is gone either way, because the pipe is closed.
#[derive(Debug, Error)]
pub(crate) enum ReleaseError {
    /// The lock ended before awake released it, and [`Inhibitor::check`] didn't report it.
    #[error(transparent)]
    Lost(InhibitError),

    #[error("can't wait for `systemd-inhibit` to end")]
    Wait(#[source] io::Error),

    #[error(
        "`systemd-inhibit` didn't end within {}, so awake killed it",
        humantime::format_duration(*.0)
    )]
    TimedOut(Duration),
}

/// A started `systemd-inhibit` that logind hasn't answered yet.
#[derive(Debug)]
#[must_use = "the lock request is cancelled as soon as this is dropped"]
pub(crate) struct Pending {
    inhibitor: Inhibitor,
    stdout: PipeReader,
}

impl Pending {
    /// Runs `command`, which must act like `systemd-inhibit`, with the arguments for `lock`.
    fn spawn(mut command: Command, lock: Lock) -> Result<Self, InhibitError> {
        let (child_stdin, stdin) = io::pipe().map_err(InhibitError::Spawn)?;
        let (stdout, child_stdout) = io::pipe().map_err(InhibitError::Spawn)?;
        let child = command
            .args(lock.args())
            .env("PATH", TRUSTED_PATH)
            .env_remove(RESUME_TOKEN)
            .stdin(child_stdin)
            .stdout(child_stdout)
            .stderr(Stdio::piped())
            // Its own process group, so Ctrl-C in the terminal reaches only awake, which then
            // releases the lock itself.
            .process_group(0)
            .spawn()
            .map_err(|err| {
                if err.kind() == io::ErrorKind::NotFound {
                    InhibitError::NotFound
                } else {
                    InhibitError::Spawn(err)
                }
            })?;
        // `command` holds awake's copy of the child's stdout, so reading it would never reach
        // the end of file.
        drop(command);
        Ok(Self {
            inhibitor: Inhibitor {
                child,
                stdin: Some(stdin),
                held: false,
                lost: false,
            },
            stdout,
        })
    }

    /// Blocks until logind answers, so wait until [`as_fd`](AsFd::as_fd) is readable first.
    pub(crate) fn finish(self) -> Result<Inhibitor, InhibitError> {
        self.finish_within(command::TIMEOUT)
    }

    /// Like [`finish`](Self::finish), but a failed `systemd-inhibit` has `timeout` to exit.
    fn finish_within(mut self, timeout: Duration) -> Result<Inhibitor, InhibitError> {
        // `systemd-inhibit` runs the shell only once it holds the lock, so the newline means
        // the lock is held, and end of file means it failed.
        let mut ready = [0; 1];
        if self.stdout.read(&mut ready).map_err(InhibitError::Io)? == 1 {
            self.inhibitor.held = true;
            return Ok(self.inhibitor);
        }
        let child = &mut self.inhibitor.child;
        let (status, stderr) = Stderr::wait_until(child, Instant::now() + timeout)
            .map_err(InhibitError::Io)?
            .ok_or(InhibitError::TimedOut(timeout))?;
        Err(InhibitError::Failed { status, stderr })
    }
}

impl AsFd for Pending {
    /// Readable once logind answers.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stdout.as_fd()
    }
}

#[derive(Debug)]
#[must_use = "sleep is unblocked as soon as this is dropped"]
pub(crate) struct Inhibitor {
    child: Child,
    /// The pipe `cat` waits on. `None` once released.
    stdin: Option<PipeWriter>,
    /// Whether logind granted the lock. Until then, closing the pipe doesn't end
    /// `systemd-inhibit`.
    held: bool,
    /// Whether [`check`](Self::check) already reported that the lock ended.
    lost: bool,
}

impl Inhibitor {
    pub(crate) fn start(lock: Lock) -> Result<Pending, InhibitError> {
        Pending::spawn(Command::new(PROGRAM), lock)
    }

    pub(crate) fn check(&mut self) -> Result<(), InhibitError> {
        let Some((status, stderr)) = Stderr::try_wait(&mut self.child).map_err(InhibitError::Io)?
        else {
            return Ok(());
        };
        self.lost = true;
        Err(InhibitError::Exited { status, stderr })
    }

    pub(crate) fn release(self) -> Result<(), ReleaseError> {
        self.release_within(command::TIMEOUT)
    }

    fn release_within(mut self, timeout: Duration) -> Result<(), ReleaseError> {
        let Some((status, stderr)) = self.end(timeout).map_err(ReleaseError::Wait)? else {
            return Err(ReleaseError::TimedOut(timeout));
        };
        if status.success() || self.lost {
            Ok(())
        } else {
            Err(ReleaseError::Lost(InhibitError::Exited { status, stderr }))
        }
    }

    /// Closes the pipe, which releases the lock. `None` if `systemd-inhibit` didn't end within
    /// `timeout`, so awake killed it.
    fn end(&mut self, timeout: Duration) -> io::Result<Option<(ExitStatus, Stderr)>> {
        drop(self.stdin.take());
        let ended = Stderr::wait_until(&mut self.child, Instant::now() + timeout);
        if !matches!(ended, Ok(Some(_))) {
            // An error means the process already ended.
            drop(self.child.kill());
        }
        ended
    }
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        if !self.held {
            // An error means the process already ended.
            drop(self.child.kill());
        }
        if self.stdin.is_some() {
            // This only reaps the process. The lock is gone once the pipe closes.
            drop(self.end(command::TIMEOUT));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::time::{Duration, Instant};

    use super::*;

    /// A fake `systemd-inhibit` that runs `script` with the real arguments as `$1`, `$2` and so on.
    /// `script` gets the test's `PATH` back, because the Nix sandbox has no `cat` or `sleep` in
    /// [`TRUSTED_PATH`].
    fn fake(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &format!(r#"PATH="$TEST_PATH"; {script}"#), PROGRAM])
            .env("TEST_PATH", std::env::var_os("PATH").unwrap_or_default());
        command
    }

    fn take(command: Command) -> Result<Inhibitor, InhibitError> {
        Pending::spawn(command, Lock::Sleep)?.finish()
    }

    /// Acts like `systemd-inhibit` granting the lock. It skips the options and runs the command.
    const GRANTS: &str = r#"shift 4; exec "$@""#;

    #[test]
    fn holds_the_lock_until_released() -> anyhow::Result<()> {
        let mut inhibitor = take(fake(GRANTS))?;
        inhibitor.check()?;
        inhibitor.check()?;
        inhibitor.release()?;
        Ok(())
    }

    #[test]
    fn dropping_releases_the_lock() -> anyhow::Result<()> {
        drop(take(fake(GRANTS))?);
        Ok(())
    }

    fn answers_within(pending: &Pending, timeout: Duration) -> anyhow::Result<bool> {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = [PollFd::new(pending, PollFlags::IN)];
        Ok(poll(&mut fds, Some(&Timespec::try_from(timeout)?))? == 1)
    }

    #[test]
    fn readable_only_once_logind_answers() -> anyhow::Result<()> {
        let unanswered = Pending::spawn(fake("exec sleep 30"), Lock::Sleep)?;
        assert!(!answers_within(&unanswered, Duration::from_millis(50))?);
        let granted = Pending::spawn(fake(GRANTS), Lock::Sleep)?;
        assert!(answers_within(&granted, Duration::from_secs(5))?);
        granted.finish()?.release()?;
        Ok(())
    }

    #[test]
    fn dropping_an_unanswered_request_kills_it() -> anyhow::Result<()> {
        let started = Instant::now();
        drop(Pending::spawn(fake("exec sleep 30"), Lock::Sleep)?);
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn reports_a_refused_lock() -> anyhow::Result<()> {
        let refuses = "echo 'Failed to inhibit: Access denied' >&2; exit 1";
        match take(fake(refuses)) {
            Err(InhibitError::Failed { status, stderr }) => {
                assert_eq!(status.code(), Some(1));
                assert_eq!(stderr.to_string(), ": Failed to inhibit: Access denied");
                Ok(())
            }
            other => anyhow::bail!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn notices_a_lost_lock_whose_command_outlives_it() -> anyhow::Result<()> {
        // Runs the command as a child, which outlives a killed `systemd-inhibit`.
        let mut inhibitor = take(fake(r#"shift 4; "$@"; exit $?"#))?;
        inhibitor.child.kill()?;
        inhibitor.child.wait()?;
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let checked = inhibitor.check();
            drop(sender.send((checked, inhibitor)));
        });
        let (checked, inhibitor) = receiver
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_timeout| anyhow::anyhow!("check() hung"))?;
        match checked {
            Err(InhibitError::Exited { status, .. }) => {
                assert_eq!(status.signal(), Some(9));
            }
            other => anyhow::bail!("expected Exited, got {other:?}"),
        }
        inhibitor.release()?;
        Ok(())
    }

    #[test]
    fn notices_a_lost_lock() -> anyhow::Result<()> {
        let mut inhibitor = take(fake("echo; echo 'connection lost' >&2; exit 3"))?;
        inhibitor.child.wait()?;
        match inhibitor.check() {
            Err(InhibitError::Exited { status, stderr }) => {
                assert_eq!(status.code(), Some(3));
                assert_eq!(stderr.to_string(), ": connection lost");
            }
            other => anyhow::bail!("expected Exited, got {other:?}"),
        }
        inhibitor.release()?;
        Ok(())
    }

    #[test]
    fn release_reports_a_lock_lost_since_the_last_check() -> anyhow::Result<()> {
        let mut inhibitor = take(fake("echo; exit 3"))?;
        inhibitor.child.wait()?;
        match inhibitor.release() {
            Err(ReleaseError::Lost(InhibitError::Exited { status, .. })) => {
                assert_eq!(status.code(), Some(3));
                Ok(())
            }
            other => anyhow::bail!("expected Exited, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_systemd_inhibit_that_doesnt_exit_times_out() -> anyhow::Result<()> {
        let pending = Pending::spawn(fake("exec >&-; exec sleep 30"), Lock::Sleep)?;
        let started = Instant::now();
        assert!(matches!(
            pending.finish_within(Duration::from_millis(100)),
            Err(InhibitError::TimedOut(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn release_kills_a_stuck_systemd_inhibit() -> anyhow::Result<()> {
        let inhibitor = take(fake("echo; exec sleep 30"))?;
        let started = Instant::now();
        assert!(matches!(
            inhibitor.release_within(Duration::from_millis(100)),
            Err(ReleaseError::TimedOut(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
        Ok(())
    }

    #[test]
    fn leaves_out_empty_stderr() -> anyhow::Result<()> {
        match take(fake("exit 1")) {
            Err(err @ InhibitError::Failed { .. }) => {
                assert_eq!(
                    err.to_string(),
                    "`systemd-inhibit` failed with exit status: 1"
                );
                Ok(())
            }
            other => anyhow::bail!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn runs_with_the_trusted_path() -> anyhow::Result<()> {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", r#"echo "$PATH" >&2; exit 1"#]);
        match take(command) {
            Err(InhibitError::Failed { stderr, .. }) => {
                assert_eq!(stderr.to_string(), format!(": {TRUSTED_PATH}"));
                Ok(())
            }
            other => anyhow::bail!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn reports_a_missing_systemd_inhibit() {
        let missing = Command::new("/nonexistent/systemd-inhibit");
        assert!(matches!(take(missing), Err(InhibitError::NotFound)));
    }
}
