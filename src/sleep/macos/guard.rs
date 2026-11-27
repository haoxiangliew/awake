//! The guard process, which re-enables sleep once awake exits, even by SIGKILL.

use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};

use super::PmsetError;
use super::lock::RunLock;
use crate::system::command::{self, Stderr};

/// The guard script. `$1` and `$2` are the query, and the rest is the switch, which takes `1` or
/// `0`. The script runs the switch with `1` and writes a newline to its socket. It then reads the
/// socket until awake closes it, which the kernel does when awake exits, even by SIGKILL. Then it
/// restores. If `1` fails, it restores at once and exits with the status of `1`. One process runs
/// both, so `0` can't come before `1`.
///
/// To restore, the script runs the switch with `0` and checks with the query that sleep is enabled.
/// If not, it does both again. If the switch works but the check fails, the script exits with
/// [`UNCONFIRMED`].
///
/// Each switch gets the lock file, the guard's stdout, as fd 3, so a new awake can't take the lock
/// until the switch ends. The switch inherits the ignored signals. With SIGPIPE ignored, `pmset`
/// can finish after awake is gone. The script uses only shell built-ins, so `PATH` can't change
/// what runs as root.
const GUARD: &str = r#"trap '' HUP INT QUIT TERM TSTP TTIN TTOU USR1 USR2 ALRM PIPE
query=$1 query_arg=$2
shift 2
enabled() {
  settings=$("$query" "$query_arg" 2>/dev/null) || return
  printf '%s\n' "$settings" | {
    header=
    while read -r key value rest; do
      if [ -z "$header" ]; then
        [ "$key $value $rest" = 'System-wide power settings:' ] && header=1
      elif [ "$key" = SleepDisabled ]; then
        [ "$value" = 0 ]
        exit
      fi
    done
    [ -n "$header" ]
  }
}
restore() {
  "$@" 0 3>&1 >/dev/null 2>&1 && enabled && return
  "$@" 0 3>&1 >/dev/null || return
  enabled || return 90
}
"$@" 1 3>&1 >/dev/null || { status=$?; restore "$@" 2>/dev/null; exit "$status"; }
echo 2>/dev/null >&0
while read -r _; do :; done
restore "$@""#;

/// The guard's exit status when the switch worked, but the query didn't show sleep as enabled.
const UNCONFIRMED: i32 = 90;

/// A command that disables sleep when given `1`, and re-enables it when given `0`. Tests use a
/// fake one.
#[derive(Debug)]
pub(super) struct Switch<'a> {
    pub(super) program: &'a str,
    pub(super) args: &'a [&'a str],
    /// Checks that sleep is enabled.
    pub(super) check: fn() -> Result<(), PmsetError>,
    /// A program and its argument that print `pmset -g`. The guard runs it to check that sleep is
    /// enabled.
    pub(super) query: [&'a str; 2],
}

impl Switch<'_> {
    fn command(&self, value: &str) -> Command {
        let mut command = Command::new(self.program);
        command.args(self.args).arg(value);
        command
    }

    fn failed(&self, value: &str, status: ExitStatus, stderr: Stderr) -> PmsetError {
        command::failed(&self.command(value), status, stderr).into()
    }

    fn disable_timed_out(&self, timeout: Duration) -> PmsetError {
        PmsetError::DisableTimedOut(command::timed_out(&self.command("1"), timeout))
    }

    /// Re-enables sleep, and checks that it took. The command holds `lock` until it ends, so if
    /// awake is killed during the restore, a new awake can't disable sleep before it finishes.
    pub(super) fn restore(&self, lock: &RunLock) -> Result<(), PmsetError> {
        let lock = lock.share().map_err(PmsetError::Lock)?;
        command::run(self.command("0"), lock.into())?;
        (self.check)()
    }

    /// Re-enables sleep like [`restore`](Self::restore), then kills `hung`. The guard dies last, so
    /// if something kills awake meanwhile, the guard can still re-enable sleep.
    fn take_over(&self, lock: &RunLock, hung: Option<Hung>) -> Result<(), PmsetError> {
        let restored = self.restore(lock);
        if let Some(hung) = hung {
            hung.kill();
        }
        restored
    }

    /// Re-enables sleep like [`restore`](Self::restore), and tries once more if that fails.
    pub(super) fn restore_twice(&self, lock: &RunLock) -> Result<(), PmsetError> {
        self.restore(lock).or_else(|first| {
            self.restore(lock)
                .map_err(|retry| PmsetError::retry_failed(first, retry))
        })
    }
}

