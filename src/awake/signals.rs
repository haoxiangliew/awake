//! Stop signals, delivered through a socket, so awake can wait for a signal and another file at
//! once.

use std::fmt;
use std::io;
use std::os::fd::BorrowedFd;
use std::os::raw::c_int;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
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

    #[error("a stop signal woke awake, but none was recorded")]
    Unrecorded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Signal(c_int);

impl Signal {
    /// Whether the terminal sends it when it ends, rather than someone asking awake to stop.
    pub(crate) fn ends_terminal(self) -> bool {
        matches!(self.0, SIGHUP | SIGTERM)
    }
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            SIGINT => f.write_str("Ctrl-C"),
            SIGQUIT => f.write_str("Ctrl-\\"),
            SIGTSTP => f.write_str("Ctrl-Z"),
            signal => match signal_hook::low_level::signal_name(signal) {
                Some(name) => f.write_str(name),
                None => write!(f, "signal {signal}"),
            },
        }
    }
}

#[derive(Debug)]
pub(crate) struct StopSignals {
    socket: UnixStream,
    /// The position in [`STOP`] of the last stop signal, plus 1, or 0 before any.
    last: Arc<AtomicUsize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    Signal(Signal),
    /// The other file is readable, or closed.
    Ready,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeBoth {
    Signal(Signal),
    /// Which of the two files are readable, or closed. At least one is.
    Ready {
        first: bool,
        second: bool,
    },
    Timeout,
}

impl StopSignals {
    /// Once this returns, the stop signals no longer kill awake, so it must stop on
    /// [`Wake::Signal`].
    ///
    /// A signal that arrives between its two handlers is recorded but doesn't wake the socket,
    /// so [`wait`](Self::wait) also checks the record.
    pub(crate) fn listen() -> Result<Self, SignalsError> {
        let (socket, writer) = UnixStream::pair().map_err(SignalsError::Listen)?;
        let last = Arc::new(AtomicUsize::new(0));
        for (position, signal) in STOP.into_iter().enumerate() {
            // Handlers run in the order they were added, so the signal is recorded before the
            // socket wakes `wait`.
            signal_hook::flag::register_usize(signal, Arc::clone(&last), position + 1)
                .map_err(SignalsError::Listen)?;
            let writer = writer.try_clone().map_err(SignalsError::Listen)?;
            signal_hook::low_level::pipe::register(signal, writer).map_err(SignalsError::Listen)?;
        }
        Ok(Self { socket, last })
    }

    /// Listens to no signals, so a signal that another test raises can't wake it. It acts as if
    /// `signal` had already arrived. Keep the socket's other end for as long as this is used.
    #[cfg(test)]
    pub(crate) fn fake(signal: Option<c_int>) -> io::Result<(Self, UnixStream)> {
        let (socket, writer) = UnixStream::pair()?;
        let position = STOP.iter().position(|&stop| Some(stop) == signal);
        let last = Arc::new(AtomicUsize::new(
            position.map_or(0, |position| position + 1),
        ));
        Ok((Self { socket, last }, writer))
    }

    fn recorded(&self) -> Option<Signal> {
        let position = self.last.load(Ordering::SeqCst).checked_sub(1)?;
        STOP.get(position).copied().map(Signal)
    }

    /// A signal wins if `other` is readable too. Once a signal has arrived, every wait returns
    /// it.
    pub(crate) fn wait(
        &self,
        other: Option<BorrowedFd<'_>>,
        timeout: Duration,
    ) -> Result<Wake, SignalsError> {
        Ok(match self.wait_both(other, None, timeout)? {
            WakeBoth::Signal(signal) => Wake::Signal(signal),
            WakeBoth::Ready { .. } => Wake::Ready,
            WakeBoth::Timeout => Wake::Timeout,
        })
    }

    /// Like [`wait`](Self::wait), for two files.
    pub(crate) fn wait_both(
        &self,
        first: Option<BorrowedFd<'_>>,
        second: Option<BorrowedFd<'_>>,
        timeout: Duration,
    ) -> Result<WakeBoth, SignalsError> {
        if let Some(signal) = self.recorded() {
            return Ok(WakeBoth::Signal(signal));
        }
        let timeout =
            Timespec::try_from(timeout).map_err(|err| SignalsError::Wait(io::Error::other(err)))?;
        let others = [first, second];
        let mut fds: Vec<PollFd<'_>> = std::iter::once(PollFd::new(&self.socket, PollFlags::IN))
            .chain(
                others
                    .iter()
                    .flatten()
                    .map(|&other| PollFd::from_borrowed_fd(other, PollFlags::IN)),
            )
            .collect();
        poll_through_interrupts(&mut fds, &timeout).map_err(SignalsError::Wait)?;
        let mut set = fds.iter().map(is_set);
        if set.next() == Some(true) {
            return Ok(WakeBoth::Signal(
                self.recorded().ok_or(SignalsError::Unrecorded)?,
            ));
        }
        // Only the files that were polled have a result.
        let [first, second] = others.map(|other| other.is_some() && set.next() == Some(true));
        Ok(if first || second {
            WakeBoth::Ready { first, second }
        } else {
            WakeBoth::Timeout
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

        assert_eq!(
            signals.wait_both(None, Some(reader.as_fd()), SHORT)?,
            WakeBoth::Ready {
                first: false,
                second: true
            }
        );
        let (idle, _idle_writer) = UnixStream::pair()?;
        assert_eq!(
            signals.wait_both(Some(reader.as_fd()), Some(idle.as_fd()), SHORT)?,
            WakeBoth::Ready {
                first: true,
                second: false
            }
        );
        assert_eq!(
            signals.wait_both(None, Some(idle.as_fd()), SHORT)?,
            WakeBoth::Timeout
        );

        signal_hook::low_level::raise(SIGUSR1)?;
        let usr1 = Wake::Signal(Signal(SIGUSR1));
        assert_eq!(signals.wait(None, SHORT)?, usr1);
        assert_eq!(signals.wait(Some(reader.as_fd()), SHORT)?, usr1);
        Ok(())
    }

    #[test]
    fn a_recorded_signal_wakes_without_the_socket() -> anyhow::Result<()> {
        let (socket, mut writer) = UnixStream::pair()?;
        let signals = StopSignals {
            socket,
            last: Arc::new(AtomicUsize::new(0)),
        };
        assert_eq!(signals.wait(None, SHORT)?, Wake::Timeout);
        // As after a signal between its two handlers.
        signals.last.store(1, Ordering::SeqCst);
        assert_eq!(signals.wait(None, SHORT)?, Wake::Signal(Signal(SIGINT)));

        signals.last.store(0, Ordering::SeqCst);
        writer.write_all(&[0])?;
        assert!(matches!(
            signals.wait(None, SHORT),
            Err(SignalsError::Unrecorded)
        ));
        Ok(())
    }

    #[test]
    fn names_a_signal_by_its_key() {
        assert_eq!(Signal(SIGINT).to_string(), "Ctrl-C");
        assert_eq!(Signal(SIGQUIT).to_string(), "Ctrl-\\");
        assert_eq!(Signal(SIGTERM).to_string(), "SIGTERM");
    }
}
