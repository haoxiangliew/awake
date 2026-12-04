//! The terminal, which awake reads keys from and sends resume reports to.
//!
//! awake reads keys only from the terminal of stdin, because the input of any other terminal
//! belongs to another program. It reads them only as the foreground job. From the background, a
//! read sends SIGTTIN, which stops awake, and a change of the terminal's modes sends SIGTTOU,
//! which suspends it.
//!
//! On macOS, the [front](super::front) reads the keys, because `sudo` runs the root awake in the
//! background of a terminal of its own.
//!
//! awake opens the terminal itself, without blocking. Its signal handlers restart a blocked read
//! or write, so a blocked one would keep awake from stopping and from checking its limits.
//!
//! If awake can't use the terminal, it warns and runs without the display key and the resume
//! report.

use std::fs::File;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, open};
use rustix::termios::{
    LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcsetattr, ttyname,
};

use crate::system::report::{Tone, report};
use crate::system::{in_foreground, writable_by, write_stalls};

pub(crate) const DISPLAY_KEY: char = 'd';

/// How long awake waits for a terminal that took only part of a report. A terminal that is
/// writable takes a report at once, unless it is paused right then.
const SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// How long an unfinished escape sequence waits for its rest. A slow link delivers the rest well
/// within this. Longer, and Escape pressed on its own would swallow the next key.
const ESCAPE_TIMEOUT: Duration = Duration::from_secs(1);

const ESCAPE: u8 = 0x1b;

/// The most that awake reads for one wake. More than a paste, so awake still gets to check its
/// limits if input never stops.
const MOST_KEYS: usize = 1 << 16;

#[derive(Debug)]
pub(crate) struct Terminal {
    tty: File,
    /// Whether it is the terminal of stdin, and reading keys hasn't failed.
    input: bool,
    /// The modes to restore, while awake reads single keys. `None` if it doesn't.
    saved: Option<Termios>,
    typed: Typed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keys {
    /// How many times the display key was pressed.
    Pressed(usize),
    /// The terminal or the front is gone, or can't be read.
    Closed,
}

impl Terminal {
    /// The terminal of stdin, or else of stderr or stdout, opened by name, because macOS can't
    /// poll `/dev/tty`. `None` if none of them is a terminal, or if the open fails, which is a
    /// warning that `lost` is off, such as `d key`.
    pub(crate) fn open(lost: &str) -> Option<Self> {
        let stdin = ttyname(io::stdin(), Vec::new()).ok();
        let input = stdin.is_some();
        let name = stdin
            .or_else(|| ttyname(io::stderr(), Vec::new()).ok())
            .or_else(|| ttyname(io::stdout(), Vec::new()).ok())?;
        let flags = OFlags::RDWR | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        match open(name.as_c_str(), flags, Mode::empty()) {
            Ok(tty) => Some(Self {
                tty: tty.into(),
                input,
                saved: None,
                typed: Typed::default(),
            }),
            // Such as after `su`, where the terminal belongs to the first user.
            Err(err) => {
                report(
                    Tone::Warning,
                    format_args!("{lost} off · can't open {}: {err}", name.to_string_lossy()),
                );
                None
            }
        }
    }

    pub(crate) fn is_foreground(&self) -> bool {
        in_foreground(&self.tty) == Some(true)
    }

    /// Whether awake reads keys from it, now or once it is the foreground job.
    pub(crate) fn has_input(&self) -> bool {
        self.input
    }

    /// Whether [`read_keys`](Self::read_keys) would start now, as far as awake can tell without
    /// changing the modes.
    pub(crate) fn can_read_keys(&self) -> bool {
        self.may_start() && self.modes().is_ok()
    }

    fn may_start(&self) -> bool {
        self.input && self.saved.is_none() && self.is_foreground()
    }

    /// Starts to read each key as it is pressed, without echo, if awake is the foreground job.
    /// Signal keys such as Ctrl-C still work. Returns whether it started now, so call it again
    /// for an awake that started in the background.
    ///
    /// If the terminal can't do that, this warns once and doesn't try again.
    pub(crate) fn read_keys(&mut self) -> bool {
        if !self.may_start() {
            return false;
        }
        match self.set_modes() {
            Ok(saved) => {
                self.saved = Some(saved);
                true
            }
            Err(err) => {
                self.input = false;
                report(
                    Tone::Warning,
                    format_args!("{DISPLAY_KEY} key off · can't set up the terminal: {err}"),
                );
                false
            }
        }
    }