/// A guard that didn't end in time. It still holds the lock, and may yet re-enable sleep.
#[derive(Debug)]
struct Hung(Child);

impl Hung {
    /// Kills the guard and its command, so they stop holding the lock.
    fn kill(self) {
        // The guard leads its own process group. An error means the group has ended.
        kill_process_group(Pid::from_child(&self.0), Signal::KILL).ok();
    }
}

/// Disables sleep, and re-enables it once awake calls [`restore`](Self::restore) or exits. See
/// [`GUARD`].
#[derive(Debug)]
pub(super) struct Guard {
    child: Child,
    /// awake's end of the guard's stdin.
    socket: UnixStream,
}

impl Guard {
    /// Disables sleep through a guard. If the guard doesn't confirm it, re-enables sleep.
    pub(super) fn disable(lock: &RunLock, switch: &Switch<'_>) -> Result<Self, PmsetError> {
        match Self::start(lock, switch)?.wait_disabled(switch, command::TIMEOUT) {
            Ok(guard) => Ok(guard),
            Err((err, hung)) => Err(PmsetError::after_restore(err, switch.take_over(lock, hung))),
        }
    }

    /// Lets the guard re-enable sleep, and checks that it took. If not, re-enables sleep again
    /// while awake still holds `lock`.
    pub(super) fn restore(self, lock: &RunLock, switch: &Switch<'_>) -> Result<(), PmsetError> {
        self.restore_within(lock, switch, command::TIMEOUT)
    }

    /// Like [`restore`](Self::restore), but the guard has `timeout` to end.
    fn restore_within(
        self,
        lock: &RunLock,
        switch: &Switch<'_>,
        timeout: Duration,
    ) -> Result<(), PmsetError> {
        let (first, hung) = match self.finish(timeout) {
            Ok(Ok((status, _))) if status.success() || status.code() == Some(UNCONFIRMED) => {
                ((switch.check)(), None)
            }
            Ok(Ok((status, stderr))) => (Err(switch.failed("0", status, stderr)), None),
            Ok(Err(hung)) => (Err(PmsetError::GuardTimedOut(timeout)), Some(hung)),
            Err(err) => (Err(err), None),
        };
        let Err(first) = first else {
            return Ok(());
        };
        switch
            .take_over(lock, hung)
            .map_err(|retry| PmsetError::retry_failed(first, retry))
    }

    /// Starts the guard, which turns `switch` on. `lock` becomes the guard's stdout, so the guard
    /// and each `switch` command it runs hold the lock until the guard turns `switch` off.
    fn start(lock: &RunLock, switch: &Switch<'_>) -> Result<Self, PmsetError> {
        let lock = lock.share().map_err(PmsetError::Guard)?;
        let (socket, stdin) = UnixStream::pair().map_err(PmsetError::Guard)?;
        let child = Command::new("/bin/sh")
            .args(["-c", GUARD, "sh"])
            .args(switch.query)
            .arg(switch.program)
            .args(switch.args)
            .stdin(OwnedFd::from(stdin))
            .stdout(lock)
            .stderr(Stdio::piped())
            // Its own process group, so signals sent to awake's group don't reach it.
            .process_group(0)
            .spawn()
            .map_err(PmsetError::Guard)?;
        Ok(Self { child, socket })
    }

    /// Fails if the guard has exited, since nothing would re-enable sleep if awake were killed.
    pub(super) fn check_alive(&mut self) -> Result<(), PmsetError> {
        match Stderr::try_wait(&mut self.child).map_err(PmsetError::Guard)? {
            Some((status, stderr)) => Err(PmsetError::GuardExited { status, stderr }),
            None => Ok(()),
        }
    }

