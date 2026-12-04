//! The awake that a user starts on macOS, where only root can disable sleep.
//!
//! It runs awake again as root through `sudo`, and stays in front of it to report how to resume
//! awake. `sudo` doesn't pass on the terminal's token, so the root awake writes its resume state
//! to a pipe, and the front reports it.
//!
//! A user can't signal the root awake. So when a signal stops the front, it closes the pipe, and
//! the root awake stops at its next write. `sudo` can still be signalled while it asks for the
//! password, so the front ends it then.
//!
//! Because its stdout is a pipe, `sudo` runs the root awake in the background of a terminal of
//! its own, where it gets no keys. So the front reads the display key, and writes [`PRESS`] to a
//! pipe that is the root awake's stdin.
//!
//! The front reads keys only once the root awake has written a state, so it doesn't change the
//! terminal while `sudo` asks for the password. It writes [`KEYS_ON`] before `sudo` starts if it
//! expects to read keys, so the start message shows the key. It writes it again once it reads
//! them, because a front that starts in the background expects none.

use std::env;
use std::ffi::OsString;
use std::io::{self, ErrorKind, PipeReader, PipeWriter, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FileType, fstat};
use rustix::io::Errno;
use rustix::process::{Pid, kill_process};
use thiserror::Error;

use super::resume::Resume;
use super::signals::{Signal, StopSignals, WakeBoth};
use super::terminal::{DISPLAY_KEY, Keys, Terminal};
use super::{CHECK_INTERVAL, Error};
use crate::system::command::RESUME_TOKEN;
use crate::system::report::{Tone, report};
use crate::system::write_stalls;

const SUDO: &str = "/usr/bin/sudo";

/// Makes the root awake write its resume state to stdout.
const REPORT_STATE: &str = "--report-state";

/// Tells the root awake that the front reads the display key.
const KEYS_ON: u8 = b'+';

/// An odd number of presses of the display key.
const PRESS: u8 = b'd';

