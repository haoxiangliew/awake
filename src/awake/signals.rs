//! Stop signals, delivered through a socket, so awake can wait for a signal and another file at
//! once.

use std::io;
use std::os::fd::BorrowedFd;
use std::os::raw::c_int;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use signal_hook::consts::{
    SIGALRM, SIGHUP, SIGINT, SIGQUIT, SIGTERM, SIGTSTP, SIGTTIN, SIGUSR1, SIGUSR2,
};
use thiserror::Error;

/// Without a handler, each of these would end awake before it re-enables sleep on macOS, or
/// suspend it with sleep still blocked. Ctrl-Z and SIGTTIN stop awake instead of suspending it,
/// because a suspended awake would skip its checks.
///
/// awake handles these even if they were ignored when it started, as under `nohup`, because safe
/// Rust can't read how a signal is handled.
///
/// SIGTTOU keeps its default, which suspends awake. With a handler, a write from the background
/// under `stty tostop` would retry forever.
const STOP: [c_int; 9] = [
    SIGINT, SIGQUIT, SIGTSTP, SIGTTIN, SIGTERM, SIGHUP, SIGUSR1, SIGUSR2, SIGALRM,
];

#[derive(Debug, Error)]
pub(crate) enum SignalsError {
    #[error("can't listen for Ctrl-C")]
    Listen(#[source] io::Error),

    #[error("can't wait for Ctrl-C")]
    Wait(#[source] io::Error),
}

#[derive(Debug)]
pub(crate) struct StopSignals {
    socket: UnixStream,
}

/// What ended [`StopSignals::wait`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    Signal,
    /// The other file is readable, or closed.
    Ready,
    Timeout,
}

impl StopSignals {
    /// Once this returns, the stop signals no longer kill awake, so it must stop on
    /// [`Wake::Signal`].
    pub(crate) fn listen() -> Result<Self, SignalsError> {
        let (socket, writer) = UnixStream::pair().map_err(SignalsError::Listen)?;
        for signal in STOP {
            let writer = writer.try_clone().map_err(SignalsError::Listen)?;
            signal_hook::low_level::pipe::register(signal, writer).map_err(SignalsError::Listen)?;
        }
        Ok(Self { socket })
    }

    /// Waits up to `timeout` for a stop signal, or for `other` to become readable. A signal wins
    /// if both happen.
    pub(crate) fn wait(
        &self,
        other: Option<BorrowedFd<'_>>,
        timeout: Duration,
    ) -> Result<Wake, SignalsError> {
        let timeout =
            Timespec::try_from(timeout).map_err(|err| SignalsError::Wait(io::Error::other(err)))?;
        let mut fds: Vec<PollFd<'_>> = std::iter::once(PollFd::new(&self.socket, PollFlags::IN))
            .chain(other.map(|other| PollFd::from_borrowed_fd(other, PollFlags::IN)))
            .collect();
        poll_through_interrupts(&mut fds, &timeout).map_err(SignalsError::Wait)?;
        Ok(if fds.first().is_some_and(is_set) {
            Wake::Signal
        } else if fds.get(1).is_some_and(is_set) {
            Wake::Ready
        } else {
            Wake::Timeout
        })
    }
}

/// A signal interrupts `poll`, but the socket then holds a byte, so polling again sees it.
fn poll_through_interrupts(fds: &mut [PollFd<'_>], timeout: &Timespec) -> io::Result<()> {
    loop {
        match poll(fds, Some(timeout)) {
            Ok(_) => return Ok(()),
            Err(rustix::io::Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
    }
}

fn is_set(fd: &PollFd<'_>) -> bool {
    fd.revents()
        .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::fd::AsFd as _;

    use super::*;

    const SHORT: Duration = Duration::from_millis(10);

    #[test]
    fn wakes_on_a_signal_or_a_ready_file() -> anyhow::Result<()> {
        let signals = StopSignals::listen()?;
        assert_eq!(signals.wait(None, SHORT)?, Wake::Timeout);

        let (reader, mut writer) = UnixStream::pair()?;
        assert_eq!(signals.wait(Some(reader.as_fd()), SHORT)?, Wake::Timeout);
        writer.write_all(b"\n")?;
        assert_eq!(signals.wait(Some(reader.as_fd()), SHORT)?, Wake::Ready);

        signal_hook::low_level::raise(SIGUSR1)?;
        assert_eq!(signals.wait(None, SHORT)?, Wake::Signal);
        assert_eq!(signals.wait(Some(reader.as_fd()), SHORT)?, Wake::Signal);
        Ok(())
    }
}