    /// The modes now, if awake can wait for keys.
    fn modes(&self) -> io::Result<Termios> {
        let modes = tcgetattr(&self.tty)?;
        can_poll(&self.tty)?;
        Ok(modes)
    }

    /// Returns the modes to restore.
    fn set_modes(&self) -> io::Result<Termios> {
        let saved = self.modes()?;
        let mut keys = saved.clone();
        keys.local_modes
            .remove(LocalModes::ICANON | LocalModes::ECHO);
        keys.special_codes[SpecialCodeIndex::VMIN] = 1;
        keys.special_codes[SpecialCodeIndex::VTIME] = 0;
        tcsetattr(&self.tty, OptionalActions::Now, &keys)?;
        Ok(saved)
    }

    /// Readable once a key is pressed.
    pub(crate) fn keys(&self) -> Option<BorrowedFd<'_>> {
        (self.saved.is_some() && self.is_foreground()).then(|| self.tty.as_fd())
    }

    /// Call it once [`keys`](Self::keys) is readable. Reads until the terminal has no more, so
    /// pasted text counts as a whole, however the reads split it.
    pub(crate) fn take_keys(&mut self) -> Keys {
        let mut keys = Vec::new();
        let mut chunk = [0; 1024];
        while keys.len() < MOST_KEYS {
            match self.tty.read(&mut chunk) {
                // The terminal hung up.
                Ok(0) if keys.is_empty() => return Keys::Closed,
                Ok(0) => break,
                Ok(read) => keys.extend_from_slice(chunk.get(..read).unwrap_or_default()),
                // Nothing is left. If another reader of the terminal, such as a pager, took the
                // key first, there was nothing at all.
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => {
                    report(
                        Tone::Warning,
                        format_args!("{DISPLAY_KEY} key off · can't read the terminal: {err}"),
                    );
                    return Keys::Closed;
                }
            }
        }
        Keys::Pressed(self.typed.presses(&keys, Instant::now()))
    }

