//! The display key.

use std::os::fd::{AsFd as _, BorrowedFd};

use super::signals::Wake;
use super::terminal::{DISPLAY_KEY, Keys, Terminal};
use super::{Error, Stop, Watch, next_wait};
use crate::sleep::display::{self, DisplayOn, KeepOnError, KeepingOn};
use crate::sleep::linux::InhibitError;
use crate::system::command;
use crate::system::report::{Chain, Tone, report};

#[derive(Debug)]
pub(super) struct Controls {
    /// `None` without a terminal, or once it is gone.
    terminal: Option<Terminal>,
    display_on: Option<DisplayOn>,
    /// Whether `--display` turned the display on. Only then does awake fail if the display
    /// can't stay on.
    promised: bool,
}

#[derive(Debug)]
enum Kept {
    On(DisplayOn),
    Stopped(Stop),
    Failed(KeepOnError),
}

impl Controls {
    /// Reads keys from here on, if awake is the foreground job of a terminal.
    pub(super) fn new() -> Self {
        let mut terminal = Terminal::open();
        if let Some(terminal) = &mut terminal {
            terminal.read_keys();
        }
        Self {
            terminal,
            display_on: None,
            promised: false,
        }
    }

    fn has_keys(&self) -> bool {
        self.terminal
            .as_ref()
            .is_some_and(|terminal| terminal.keys().is_some())
    }

    /// What the display key does now. `None` if it doesn't work.
    pub(super) fn key_help(&self) -> Option<String> {
        let does = if self.display_on.is_some() {
            "lets the display sleep"
        } else {
            "keeps the display on"
        };
        self.has_keys().then(|| format!("{DISPLAY_KEY} {does}"))
    }

    /// Readable once a key is pressed. Starts to read keys if awake started in the background and
    /// is the foreground job now.
    pub(super) fn keys(&mut self) -> Option<BorrowedFd<'_>> {
        if self.terminal.as_mut()?.read_keys()
            && let Some(help) = self.key_help()
        {
            report(Tone::Plain, help);
        }
        self.terminal.as_ref()?.keys()
    }

    /// Call it once [`keys`](Self::keys) is readable.
    pub(super) fn take_keys(&mut self, watch: &Watch<'_>) -> Result<Option<Stop>, Error> {
        let Some(terminal) = &mut self.terminal else {
            return Ok(None);
        };
        match terminal.take_keys() {
            Keys::Pressed(presses) if presses % 2 == 1 => self.switch_display(watch),
            Keys::Pressed(_) => Ok(None),
            Keys::Closed => {
                self.terminal = None;
                Ok(None)
            }
        }
    }

    /// For `--display`.
    pub(super) fn start_display(&mut self, watch: &Watch<'_>) -> Result<Option<Stop>, Error> {
        self.turn_on(watch, true)
    }

    fn switch_display(&mut self, watch: &Watch<'_>) -> Result<Option<Stop>, Error> {
        if self.display_on.take().is_none() {
            return self.turn_on(watch, false);
        }
        self.promised = false;
        report(
            Tone::Plain,
            format_args!("display may sleep{}", self.hint(" keeps it on")),
        );
        Ok(None)
    }

    /// `promised` is whether `--display` asks for it. Otherwise a display that can't stay on is
    /// only a warning.
    fn turn_on(&mut self, watch: &Watch<'_>, promised: bool) -> Result<Option<Stop>, Error> {
        match keep_on(watch)? {
            Kept::On(on) => {
                self.display_on = Some(on);
                self.promised = promised;
                report(
                    Tone::Good,
                    format_args!("display stays on{}", self.hint(" lets it sleep")),
                );
                Ok(None)
            }
            Kept::Stopped(stop) => Ok(Some(stop)),
            Kept::Failed(err) if promised => Err(Error::KeepOn(err)),
            Kept::Failed(err) => {
                report(
                    Tone::Warning,
                    format_args!("can't keep the display on: {}", Chain(&err)),
                );
                Ok(None)
            }
        }
    }

    pub(super) fn check_display(&mut self) -> Result<(), Error> {
        let Some(on) = &mut self.display_on else {
            return Ok(());
        };
        let Err(err) = on.check() else {
            return Ok(());
        };
        self.display_on = None;
        if self.promised {
            return Err(Error::DisplayLost(err));
        }
        report(
            Tone::Warning,
            format_args!("display may sleep again: {}", Chain(&err)),
        );
        Ok(())
    }

    /// `stop` is `None` if awake failed. awake reports that failure, so this doesn't check the
    /// display.
    ///
    /// After a stop, this checks the display once more, because the last check may be 30 seconds
    /// old.
    pub(super) fn end(mut self, stop: Option<&Stop>) -> Result<(), Error> {
        match stop {
            Some(_) => self.check_display(),
            None => Ok(()),
        }
    }

    fn hint(&self, then: &str) -> String {
        if self.has_keys() {
            format!(" · {DISPLAY_KEY}{then}")
        } else {
            String::new()
        }
    }
}

