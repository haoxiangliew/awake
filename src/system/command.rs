use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::string::FromUtf8Error;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use thiserror::Error;

/// Where to find Linux programs such as `systemd-inhibit` and `cat`. awake may run as root through
/// sudo, so it never uses the caller's `PATH`. NixOS keeps them in `/run/current-system/sw/bin`.
pub(crate) const TRUSTED_PATH: &str = "/run/current-system/sw/bin:/usr/bin:/bin";

/// The secret a terminal gives awake to report how to resume it. Only awake reports, so every
/// process it starts runs without it. Otherwise a child could make the terminal run its own command
/// after a restart.
pub(crate) const RESUME_TOKEN: &str = "OSC7577_TOKEN";

/// `pmset` normally takes well under a second.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub(crate) enum CommandError {
    #[error("can't run `{command}`")]
    Spawn {
        command: String,
        #[source]
        source: io::Error,
    },

    #[error("`{command}` failed with {status}{stderr}")]
    Failed {
        command: String,
        status: ExitStatus,
        stderr: Stderr,
    },

    #[error("`{command}` printed invalid UTF-8")]
    Output {
        command: String,
        #[source]
        source: FromUtf8Error,
    },

    #[error("`{command}` didn't finish within {}", humantime::format_duration(*.timeout))]
    TimedOut { command: String, timeout: Duration },

    #[error("can't read the output of `{command}`")]
    Read {
        command: String,
        #[source]
        source: io::Error,
    },
}

/// Returns the stdout of `command`.
pub(crate) fn run(command: Command, stdin: Stdio) -> Result<String, CommandError> {
    run_within(command, stdin, TIMEOUT)
}

/// Give `program` as an absolute path, so `sudo` and a changed `PATH` can't run another one.
pub(crate) fn output(program: &str, args: &[&str]) -> Result<String, CommandError> {
    let mut command = Command::new(program);
    command.args(args);
    run(command, Stdio::null())
}

/// Kills `command` after `timeout`, but doesn't wait for it, because a command stuck in the kernel
/// can ignore SIGKILL until it returns.
fn run_within(
    mut command: Command,
    stdin: Stdio,
    timeout: Duration,
) -> Result<String, CommandError> {
    let deadline = Instant::now() + timeout;
    let spawn_error = |command: &Command, source| CommandError::Spawn {
        command: label(command),
        source,
    };
    let ((stdout, child_stdout), (stderr, child_stderr)) = io::pipe()
        .and_then(|stdout| Ok((stdout, io::pipe()?)))
        .map_err(|source| spawn_error(&command, source))?;
    let spawned = command
        .env_remove(RESUME_TOKEN)
        .stdin(stdin)
        .stdout(child_stdout)
        .stderr(child_stderr)
        // Its own process group, so Ctrl-C in the terminal can't kill it.
        .process_group(0)
        .spawn();
    // Replacing the pipes' write ends in `command` closes them, so reading can reach their end.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = spawned.map_err(|source| spawn_error(&command, source))?;
    let finished = read_all([stdout, stderr], deadline).and_then(|output| {
        let Some(output) = output else {
            return Ok(None);
        };
        Ok(exit_by(&mut child, deadline)?.map(|status| (status, output)))
    });
    let (status, [stdout, stderr]) = match finished {
        Ok(Some(finished)) => finished,
        Ok(None) => {
            // An error means it has already exited.
            drop(child.kill());
            return Err(timed_out(&command, timeout));
        }
        Err(source) => {
            drop(child.kill());
            return Err(CommandError::Read {
                command: label(&command),
                source,
            });
        }
    };
    if !status.success() {
        return Err(failed(&command, status, Stderr::new(&stderr)));
    }
    String::from_utf8(stdout).map_err(|source| CommandError::Output {
        command: label(&command),
        source,
    })
}

/// `None` once `deadline` passes.
fn read_all<R: AsFd + Read, const N: usize>(
    pipes: [R; N],
    deadline: Instant,
) -> io::Result<Option<[Vec<u8>; N]>> {
    let mut outputs = pipes.map(Output::new);
    while outputs.iter().any(|output| output.pipe.is_some()) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let left = Timespec::try_from(left).map_err(io::Error::other)?;
        let mut fds: Vec<PollFd<'_>> = outputs
            .iter()
            .filter_map(|output| output.pipe.as_ref())
            .map(|pipe| PollFd::new(pipe, PollFlags::IN))
            .collect();
        match poll(&mut fds, Some(&left)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
        let ready: Vec<bool> = fds.iter().map(|fd| !fd.revents().is_empty()).collect();
        let open = outputs.iter_mut().filter(|output| output.pipe.is_some());
        for (output, ready) in open.zip(ready) {
            if ready {
                output.read()?;
            }
        }
    }
    Ok(Some(outputs.map(|output| output.bytes)))
}

