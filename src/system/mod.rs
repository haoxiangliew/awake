//! What differs between macOS and Linux, and the code both [`power`](crate::power) and
//! [`sleep`](crate::sleep) use to talk to the system.
//!
//! | | macOS | Linux |
//! | --- | --- | --- |
//! | Power status | `pmset -g batt` | `/sys/class/power_supply` |
//! | Heat | thermal pressure from `powermetrics` | `/sys/class/thermal` and `cros_ec` hwmon |
//! | Lid | `ioreg` | a lid switch in `/sys/class/input`, and logind's `LidClosed` through `busctl` |
//! | External display | `system_profiler` | logind's `Docked` through `busctl` |
//! | Sleep block | `pmset -a disablesleep 1` | logind inhibitor lock through `systemd-inhibit` |
//! | Display on | `caffeinate -d` | logind idle lock through `systemd-inhibit` |
//! | Needs root | yes, and runs itself through `sudo` | no, in an active local session |
//! | Ends on SIGKILL | yes, a guard process re-enables sleep | yes, the lock ends with awake |
//!
//! Both implementations compile on macOS and Linux, so their tests run on either system.

pub(crate) mod command;
pub(crate) mod display;
pub(crate) mod lid;
pub(crate) mod pmset;
pub(crate) mod report;

use std::os::fd::AsFd;
use std::time::Instant;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{geteuid, getpgrp};
use rustix::termios::{LocalModes, tcgetattr, tcgetpgrp};

#[derive(Debug, Clone, Copy)]
pub(crate) enum Platform {
    MacOs,
    Linux,
}

impl Platform {
    pub(crate) fn current() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::MacOs)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }

    pub(crate) fn has_permissions(self) -> bool {
        match self {
            Self::MacOs => geteuid().is_root(),
            Self::Linux => true,
        }
    }
}

/// Whether a short write to `file` would stall awake. A terminal with `stty tostop` suspends a
/// background process that writes to it. A full pipe, or a terminal paused with Ctrl-S, blocks
/// the write.
pub(crate) fn write_stalls(file: impl AsFd) -> bool {
    suspends(&file) || !writable(&file)
}

/// Whether awake is the foreground job of `terminal`. `None` if it isn't a terminal, or is gone.
pub(crate) fn in_foreground(terminal: impl AsFd) -> Option<bool> {
    let foreground = tcgetpgrp(&terminal).ok()?;
    Some(foreground == getpgrp())
}

fn suspends(terminal: impl AsFd) -> bool {
    // An error means it isn't a terminal.
    tcgetattr(&terminal).is_ok_and(|modes| modes.local_modes.contains(LocalModes::TOSTOP))
        && in_foreground(&terminal) == Some(false)
}

fn writable(file: impl AsFd) -> bool {
    writable_by(file, Instant::now())
}

/// Waits until `file` takes a write. False once `deadline` passes, or if the wait fails. Looks
/// once even if `deadline` has passed.
pub(crate) fn writable_by(file: impl AsFd, deadline: Instant) -> bool {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(timeout) = Timespec::try_from(left) else {
            return false;
        };
        let mut fds = [PollFd::new(&file, PollFlags::OUT)];
        match poll(&mut fds, Some(&timeout)) {
            // Any event counts, because after an error or a hangup a write fails at once.
            Ok(_) if fds.iter().any(|fd| !fd.revents().is_empty()) => return true,
            Ok(_) | Err(rustix::io::Errno::INTR) if !left.is_zero() => {}
            Ok(_) | Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_to_a_file_never_stalls() -> anyhow::Result<()> {
        assert!(!write_stalls(
            std::fs::File::options().write(true).open("/dev/null")?
        ));
        Ok(())
    }

    #[test]
    fn a_write_to_a_full_pipe_stalls() -> anyhow::Result<()> {
        use std::io::{Read as _, Write as _};

        let (mut reader, mut writer) = std::io::pipe()?;
        assert!(!write_stalls(&writer));
        // A writable pipe takes at least 512 bytes without blocking.
        let chunk = [0; 512];
        let mut written = 0_usize;
        while writable(&writer) {
            writer.write_all(&chunk)?;
            written += chunk.len();
            anyhow::ensure!(written < 64 << 20, "the pipe never filled");
        }
        assert!(write_stalls(&writer));
        reader.read_exact(&mut vec![0; written])?;
        assert!(!write_stalls(&writer));
        Ok(())
    }

    #[test]
    fn waits_for_a_full_pipe_only_until_the_deadline() -> anyhow::Result<()> {
        use std::io::Write as _;
        use std::time::Duration;

        let (_reader, mut writer) = std::io::pipe()?;
        let soon = || Instant::now() + Duration::from_millis(20);
        assert!(writable_by(&writer, soon()));
        // A deadline that has passed still takes one look.
        assert!(writable_by(&writer, Instant::now()));
        let chunk = [0; 512];
        let mut written = 0_usize;
        while writable(&writer) {
            writer.write_all(&chunk)?;
            written += chunk.len();
            anyhow::ensure!(written < 64 << 20, "the pipe never filled");
        }
        let started = Instant::now();
        assert!(!writable_by(&writer, soon()));
        assert!(started.elapsed() >= Duration::from_millis(20));
        Ok(())
    }

    #[test]
    fn a_file_has_no_foreground_job() -> anyhow::Result<()> {
        assert_eq!(in_foreground(std::fs::File::open("/dev/null")?), None);
        Ok(())
    }
}
