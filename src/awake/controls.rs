//! The display key and the resume record.

use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::time::Instant;

use super::front::FrontKeys;
use super::resume::{self, Resume};
use super::signals::Wake;
use super::terminal::{DISPLAY_KEY, Keys, Terminal};
use super::{Error, Stop, Watch, next_wait};
use crate::cli::{Awake, DisplayMode};
use crate::sleep::display::{self, DisplayOn, KeepOnError, KeepingOn};
use crate::sleep::linux::InhibitError;
use crate::system::report::{Chain, Tone, report};
use crate::system::{command, write_stalls};

#[derive(Debug)]
pub(super) struct Controls {
    input: Option<Input>,
    reporter: Option<Reporter>,
    display_on: Option<DisplayOn>,
    /// Whether `--display` turned the display on. Only then does awake fail if the display
    /// can't stay on.
    promised: bool,
}

#[derive(Debug)]
enum Input {
    Terminal(Terminal),
    /// The awake that started this one as root, which reads the terminal.
    Front(FrontKeys),
}

#[derive(Debug)]
enum Reporter {
    Awake(Resume),
    /// The awake that started this one as root. This one writes its resume state to stdout.
    Front,
}

#[derive(Debug)]
enum Kept {
    On(DisplayOn),
    Stopped(Stop),
    Failed(KeepOnError),
}

impl Controls {
    /// Reads keys from here on, if awake is the foreground job of a terminal.
    pub(super) fn new(args: &Awake) -> Self {
        let (input, reporter) = if args.report_state {
            (FrontKeys::new().map(Input::Front), Some(Reporter::Front))
        } else {
            let mut terminal = Terminal::open(&format!("{DISPLAY_KEY} key"));
            if let Some(terminal) = &mut terminal {
                terminal.read_keys();
            }
            (
                terminal.map(Input::Terminal),
                Resume::new().map(Reporter::Awake),
            )
        };
        Self {
            input,
            reporter,
            display_on: None,
            promised: false,
        }
    }

    fn has_keys(&self) -> bool {
        match &self.input {
            Some(Input::Terminal(terminal)) => terminal.keys().is_some(),
            Some(Input::Front(keys)) => keys.is_on(),
            None => false,
        }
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
        let started = match self.input.as_mut()? {
            Input::Terminal(terminal) => terminal.read_keys(),
            Input::Front(_) => false,
        };
        if started {
            self.report_key_help();
        }
        match self.input.as_ref()? {
            Input::Terminal(terminal) => terminal.keys(),
            Input::Front(keys) => Some(keys.keys()),
        }
    }

    /// Call it once [`keys`](Self::keys) is readable.
    pub(super) fn take_keys(&mut self, watch: &Watch<'_>) -> Result<Option<Stop>, Error> {
        let (keys, started) = match &mut self.input {
            None => return Ok(None),
            Some(Input::Terminal(terminal)) => (terminal.take_keys(), false),
            Some(Input::Front(keys)) => {
                let was_on = keys.is_on();
                (keys.take(), !was_on && keys.is_on())
            }
        };
        if started {
            self.report_key_help();
        }
        match keys {
            Keys::Pressed(presses) if presses % 2 == 1 => self.switch_display(watch),
            Keys::Pressed(_) => Ok(None),
            Keys::Closed => {
                self.input = None;
                Ok(None)
            }
        }
    }

    fn report_key_help(&self) {
        if let Some(help) = self.key_help() {
            report(Tone::Plain, help);
        }
    }