/// On Linux, waits for logind's answer for up to [`command::TIMEOUT`], unless a stop comes first.
/// The limits aren't checked meanwhile.
fn keep_on(watch: &Watch<'_>) -> Result<Kept, Error> {
    if watch.time_is_up() {
        return Ok(Kept::Stopped(Stop::TimeUp));
    }
    let pending = match display::keep_on(watch.platform) {
        Ok(KeepingOn::On(on)) => return Ok(Kept::On(on)),
        Ok(KeepingOn::Pending(pending)) => pending,
        Err(err) => return Ok(Kept::Failed(err)),
    };
    let Some(timeout) = next_wait(watch.deadline, command::TIMEOUT) else {
        return Ok(Kept::Stopped(Stop::TimeUp));
    };
    Ok(match watch.signals.wait(Some(pending.as_fd()), timeout)? {
        Wake::Signal(signal) => Kept::Stopped(Stop::Signal(signal)),
        Wake::Ready => match pending.finish() {
            Ok(lock) => Kept::On(DisplayOn::Idle(lock)),
            Err(err) => Kept::Failed(err.into()),
        },
        Wake::Timeout if watch.time_is_up() => Kept::Stopped(Stop::TimeUp),
        Wake::Timeout => Kept::Failed(InhibitError::TimedOut(command::TIMEOUT).into()),
    })
}

#[cfg(test)]
mod tests {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::super::heat::{HeatPlan, Ignored};
    use super::super::signals::StopSignals;
    use super::*;
    use crate::cli::Awake;
    use crate::power::percent;
    use crate::system::Platform;

    fn args() -> anyhow::Result<Awake> {
        Ok(Awake {
            min_battery: percent(20)?,
            max_drain: None,
            timeout: None,
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: true,
            display: true,
        })
    }

    fn watch<'a>(
        signals: &'a StopSignals,
        args: &'a Awake,
        deadline: Option<Instant>,
    ) -> Watch<'a> {
        Watch {
            platform: Platform::Linux,
            signals,
            deadline,
            drain: None,
            unplugged: None,
            heat_plan: HeatPlan::Ignored,
            ignored_heat: Ignored::default(),
            args,
        }
    }

    fn controls(display_on: Option<DisplayOn>, promised: bool) -> Controls {
        Controls {
            terminal: None,
            display_on,
            promised,
        }
    }

    /// Something that kept the display on, and has ended.
    fn ended() -> anyhow::Result<DisplayOn> {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "echo gone >&2; exit 3"])
            .stderr(Stdio::piped())
            .spawn()?;
        child.wait()?;
        Ok(DisplayOn::Caffeinate(child))
    }

    #[test]
    fn a_passed_deadline_stops_before_keeping_the_display_on() -> anyhow::Result<()> {
        let (signals, _writer) = StopSignals::fake(None)?;
        let args = args()?;
        // Keeping the display on would run `systemd-inhibit`, so it fails if this tries.
        let watch = watch(&signals, &args, Some(Instant::now()));
        let mut controls = controls(None, false);
        let started = controls.start_display(&watch)?;
        assert!(matches!(started, Some(Stop::TimeUp)));
        let switched = controls.switch_display(&watch)?;
        assert!(matches!(switched, Some(Stop::TimeUp)));
        assert!(controls.display_on.is_none());
        Ok(())
    }

    #[test]
    fn a_display_that_may_sleep_again_fails_only_if_the_option_turned_it_on() -> anyhow::Result<()>
    {
        let mut promised = controls(Some(ended()?), true);
        match promised.check_display() {
            Err(Error::DisplayLost(err)) => {
                assert!(err.to_string().ends_with(": gone"), "{err}");
            }
            other => anyhow::bail!("expected DisplayLost, got {other:?}"),
        }
        assert!(promised.display_on.is_none());
        promised.check_display()?;

        // The display key turned it on.
        let mut by_key = controls(Some(ended()?), false);
        by_key.check_display()?;
        assert!(by_key.display_on.is_none());
        Ok(())
    }

    #[test]
    fn a_stop_checks_the_display_once_more() -> anyhow::Result<()> {
        let time_up = Some(&Stop::TimeUp);
        let lost = controls(Some(ended()?), true).end(time_up);
        assert!(matches!(lost, Err(Error::DisplayLost(_))), "{lost:?}");
        // awake reports its failure instead.
        controls(Some(ended()?), true).end(None)?;
        controls(None, false).end(time_up)?;
        controls(Some(ended()?), false).end(time_up)?;
        Ok(())
    }

    #[test]
    fn the_display_key_ends_what_the_option_promised() -> anyhow::Result<()> {
        let (signals, _writer) = StopSignals::fake(None)?;
        let args = args()?;
        let mut controls = controls(Some(ended()?), true);
        let switched = controls.switch_display(&watch(&signals, &args, None))?;
        assert!(switched.is_none());
        assert!(controls.display_on.is_none());
        assert!(!controls.promised);
        Ok(())
    }
}