/// `None` once `deadline` passes.
fn exit_by(child: &mut Child, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        // A child usually exits right after its pipes close, so this rarely sleeps more than once.
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Output<R> {
    /// `None` once the pipe reached its end.
    pipe: Option<R>,
    bytes: Vec<u8>,
}

impl<R: Read> Output<R> {
    fn new(pipe: R) -> Self {
        Self {
            pipe: Some(pipe),
            bytes: Vec::new(),
        }
    }

    /// Call it only once `poll` shows the pipe is ready.
    fn read(&mut self) -> io::Result<()> {
        let Some(pipe) = &mut self.pipe else {
            return Ok(());
        };
        let mut chunk = [0; 4096];
        let read = pipe.read(&mut chunk)?;
        match chunk.get(..read) {
            Some([]) | None => self.pipe = None,
            Some(bytes) => self.bytes.extend_from_slice(bytes),
        }
        Ok(())
    }
}

pub(crate) fn timed_out(command: &Command, timeout: Duration) -> CommandError {
    CommandError::TimedOut {
        command: label(command),
        timeout,
    }
}

pub(crate) fn failed(command: &Command, status: ExitStatus, stderr: Stderr) -> CommandError {
    CommandError::Failed {
        command: label(command),
        status,
        stderr,
    }
}

/// Names `command` in errors, such as `pmset -g batt`.
fn label(command: &Command) -> String {
    let program = command.get_program();
    let name = Path::new(program).file_name().unwrap_or(program);
    std::iter::once(name)
        .chain(command.get_args())
        .map(OsStr::to_string_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A command's trimmed stderr. It shows as `: text` at the end of an error message, or not at all
/// when empty.
#[derive(Debug)]
pub(crate) struct Stderr(String);

impl Stderr {
    pub(crate) fn new(bytes: &[u8]) -> Self {
        Self(String::from_utf8_lossy(bytes).trim().to_owned())
    }

    /// A failed read becomes the text, so callers keep the exit status.
    fn read(child: &mut Child) -> Self {
        let Some(mut pipe) = child.stderr.take() else {
            return Self(String::new());
        };
        let mut stderr = Vec::new();
        match pipe.read_to_end(&mut stderr) {
            Ok(_) => Self::new(&stderr),
            Err(err) => Self(format!("can't read its stderr: {err}")),
        }
    }

    /// `None` once `deadline` passes.
    pub(crate) fn wait_until(
        child: &mut Child,
        deadline: Instant,
    ) -> io::Result<Option<(ExitStatus, Self)>> {
        let stderr = match child.stderr.take() {
            Some(pipe) => match read_all([pipe], deadline)? {
                Some([bytes]) => Self::new(&bytes),
                None => return Ok(None),
            },
            None => Self(String::new()),
        };
        Ok(exit_by(child, deadline)?.map(|status| (status, stderr)))
    }

    pub(crate) fn try_wait(child: &mut Child) -> io::Result<Option<(ExitStatus, Self)>> {
        Ok(child.try_wait()?.map(|status| (status, Self::read(child))))
    }
}

impl fmt::Display for Stderr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            Ok(())
        } else {
            write!(f, ": {}", self.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn returns_stdout_and_reports_stderr() -> anyhow::Result<()> {
        assert_eq!(run(sh("echo out; echo err >&2"), Stdio::null())?, "out\n");
        match run(sh("echo denied >&2; exit 3"), Stdio::null()) {
            Err(CommandError::Failed { status, stderr, .. }) => {
                assert_eq!(status.code(), Some(3));
                assert_eq!(stderr.to_string(), ": denied");
                Ok(())
            }
            other => anyhow::bail!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_hung_command_times_out() -> anyhow::Result<()> {
        // The second one closes its pipes first, so only its exit is late.
        for script in ["exec sleep 30", "exec >&- 2>&-; exec sleep 30"] {
            let started = Instant::now();
            let timeout = Duration::from_millis(100);
            match run_within(sh(script), Stdio::null(), timeout) {
                Err(CommandError::TimedOut { .. }) => {}
                other => anyhow::bail!("{script}: expected TimedOut, got {other:?}"),
            }
            assert!(started.elapsed() < Duration::from_secs(5), "{script}");
        }
        Ok(())
    }
}