    /// Waits up to `timeout` for the guard to turn `switch` on, and fails with its status and
    /// stderr if it didn't. After a timeout, the guard turns `switch` off once `switch` returns.
    /// The error comes with the guard if it is still turning `switch` back off.
    fn wait_disabled(
        self,
        switch: &Switch<'_>,
        timeout: Duration,
    ) -> Result<Self, (PmsetError, Option<Hung>)> {
        let failed = |err| (err, None);
        let deadline = Instant::now() + timeout;
        let mut ready = [0; 1];
        let read = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(failed(switch.disable_timed_out(timeout)));
            }
            self.socket
                .set_read_timeout(Some(left))
                .map_err(|err| failed(PmsetError::Guard(err)))?;
            match (&self.socket).read(&mut ready) {
                Ok(read) => break read,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    return Err(failed(switch.disable_timed_out(timeout)));
                }
                Err(err) => return Err(failed(PmsetError::Guard(err))),
            }
        };
        if read == 1 {
            return Ok(self);
        }
        match self.finish(command::TIMEOUT).map_err(failed)? {
            Ok((status, stderr)) => Err(failed(switch.failed("1", status, stderr))),
            Err(hung) => Err((PmsetError::GuardTimedOut(command::TIMEOUT), Some(hung))),
        }
    }

    /// Closes awake's end of the socket, so the guard turns `switch` off, and waits up to
    /// `timeout` for it. Returns the guard if it is still running then.
    fn finish(self, timeout: Duration) -> Result<Result<(ExitStatus, Stderr), Hung>, PmsetError> {
        let Self { mut child, socket } = self;
        drop(socket);
        let ended =
            Stderr::wait_until(&mut child, Instant::now() + timeout).map_err(PmsetError::Guard)?;
        Ok(ended.ok_or_else(|| Hung(child)))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::Path;

    use super::*;
    use crate::system::command::CommandError;

    /// A fake `pmset -g`. It shows sleep as disabled while `disabled` is in its directory, and
    /// fails while `query-fails` is.
    const QUERY: &str = r#"echo 'System-wide power settings:'
if [ -e "${0%/*}/disabled" ]; then echo ' SleepDisabled 1'; fi
if [ -e "${0%/*}/query-fails" ]; then exit 1; fi"#;

    /// A temporary directory with [`QUERY`] in it.
    struct FakeDir {
        dir: tempfile::TempDir,
        query: String,
    }

    impl FakeDir {
        fn new() -> anyhow::Result<Self> {
            let dir = tempfile::tempdir()?;
            let query = dir.path().join("query");
            std::fs::write(&query, QUERY)?;
            let query = query
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("path isn't UTF-8"))?
                .to_owned();
            Ok(Self { dir, query })
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }
    }

    /// Waits for `go` in the directory, for at most 5 seconds, so a failed test leaves nothing
    /// running.
    const WAIT_FOR_GO: &str = r#"i=0
