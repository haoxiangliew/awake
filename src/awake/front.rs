//! The awake that a user starts on macOS, where only root can disable sleep.
//!
//! It runs awake again as root through `sudo`, and stays in front of it to report how to resume
//! awake. `sudo` doesn't pass on the terminal's token, so the root awake writes its resume state
//! to a pipe, and the front reports it.
//!
//! A user can't signal the root awake. So when a signal stops the front, it closes the pipe, and
//! the root awake stops at its next write. `sudo` can still be signalled while it asks for the
//! password, so the front ends it then.

use std::env;
use std::ffi::OsString;
use std::io::{self, ErrorKind, PipeReader, Read as _};
use std::os::fd::AsFd as _;
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus};

use rustix::process::{Pid, kill_process};
use thiserror::Error;

use super::resume::Resume;
use super::signals::{Signal, StopSignals, Wake};
use super::{CHECK_INTERVAL, Error};
use crate::system::command::RESUME_TOKEN;

const SUDO: &str = "/usr/bin/sudo";

/// Makes the root awake write its resume state to stdout.
const REPORT_STATE: &str = "--report-state";

#[derive(Debug, Error)]
pub(crate) enum FrontError {
    #[error("can't find the awake program")]
    Program(#[source] io::Error),

    #[error("can't run `sudo`")]
    Sudo(#[source] io::Error),

    #[error("can't read from the awake that runs as root")]
    Read(#[source] io::Error),

    #[error("can't wait for `sudo` to end")]
    Wait(#[source] io::Error),
}

/// Runs awake as root with the same arguments, and exits like it. `report_state` is whether the
/// root awake can be resumed.
pub(super) fn run(report_state: bool) -> Result<ExitCode, Error> {
    // Before `sudo` starts, so a signal can't end the front while the root awake still runs.
    let signals = StopSignals::listen()?;
    let program = env::current_exe().map_err(FrontError::Program)?;
    let sudo = root_command(&program, env::args_os().skip(1), report_state);
    let mut resume = report_state.then(Resume::new).flatten();
    let (exit, signal) = run_root(sudo, &signals, |state| {
        if let Some(resume) = &mut resume {
            resume.send(state);
        }
    })?;
    if let Some(resume) = resume {
        resume.finish(signal);
    }
    let code = exit.code().and_then(|code| u8::try_from(code).ok());
    Ok(code.map_or(ExitCode::FAILURE, ExitCode::from))
}

fn root_command(
    program: &Path,
    args: impl Iterator<Item = OsString>,
    report_state: bool,
) -> Command {
    let mut sudo = Command::new(SUDO);
    // As root even if sudo's default is another user, so the awake it runs doesn't run `sudo`
    // again. The full path, because `sudo` may search another `PATH`.
    sudo.args(["-u", "root", "--"]).arg(program);
    // Before the user's arguments, which may end in `--`.
    if report_state {
        sudo.arg(REPORT_STATE);
    }
    sudo.args(args);
    sudo
}

/// Runs `sudo`, which must run the root awake, and passes each resume state to `report`. Returns
/// how `sudo` ended, and the signal that stopped the front, if one did.
fn run_root(
    mut sudo: Command,
    signals: &StopSignals,
    report: impl FnMut(&str),
) -> Result<(ExitStatus, Option<Signal>), Error> {
    let (states, stdout) = io::pipe().map_err(FrontError::Sudo)?;
    let mut child = sudo
        .env_remove(RESUME_TOKEN)
        .stdout(stdout)
        .spawn()
        .map_err(FrontError::Sudo)?;
    // `sudo` holds the front's copy of the pipe's write end, so reading would never reach the end.
    drop(sudo);
    // Closes the pipe, so the root awake stops even if the signal reached only the front.
    let stopped = read_states(states, signals, report);
    if matches!(stopped, Ok(Some(_))) {
        end_prompt(&child);
    }
    let exit = child.wait().map_err(FrontError::Wait)?;
    Ok((exit, stopped?))
}

/// Ends a `sudo` that still asks for the password, when the signal reached only the front. Not
/// SIGKILL, so `sudo` turns the terminal's echo back on.
fn end_prompt(sudo: &Child) {
    let pid = i32::try_from(sudo.id()).ok().and_then(Pid::from_raw);
    if let Some(pid) = pid {
        // It fails once `sudo` runs awake, because `sudo` is root by then. The closed pipe
        // stops that awake.
        kill_process(pid, rustix::process::Signal::TERM).unwrap_or_default();
    }
}

/// Returns the signal that stopped the front, or `None` once the root awake has exited.
fn read_states(
    mut states: PipeReader,
    signals: &StopSignals,
    mut report: impl FnMut(&str),
) -> Result<Option<Signal>, Error> {
    let mut unread = Vec::new();
    loop {
        match signals.wait(Some(states.as_fd()), CHECK_INTERVAL)? {
            Wake::Signal(signal) => return Ok(Some(signal)),
            Wake::Timeout => continue,
            Wake::Ready => {}
        }
        let mut chunk = [0; 256];
        match states.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(read) => unread.extend_from_slice(chunk.get(..read).unwrap_or_default()),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(FrontError::Read(err).into()),
        }
        while let Some(end) = unread.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = unread.drain(..=end).collect();
            if let Some(state) = state_in(&line) {
                report(state);
            }
        }
    }
}

/// The resume state in a line of the root awake's stdout. `None` for anything else, which the
/// front must not pass on to the terminal.
fn state_in(line: &[u8]) -> Option<&str> {
    let state = str::from_utf8(line.strip_suffix(b"\n")?).ok()?;
    let is_id = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    (!state.is_empty() && state.bytes().all(is_id)).then_some(state)
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;

    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

    use super::*;
    use crate::cli::{self, Run};

    fn fake(script: &str) -> Command {
        let mut sudo = Command::new("/bin/sh");
        sudo.args(["-c", script, "sudo"]);
        sudo
    }

    fn states_of(
        script: &str,
        signal: Option<i32>,
    ) -> anyhow::Result<(ExitStatus, Option<Signal>, Vec<String>)> {
        let (signals, _writer) = StopSignals::fake(signal)?;
        let mut states = Vec::new();
        let (exit, signal) = run_root(fake(script), &signals, |state| {
            states.push(state.to_owned());
        })?;
        Ok((exit, signal, states))
    }

    #[test]
    fn passes_on_each_state_and_exits_like_the_root_awake() -> anyhow::Result<()> {
        let script = "echo b20_d20_u1800_h300_soff; printf 'b20_d20_u1800'; echo _h300_son; exit 3";
        let (exit, signal, states) = states_of(script, None)?;
        assert_eq!(exit.code(), Some(3));
        assert_eq!(signal, None);
        assert_eq!(
            states,
            ["b20_d20_u1800_h300_soff", "b20_d20_u1800_h300_son"]
        );
        Ok(())
    }

    #[test]
    fn passes_on_only_resume_states() -> anyhow::Result<()> {
        // An empty line, two words, a terminal sequence, a state, and a line without its end.
        let script = r"echo; echo 'two words'; printf '\033]7577;x\033\\\n'; echo b20; printf cut";
        let (exit, _, states) = states_of(script, None)?;
        assert!(exit.success());
        assert_eq!(states, ["b20"]);
        Ok(())
    }

    #[test]
    fn a_signal_closes_the_pipe_and_waits_for_the_root_awake() -> anyhow::Result<()> {
        // Like the root awake, it can't be signalled, and stops once a write fails.
        let script = "trap '' TERM; while echo b20_d20_u1800_h300_soff; do :; done 2>/dev/null";
        for signal in [SIGINT, SIGHUP] {
            let (exit, stopped, _) = states_of(script, Some(signal))?;
            assert!(!exit.success(), "{exit}");
            assert!(
                stopped.is_some_and(|stopped| stopped.ends_terminal() == (signal == SIGHUP)),
                "{stopped:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_signal_ends_a_sudo_that_still_asks_for_the_password() -> anyhow::Result<()> {
        // Like `sudo` at its prompt, it writes nothing, so a closed pipe doesn't end it. It gives
        // up after a while, so the test fails instead of hanging.
        let script = "trap 'exit 9' TERM; i=0; while [ $i -lt 3000000 ]; do i=$((i+1)); done";
        let (exit, stopped, _) = states_of(script, Some(SIGINT))?;
        assert!(stopped.is_some());
        // The signal can come before the script sets its trap.
        assert!(
            exit.code() == Some(9) || exit.signal() == Some(SIGTERM),
            "{exit}"
        );
        Ok(())
    }

    #[test]
    fn the_root_awake_reads_its_option_before_the_arguments() -> anyhow::Result<()> {
        let program = Path::new("/nix/bin/awake");
        let args = ["-t", "1h", "--"];
        let command = |report_state| {
            let sudo = root_command(program, args.iter().map(OsString::from), report_state);
            sudo.get_args().map(OsString::from).collect::<Vec<_>>()
        };
        let as_root = ["-u", "root", "--", "/nix/bin/awake"];
        assert_eq!(
            command(true),
            [&as_root[..], &[REPORT_STATE], &args[..]].concat()
        );
        assert_eq!(command(false), [&as_root[..], &args[..]].concat());

        // What follows `sudo`'s `--` is the root awake's command line.
        let Run::Awake(awake) = cli::parse(command(true).into_iter().skip(3))? else {
            anyhow::bail!("expected Run::Awake");
        };
        assert!(awake.report_state);
        let Run::Awake(awake) = cli::parse(command(false).into_iter().skip(3))? else {
            anyhow::bail!("expected Run::Awake");
        };
        assert!(!awake.report_state);
        Ok(())
    }
}