    /// Skipped if the write would stall awake. Returns whether all of `sequence` was written.
    ///
    /// A terminal that stops taking output partway gets [`SEND_TIMEOUT`] to take the rest. It
    /// ignores a report that was cut short. With `wait`, a terminal that takes no output gets
    /// [`SEND_TIMEOUT`] to start too.
    pub(crate) fn send(&self, sequence: &str, wait: bool) -> bool {
        let deadline = Instant::now() + SEND_TIMEOUT;
        if (wait && !writable_by(&self.tty, deadline)) || write_stalls(&self.tty) {
            return false;
        }
        let mut tty = &self.tty;
        let mut rest = sequence.as_bytes();
        while !rest.is_empty() {
            match tty.write(rest) {
                Ok(0) => return false,
                Ok(written) => rest = rest.get(written..).unwrap_or_default(),
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    if !writable_by(&self.tty, deadline) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
        true
    }

    /// Skipped in the background, where the shell restores the modes it saved for the prompt,
    /// and once the terminal is gone.
    fn restore(&mut self) {
        if let Some(saved) = self.saved.take()
            && self.is_foreground()
            && let Err(err) = tcsetattr(&self.tty, OptionalActions::Now, &saved)
        {
            report(
                Tone::Warning,
                format_args!("can't restore the terminal: {err} · run `stty sane`"),
            );
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Tells the display key from a key that sends an escape sequence, such as Left Arrow, which
/// sends `ESC [ D`. A slow link can deliver a sequence in parts, so this remembers one that a
/// read left unfinished.
#[derive(Debug, Default)]
struct Typed {
    /// The escape sequence that the last read left unfinished, and when.
    unfinished: Option<(Sequence, Instant)>,
}

impl Typed {
    /// How many times the display key was pressed in `keys`, which came together. None if they
    /// finish an escape sequence, or hold any other key, because pasted text can hold the key
    /// too.
    fn presses(&mut self, keys: &[u8], now: Instant) -> usize {
        let mut sequence = self
            .unfinished
            .take()
            .filter(|(_, at)| now.saturating_duration_since(*at) < ESCAPE_TIMEOUT)
            .map(|(sequence, _)| sequence);
        let is_display_key = |key: &u8| char::from(*key).eq_ignore_ascii_case(&DISPLAY_KEY);
        let alone = sequence.is_none() && keys.iter().all(is_display_key);
        for &key in keys {
            sequence = Sequence::after(sequence, key);
        }
        self.unfinished = sequence.map(|sequence| (sequence, now));
        if alone { keys.len() } else { 0 }
    }
}

/// An escape sequence that needs more bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sequence {
    /// `ESC`. Another byte ends it, as for Alt-D, or starts one of the others.
    Escape,
    /// `ESC [`, which parameters follow, and then one more byte.
    Control,
    /// `ESC O`, which one more byte follows.
    Single,
}

impl Sequence {
    /// What is unfinished once `key` follows `unfinished`.
    fn after(unfinished: Option<Self>, key: u8) -> Option<Self> {
        match (unfinished, key) {
            (_, ESCAPE) => Some(Self::Escape),
            // `ESC [`, or one of its parameters.
            (Some(Self::Escape), b'[') | (Some(Self::Control), b' '..=b'?') => Some(Self::Control),
            (Some(Self::Escape), b'O') => Some(Self::Single),
            (None | Some(Self::Escape | Self::Control | Self::Single), _) => None,
        }
    }
}

/// Some devices, such as `/dev/tty` on macOS, can't be polled, and waiting on them would return at
/// once.
fn can_poll(file: &File) -> io::Result<()> {
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut fds = [PollFd::new(file, PollFlags::IN)];
    poll(&mut fds, Some(&now))?;
    if fds.iter().any(|fd| fd.revents().contains(PollFlags::NVAL)) {
        return Err(io::Error::other("it can't be waited on"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn later(start: Instant, millis: u64) -> anyhow::Result<Instant> {
        start
            .checked_add(Duration::from_millis(millis))
            .ok_or_else(|| anyhow::anyhow!("{millis} ms overflow"))
    }

    #[test]
    fn only_the_display_key_alone_counts_as_a_press() {
        let now = Instant::now();
        for (keys, pressed) in [
            (&b"d"[..], 1),
            (b"D", 1),
            (b"dd", 2),
            (b"dDd", 3),
            (b"", 0),
            (b"x", 0),
            // Left Arrow, Shift-Left Arrow, and Left Arrow in application mode.
            (b"\x1b[D", 0),
            (b"\x1b[1;2D", 0),
            (b"\x1bOD", 0),
            // Alt-D.
            (b"\x1bd", 0),
            // Pasted text.
            (b"add", 0),
            (b"d\n", 0),
        ] {
            let mut typed = Typed::default();
            assert_eq!(typed.presses(keys, now), pressed, "{keys:?}");
            // A finished sequence doesn't swallow the next key.
            assert_eq!(typed.presses(b"d", now), 1, "after {keys:?}");
        }
    }

    #[test]
    fn an_escape_sequence_in_parts_is_no_press() -> anyhow::Result<()> {
        let start = Instant::now();
        for parts in [
            &[&b"\x1b["[..], b"D"][..],
            &[b"\x1b", b"[D"],
            &[b"\x1b", b"[", b"D"],
            &[b"\x1b[1;", b"2D"],
            &[b"\x1b[1;2", b"D"],
            &[b"\x1bO", b"D"],
            &[b"\x1b", b"d"],
            // A new sequence starts before the first one ends.
            &[b"\x1b[", b"\x1b", b"[D"],
        ] {
            let mut typed = Typed::default();
            for (at, part) in (0..).zip(parts) {
                assert_eq!(typed.presses(part, later(start, at * 50)?), 0, "{parts:?}");
            }
            assert_eq!(
                typed.presses(b"d", later(start, 500)?),
                1,
                "after {parts:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn escape_on_its_own_swallows_a_key_only_for_a_while() -> anyhow::Result<()> {
        let start = Instant::now();
        let mut typed = Typed::default();
        assert_eq!(typed.presses(b"\x1b", start), 0);
        assert_eq!(typed.presses(b"d", later(start, 999)?), 0);

        assert_eq!(typed.presses(b"\x1b", start), 0);
        assert_eq!(typed.presses(b"d", later(start, 1000)?), 1);
        Ok(())
    }

    #[test]
    fn a_file_cant_be_set_up_for_keys() -> anyhow::Result<()> {
        let mut terminal = Terminal {
            tty: File::open("/dev/null")?,
            input: true,
            saved: None,
            typed: Typed::default(),
        };
        assert!(!terminal.is_foreground());
        assert!(!terminal.read_keys());
        assert!(terminal.keys().is_none());
        assert!(terminal.set_modes().is_err());
        Ok(())
    }
}