while [ ! -e "${0%/*}/go" ] && [ "$i" -lt 500 ]; do sleep 0.01; i=$((i + 1)); done"#;

    fn locked_dir() -> anyhow::Result<(FakeDir, RunLock)> {
        let dir = FakeDir::new()?;
        let lock = RunLock::acquire_at(&dir.path().join("awake.lock"))?;
        Ok((dir, lock))
    }

    /// Logs each switch, `1` or `0`, to `log` in the directory.
    const LOG: &str = r#"echo "$1" >> "${0%/*}/log""#;

    /// A switch that runs `script` with `1` or `0` as `$1`. `${0%/*}` is the directory.
    fn fake_switch<'a>(dir: &'a FakeDir, script: &'a str) -> [&'a str; 3] {
        ["-c", script, &dir.query]
    }

    /// A switch that runs [`fake_switch`]'s `args`. Its check always passes, and its query is
    /// [`QUERY`].
    fn sh<'a>(args: &'a [&'a str; 3]) -> Switch<'a> {
        let [_, _, query] = args;
        Switch {
            program: "/bin/sh",
            args,
            check: || Ok(()),
            query: ["/bin/sh", query],
        }
    }

    fn fake_guard(dir: &FakeDir, lock: &RunLock, script: &str) -> anyhow::Result<Guard> {
        Ok(Guard::start(lock, &sh(&fake_switch(dir, script)))?)
    }

    /// Starts a guard and waits for it to disable sleep.
    fn fake_disabled(
        dir: &FakeDir,
        lock: &RunLock,
        script: &str,
    ) -> anyhow::Result<Result<Guard, PmsetError>> {
        let args = fake_switch(dir, script);
        let switch = sh(&args);
        let disabled = Guard::start(lock, &switch)?.wait_disabled(&switch, command::TIMEOUT);
        Ok(disabled.map_err(|(err, _hung)| err))
    }

    /// Lets `guard` re-enable sleep, and returns how it ended.
    fn finished(guard: Guard) -> anyhow::Result<(ExitStatus, Stderr)> {
        guard
            .finish(command::TIMEOUT)?
            .map_err(|hung| anyhow::anyhow!("{hung:?} didn't end"))
    }

    fn fake_disable(dir: &FakeDir, lock: &RunLock, script: &str) -> anyhow::Result<PmsetError> {
        match Guard::disable(lock, &sh(&fake_switch(dir, script))) {
            Err(err) => Ok(err),
            Ok(guard) => anyhow::bail!("expected a failed disable, got {guard:?}"),
        }
    }

    fn log(dir: &Path) -> anyhow::Result<String> {
        Ok(std::fs::read_to_string(dir.join("log"))?)
    }

    /// Fails the first `n` restores, counting them in `failed`.
    fn fails_restores(n: u8) -> String {
        format!(
            r#"{LOG}; [ "$1" = 1 ] && exit
n=$(cat "${{0%/*}}/failed" 2>/dev/null || echo 0)
[ "$n" -ge {n} ] && exit
echo $((n + 1)) > "${{0%/*}}/failed"; exit 5"#
        )
    }

    #[test]
    fn disables_then_restores_once_its_socket_closes() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let guard = fake_disabled(&dir, &lock, LOG)??;
        assert_eq!(log(dir.path())?, "1\n");
        let (status, _) = finished(guard)?;
        assert!(status.success());
        assert_eq!(log(dir.path())?, "1\n0\n");
        Ok(())
    }

    #[test]
    fn restores_after_a_slow_disable_when_awake_is_gone() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let slow = format!(r#"[ "$1" = 0 ] || sleep 0.2; {LOG}"#);
        // Closing the socket before the disable ends is what SIGKILL during startup does.
        let (status, _) = finished(fake_guard(&dir, &lock, &slow)?)?;
        assert!(status.success());
        assert_eq!(log(dir.path())?, "1\n0\n");
        Ok(())
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) -> anyhow::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            anyhow::ensure!(Instant::now() < deadline, "{what} timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    #[test]
    fn a_slow_disable_times_out_and_the_guard_restores_after_it() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let slow = format!(r#"if [ "$1" = 1 ]; then {WAIT_FOR_GO}; fi; {LOG}"#);
        let args = fake_switch(&dir, &slow);
        let switch = sh(&args);
        let guard = Guard::start(&lock, &switch)?;
        match guard.wait_disabled(&switch, Duration::from_millis(50)) {
            Err((PmsetError::DisableTimedOut(CommandError::TimedOut { command, .. }), None)) => {
                assert!(command.ends_with(" 1"), "{command}");
            }
            other => anyhow::bail!("expected a timeout, got {other:?}"),
        }
        // The disable logs once it ends, so the timeout came first.
        assert!(log(dir.path()).is_err());
        std::fs::write(dir.path().join("go"), "")?;
        wait_until("the restore", || {
            log(dir.path()).is_ok_and(|log| log == "1\n0\n")
        })?;
        Ok(())
    }

    #[test]
    fn restore_takes_over_from_a_hung_guard_and_frees_the_lock() -> anyhow::Result<()> {
        let dir = FakeDir::new()?;
        let path = dir.path().join("awake.lock");
        let lock = RunLock::acquire_at(&path)?;
        // Only the first restore, which is the guard's, hangs.
        let hangs_once = format!(
            r#"{LOG}; [ "$1" = 1 ] && exit
[ -e "${{0%/*}}/hung" ] && exit
: > "${{0%/*}}/hung"; sleep 30"#
        );
        let args = fake_switch(&dir, &hangs_once);
        let switch = sh(&args);
        let guard = Guard::disable(&lock, &switch)?;
        guard.restore_within(&lock, &switch, Duration::from_millis(100))?;
        assert_eq!(log(dir.path())?, "1\n0\n0\n");
        drop(lock);
        wait_until("the lock", || RunLock::acquire_at(&path).is_ok())?;
        Ok(())
    }

    #[test]
    fn the_restore_holds_the_lock_even_if_the_guard_is_killed() -> anyhow::Result<()> {
        let dir = FakeDir::new()?;
        let path = dir.path().join("awake.lock");
        let lock = RunLock::acquire_at(&path)?;
        let paused = format!(
            r#"[ "$1" = 1 ] && exit
: > "${{0%/*}}/restoring"
{WAIT_FOR_GO}"#
        );
        let Guard { mut child, socket } = fake_disabled(&dir, &lock, &paused)??;
        drop(lock);
        drop(socket);
        wait_until("the restore", || dir.path().join("restoring").exists())?;
        child.kill()?;
        child.wait()?;
        assert!(matches!(
            RunLock::acquire_at(&path),
            Err(PmsetError::Running)
        ));
        std::fs::write(dir.path().join("go"), "")?;
        wait_until("the lock", || RunLock::acquire_at(&path).is_ok())?;
        Ok(())
    }

    #[test]
    fn reports_a_failed_disable_and_restores() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let denied = format!(r#"{LOG}; [ "$1" = 0 ] || {{ echo denied >&2; exit 3; }}"#);
        match fake_disabled(&dir, &lock, &denied)? {
            Err(PmsetError::Run(CommandError::Failed {
                command,
                status,
                stderr,
            })) => {
                assert!(command.ends_with(" 1"), "{command}");
                assert_eq!(status.code(), Some(3));
                assert_eq!(stderr.to_string(), ": denied");
            }
            other => anyhow::bail!("expected a failed disable, got {other:?}"),
        }
        assert_eq!(log(dir.path())?, "1\n0\n");
        Ok(())
    }

    #[test]
    fn disable_restores_when_the_guard_dies_before_confirming() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let killed = format!(r#"{LOG}; [ "$1" = 0 ] || kill -9 "$PPID""#);
        let err = fake_disable(&dir, &lock, &killed)?;
        let PmsetError::Run(CommandError::Failed {
            command, status, ..
        }) = &err
        else {
            anyhow::bail!("expected a killed guard, got {err:?}");
        };
        assert!(command.ends_with(" 1"), "{command}");
        assert_eq!(status.signal(), Some(9));
        assert_eq!(log(dir.path())?, "1\n0\n");
        Ok(())
    }

    #[test]
    fn disable_reports_a_failed_rollback() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let both = format!(r#"{LOG}; [ "$1" = 1 ] && exit 3; echo denied >&2; exit 4"#);
        let err = fake_disable(&dir, &lock, &both)?;
        let PmsetError::RetryFailed {
            first: disable,
            retry: restore,
        } = &err
        else {
            anyhow::bail!("expected a failed rollback, got {err:?}");
        };
        assert!(matches!(
            &**disable,
            PmsetError::Run(CommandError::Failed { command, status, .. })
                if command.ends_with(" 1") && status.code() == Some(3)
        ));
        assert!(matches!(
            &**restore,
            PmsetError::Run(CommandError::Failed { command, status, stderr })
                if command.ends_with(" 0")
                    && status.code() == Some(4)
                    && stderr.to_string() == ": denied"
        ));
        // The guard restores twice, then awake does.
        assert_eq!(log(dir.path())?, "1\n0\n0\n0\n");
        Ok(())
    }

    #[test]
    fn retries_a_failed_restore_when_awake_is_gone() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let (status, _) = finished(fake_disabled(&dir, &lock, &fails_restores(1))??)?;
        assert!(status.success());
        assert_eq!(log(dir.path())?, "1\n0\n0\n");
        Ok(())
    }

    /// A switch script that never re-enables sleep, and still exits 0.
    fn never_restores() -> String {
        format!(r#"{LOG}; if [ "$1" = 1 ]; then : > "${{0%/*}}/disabled"; fi"#)
    }

    /// Leaves sleep disabled on its first `0`, and still exits 0.
    const IGNORES_ONE_RESTORE: &str = r#"echo "$1" >> "${0%/*}/log"; dir=${0%/*}
if [ "$1" = 1 ]; then : > "$dir/disabled"; exit; fi
if [ -e "$dir/ignored" ]; then rm "$dir/disabled"; else : > "$dir/ignored"; fi"#;

    #[test]
    fn the_guard_restores_again_if_sleep_stays_disabled() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let (status, _) = finished(fake_disabled(&dir, &lock, IGNORES_ONE_RESTORE)??)?;
        assert!(status.success());
        assert_eq!(log(dir.path())?, "1\n0\n0\n");
        assert!(!dir.path().join("disabled").exists());
        Ok(())
    }

    #[test]
    fn the_guard_fails_if_sleep_stays_disabled() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let ignores = never_restores();
        let (status, _) = finished(fake_disabled(&dir, &lock, &ignores)??)?;
        assert_eq!(status.code(), Some(UNCONFIRMED));
        assert_eq!(log(dir.path())?, "1\n0\n0\n");
        Ok(())
    }

    #[test]
    fn the_guard_doesnt_trust_a_failed_query() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        std::fs::write(dir.path().join("query-fails"), "")?;
        let (status, _) = finished(fake_disabled(&dir, &lock, LOG)??)?;
        assert_eq!(status.code(), Some(UNCONFIRMED));
        assert_eq!(log(dir.path())?, "1\n0\n0\n");
        Ok(())
    }

    #[test]
    fn restore_reports_still_disabled_when_the_guard_couldnt_confirm() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let ignores = never_restores();
        let args = fake_switch(&dir, &ignores);
        let switch = Switch {
            check: || Err(PmsetError::StillDisabled),
            ..sh(&args)
        };
        let err = Guard::disable(&lock, &switch)?.restore(&lock, &switch);
        assert!(matches!(
            err,
            Err(PmsetError::RetryFailed { first, .. })
                if matches!(*first, PmsetError::StillDisabled)
        ));
        Ok(())
    }

    #[test]
    fn restore_retries_after_the_guard_fails() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let script = fails_restores(2);
        let args = fake_switch(&dir, &script);
        let switch = sh(&args);
        Guard::disable(&lock, &switch)?.restore(&lock, &switch)?;
        assert_eq!(log(dir.path())?, "1\n0\n0\n0\n");
        Ok(())
    }

    #[test]
    fn restore_reports_both_failures_when_sleep_stays_disabled() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let args = fake_switch(&dir, LOG);
        let switch = Switch {
            check: || Err(PmsetError::StillDisabled),
            ..sh(&args)
        };
        let err = Guard::disable(&lock, &switch)?.restore(&lock, &switch);
        assert!(matches!(
            err,
            Err(PmsetError::RetryFailed { first, retry })
                if matches!(*first, PmsetError::StillDisabled)
                    && matches!(*retry, PmsetError::StillDisabled)
        ));
        assert_eq!(log(dir.path())?, "1\n0\n0\n");
        Ok(())
    }

    #[test]
    fn a_dead_guard_fails_the_check() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let args = fake_switch(&dir, LOG);
        let mut guard = Guard::disable(&lock, &sh(&args))?;
        guard.check_alive()?;
        guard.child.kill()?;
        guard.child.wait()?;
        match guard.check_alive() {
            Err(PmsetError::GuardExited { status, .. }) => assert_eq!(status.signal(), Some(9)),
            other => anyhow::bail!("expected a dead guard, got {other:?}"),
        }
        assert_eq!(log(dir.path())?, "1\n");
        Ok(())
    }

    #[test]
    fn without_the_guard_awake_restores_twice() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let once = fails_restores(1);
        let args = fake_switch(&dir, &once);
        sh(&args).restore_twice(&lock)?;
        assert_eq!(log(dir.path())?, "0\n0\n");

        let (dir, lock) = locked_dir()?;
        let always = fails_restores(2);
        let args = fake_switch(&dir, &always);
        assert!(matches!(
            sh(&args).restore_twice(&lock),
            Err(PmsetError::RetryFailed { .. })
        ));
        assert_eq!(log(dir.path())?, "0\n0\n");
        Ok(())
    }

    #[test]
    fn reports_a_failed_restore() -> anyhow::Result<()> {
        let (dir, lock) = locked_dir()?;
        let denied = r#"[ "$1" = 1 ] || { echo denied >&2; exit 3; }"#;
        let (status, stderr) = finished(fake_disabled(&dir, &lock, denied)??)?;
        assert_eq!(status.code(), Some(3));
        assert_eq!(stderr.to_string(), ": denied");
        Ok(())
    }
}