#[derive(Debug, Error)]
pub(crate) enum FrontError {
    #[error("can't find the awake program")]
    Program(#[source] io::Error),

    #[error("can't run `sudo`")]
    Sudo(#[source] io::Error),

    #[error("can't pass the {DISPLAY_KEY} key to the awake that runs as root")]
    Keys(#[source] io::Error),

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
    let mut sudo = root_command(&program, env::args_os().skip(1), report_state);
    let mut resume = report_state.then(Resume::new).flatten();
    let keys = if report_state {
        let (keys, stdin) = forward_keys()?;
        sudo.stdin(stdin);
        keys
    } else {
        None
    };
    let (exit, signal) = run_root(sudo, &signals, keys, |state| {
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

/// Returns the root awake's stdin too. Without keys that is `/dev/null`, so the root awake can't
/// take the front's input for presses.
fn forward_keys() -> Result<(Option<KeyForward>, Stdio), FrontError> {
    let terminal = Terminal::open(&format!("{DISPLAY_KEY} key")).filter(Terminal::has_input);
    let Some(terminal) = terminal else {
        return Ok((None, Stdio::null()));
    };
    let (stdin, mut pipe) = io::pipe().map_err(FrontError::Keys)?;
    // Before `sudo` starts, so the start message shows the key.
    if terminal.can_read_keys() {
        pipe.write_all(&[KEYS_ON]).map_err(FrontError::Keys)?;
    }
    let keys = KeyForward {
        terminal,
        pipe,
        started: false,
    };
    Ok((Some(keys), stdin.into()))
}

#[derive(Debug)]
struct KeyForward {
    terminal: Terminal,
    pipe: PipeWriter,
    /// Whether the root awake runs, so `sudo` no longer asks for the password.
    started: bool,
}

impl KeyForward {
    /// Call it once the root awake has written a resume state.
    fn root_runs(&mut self) {
        self.started = true;
    }

    /// False once the front can't read keys.
    fn start(&mut self) -> bool {
        if self.started && self.terminal.read_keys() {
            self.send(KEYS_ON);
        }
        self.terminal.has_input()
    }

    /// Call it once [`Terminal::keys`] is readable. False once the terminal is gone.
    fn take_keys(&mut self) -> bool {
        match self.terminal.take_keys() {
            Keys::Pressed(presses) => {
                if presses % 2 == 1 {
                    self.send(PRESS);
                }
                true
            }
            Keys::Closed => false,
        }
    }

    /// Never blocks, so the front keeps reading states. A write fails only once the root awake is
    /// gone, and then its stdout closes too.
    fn send(&self, byte: u8) {
        if !write_stalls(&self.pipe) {
            (&self.pipe).write(&[byte]).unwrap_or_default();
        }
    }
}

/// The display key in the root awake, which the front passes on.
#[derive(Debug)]
pub(super) struct FrontKeys {
    /// Not [`Stdin`](io::Stdin), whose buffer would hide keys from the next wait.
    input: OwnedFd,
    /// Whether the front reads the display key.
    on: bool,
}

impl FrontKeys {
    /// `None` unless stdin is a pipe from the front that is still open.
    pub(super) fn new() -> Option<Self> {
        let stdin = io::stdin().as_fd().try_clone_to_owned();
        match stdin.and_then(Self::from_pipe) {
            Ok(keys) => keys,
            Err(err) => {
                warn_lost(&err);
                None
            }
        }
    }

    fn from_pipe(input: OwnedFd) -> io::Result<Option<Self>> {
        let stat = fstat(&input)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Fifo {
            return Ok(None);
        }
        let mut keys = Self { input, on: false };
        // The front may have written `KEYS_ON` already, or closed the pipe.
        let now = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut fds = [PollFd::new(&keys.input, PollFlags::IN)];
        let told = poll(&mut fds, Some(&now))? > 0;
        Ok((!told || keys.take() != Keys::Closed).then_some(keys))
    }

    pub(super) fn is_on(&self) -> bool {
        self.on
    }

    /// Readable once the front sends something.
    pub(super) fn keys(&self) -> BorrowedFd<'_> {
        self.input.as_fd()
    }

    /// Call it once [`keys`](Self::keys) is readable.
    pub(super) fn take(&mut self) -> Keys {
        let mut sent = [0; 64];
        loop {
            match rustix::io::read(&self.input, &mut sent) {
                Ok(0) => return Keys::Closed,
                Ok(read) => {
                    let sent = sent.get(..read).unwrap_or_default();
                    self.on |= sent.contains(&KEYS_ON);
                    let presses = sent
                        .iter()
                        .fold(0, |presses, &byte| presses + usize::from(byte == PRESS));
                    return Keys::Pressed(presses);
                }
                Err(Errno::INTR) => {}
                Err(err) => {
                    warn_lost(&err.into());
                    return Keys::Closed;
                }
            }
        }
    }
}

fn warn_lost(err: &io::Error) {
    report(
        Tone::Warning,
        format_args!("{DISPLAY_KEY} key off · can't read it from the awake you started: {err}"),
    );
}

/// Runs `sudo`, which must run the root awake, and passes each resume state to `report`. Returns
/// how `sudo` ended, and the signal that stopped the front, if one did.
fn run_root(
    mut sudo: Command,
    signals: &StopSignals,
    keys: Option<KeyForward>,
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
    // Closes the pipe, so the root awake stops even if the signal reached only the front. Dropping
    // the keys restores the terminal.
    let stopped = read_states(states, signals, keys, report);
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
/// Passes on the display key meanwhile.
fn read_states(
    states: PipeReader,
    signals: &StopSignals,
    mut keys: Option<KeyForward>,
    mut report: impl FnMut(&str),
) -> Result<Option<Signal>, Error> {
    let mut states = States {
        pipe: states,
        unread: Vec::new(),
    };
    loop {
        // Dropping it closes the pipe, which tells the root awake that the keys are gone.
        drop(keys.take_if(|forward| !forward.start()));
        let pressed = keys.as_ref().and_then(|forward| forward.terminal.keys());
        let (has_state, has_keys) =
            match signals.wait_both(Some(states.pipe.as_fd()), pressed, CHECK_INTERVAL)? {
                WakeBoth::Signal(signal) => return Ok(Some(signal)),
                WakeBoth::Timeout => continue,
                WakeBoth::Ready { first, second } => (first, second),
            };
        if has_keys {
            drop(keys.take_if(|forward| !forward.take_keys()));
        }
        if !has_state {
            continue;
        }
        let Some(passed) = states.read(&mut report)? else {
            return Ok(None);
        };
        // Only a state means the root awake runs. `sudo` could write anything else before it asks
        // for the password.
        if passed > 0
            && let Some(forward) = &mut keys
        {
            forward.root_runs();
        }
    }
}

/// The root awake's stdout.
#[derive(Debug)]
struct States {
    pipe: PipeReader,
    /// A line without its end yet.
    unread: Vec<u8>,
}

impl States {
    /// Call it once the pipe is readable. Passes each resume state to `report`, and returns how
    /// many. `None` once the root awake has exited.
    fn read(&mut self, mut report: impl FnMut(&str)) -> Result<Option<usize>, FrontError> {
        let mut chunk = [0; 256];
        match self.pipe.read(&mut chunk) {
            Ok(0) => return Ok(None),
            Ok(read) => self
                .unread
                .extend_from_slice(chunk.get(..read).unwrap_or_default()),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(FrontError::Read(err)),
        }
        let mut passed = 0;
        while let Some(end) = self.unread.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = self.unread.drain(..=end).collect();
            if let Some(state) = state_in(&line) {
                report(state);
                passed += 1;
            }
        }
        Ok(Some(passed))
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
        let (exit, signal) = run_root(fake(script), &signals, None, |state| {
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
    fn only_a_resume_state_counts_as_one() -> anyhow::Result<()> {
        let (pipe, mut writer) = io::pipe()?;
        let mut states = States {
            pipe,
            unread: Vec::new(),
        };
        let mut passed = Vec::new();
        let mut read = |states: &mut States| states.read(|state| passed.push(state.to_owned()));
        // Not a state, so `sudo` may still ask for the password.
        writer.write_all(b"a notice\n")?;
        assert_eq!(read(&mut states)?, Some(0));
        writer.write_all(b"b20_")?;
        assert_eq!(read(&mut states)?, Some(0));
        writer.write_all(b"soff\nb20_son\n")?;
        assert_eq!(read(&mut states)?, Some(2));
        drop(writer);
        assert_eq!(read(&mut states)?, None);
        assert_eq!(passed, ["b20_soff", "b20_son"]);
        Ok(())
    }

    fn front_keys(pipe: PipeReader) -> anyhow::Result<FrontKeys> {
        FrontKeys::from_pipe(pipe.into())?.ok_or_else(|| anyhow::anyhow!("expected keys"))
    }

    #[test]
    fn the_root_awake_takes_the_display_key_from_the_front() -> anyhow::Result<()> {
        assert!(FrontKeys::from_pipe(std::fs::File::open("/dev/null")?.into())?.is_none());

        // The front can't read keys yet.
        let (reader, mut writer) = io::pipe()?;
        let mut keys = front_keys(reader)?;
        assert!(!keys.is_on());
        writer.write_all(&[KEYS_ON, PRESS])?;
        assert_eq!(keys.take(), Keys::Pressed(1));
        assert!(keys.is_on());
        writer.write_all(&[PRESS, PRESS])?;
        assert_eq!(keys.take(), Keys::Pressed(2));
        drop(writer);
        assert_eq!(keys.take(), Keys::Closed);

        // The front reads keys from the start.
        let (reader, mut writer) = io::pipe()?;
        writer.write_all(&[KEYS_ON])?;
        assert!(front_keys(reader)?.is_on());

        // The front closed the pipe before this awake started.
        let (reader, writer) = io::pipe()?;
        drop(writer);
        // A child that another test has just started holds the write end until it runs its
        // program.
        let soon = Timespec {
            tv_sec: 5,
            tv_nsec: 0,
        };
        let mut fds = [PollFd::new(&reader, PollFlags::IN)];
        anyhow::ensure!(poll(&mut fds, Some(&soon))? > 0, "the pipe is still open");
        assert!(FrontKeys::from_pipe(reader.into())?.is_none());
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