    pub(super) fn start_display(&mut self, watch: &Watch<'_>) -> Result<Option<Stop>, Error> {
        match watch.args.display {
            DisplayMode::Off => Ok(None),
            DisplayMode::On => self.turn_on(watch, false),
            DisplayMode::Required => self.turn_on(watch, true),
        }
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
        Ok(self.report_resume(watch))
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
                Ok(self.report_resume(watch))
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

    /// Stops an awake that runs as root once the awake that started it is gone.
    pub(super) fn report_resume(&mut self, watch: &Watch<'_>) -> Option<Stop> {
        let reporter = self.reporter.as_mut()?;
        let left = watch
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let min = watch.args.min_battery;
        let (min_battery, max_drain) = watch
            .drain
            .as_ref()
            .map_or((min, None), |drain| drain.resumed(min));
        let display = match (&self.display_on, self.promised) {
            (None, _) => DisplayMode::Off,
            (Some(_), false) => DisplayMode::On,
            (Some(_), true) => DisplayMode::Required,
        };
        let lasted = watch.lasted(Instant::now());
        let limits = resume::limits(watch.args, min_battery, max_drain, left, lasted, display);
        let state = limits.resume_state();
        match reporter {
            Reporter::Awake(resume) => {
                resume.send(&state);
                None
            }
            Reporter::Front => {
                (!write_state(io::stdout().lock(), &state)).then_some(Stop::FrontGone)
            }
        }
    }

    /// Call it after awake has unblocked sleep. `stop` is `None` if awake failed. awake reports
    /// that failure, so this doesn't check the display.
    ///
    /// After a stop, this checks the display once more, because the last check may be 30 seconds
    /// old.
    pub(super) fn end(mut self, stop: Option<&Stop>) -> Result<(), Error> {
        let checked = match stop {
            Some(_) => self.check_display(),
            None => Ok(()),
        };
        self.display_on = None;
        if let Some(Reporter::Awake(resume)) = self.reporter {
            resume.finish(match stop {
                Some(Stop::Signal(signal)) => Some(*signal),
                Some(_) | None => None,
            });
        }
        checked
    }

    fn hint(&self, then: &str) -> String {
        if self.has_keys() {
            format!(" · {DISPLAY_KEY}{then}")
        } else {
            String::new()
        }
    }
}

/// Writes `state` for the awake that started this one. False if that awake is gone, or has closed
/// the pipe to stop this one.
fn write_state(mut out: impl Write + AsFd, state: &str) -> bool {
    // A full pipe means that awake is suspended, not gone.
    write_stalls(&out) || writeln!(out, "{state}").and_then(|()| out.flush()).is_ok()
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
    use std::time::Duration;

    use super::super::heat::{HeatPlan, Ignored};
    use super::super::signals::StopSignals;
    use super::*;
    use crate::cli::Lasted;
    use crate::power::percent;
    use crate::system::Platform;

    fn args(display: DisplayMode) -> anyhow::Result<Awake> {
        Ok(Awake {
            min_battery: percent(20)?,
            max_drain: None,
            timeout: None,
            unplugged: None,
            hot: Duration::from_mins(5),
            ignore_heat: true,
            display,
            report_state: false,
            lasted: Lasted::default(),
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
            input: None,
            reporter: None,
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
        // Keeping the display on would run `systemd-inhibit`, so it fails if this tries.
        for display in [DisplayMode::On, DisplayMode::Required] {
            let args = args(display)?;
            let watch = watch(&signals, &args, Some(Instant::now()));
            let mut controls = controls(None, false);
            let started = controls.start_display(&watch)?;
            assert!(matches!(started, Some(Stop::TimeUp)), "{display:?}");
            let switched = controls.switch_display(&watch)?;
            assert!(matches!(switched, Some(Stop::TimeUp)), "{display:?}");
            assert!(controls.display_on.is_none(), "{display:?}");
        }
        let args = args(DisplayMode::Off)?;
        let watch = watch(&signals, &args, Some(Instant::now()));
        assert!(controls(None, false).start_display(&watch)?.is_none());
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

        // The display key turned it on, also in an awake that was resumed.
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
    fn a_closed_pipe_means_that_the_awake_in_front_is_gone() -> anyhow::Result<()> {
        let state = "b20_d20_u1800_h300_soff";
        let (mut reader, writer) = io::pipe()?;
        assert!(write_state(&writer, state));
        let mut line = [0; 24];
        io::Read::read_exact(&mut reader, &mut line)?;
        assert_eq!(line.strip_suffix(b"\n"), Some(state.as_bytes()));
        drop(reader);
        // A child that another test has just started holds the read end until it runs its
        // program.
        let deadline = Instant::now() + Duration::from_secs(5);
        while write_state(&writer, state) {
            anyhow::ensure!(Instant::now() < deadline, "the write still succeeds");
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn the_display_key_ends_what_the_option_promised() -> anyhow::Result<()> {
        let (signals, _writer) = StopSignals::fake(None)?;
        let args = args(DisplayMode::Required)?;
        let mut controls = controls(Some(ended()?), true);
        let switched = controls.switch_display(&watch(&signals, &args, None))?;
        assert!(switched.is_none());
        assert!(controls.display_on.is_none());
        assert!(!controls.promised);
        Ok(())
    }
}
