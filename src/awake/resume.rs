//! awake tells the terminal how to bring it back after the terminal restarts, with the
//! [Program Resume Protocol (OSC 7577)](https://www.superlogical.com/rex/docs/build/program-resume).
//!
//! The command is `awake --resume` and the limits, packed into one value that a terminal can
//! match as an ID. Its timeout is the time left, and its battery limit is the charge where the
//! battery or the drain limit stops awake.
//!
//! The awake that the shell started reports. On macOS, that is the [front](super::front), not the
//! awake that runs as root.

use std::env;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

use super::signals::Signal;
use super::terminal::Terminal;
use crate::cli::{Awake, DisplayMode, Lasted};
use crate::power::Percent;
use crate::system::command::RESUME_TOKEN;
use crate::system::report::report_hint;

/// The terminal's record of how to resume awake.
#[derive(Debug)]
pub(crate) struct Resume {
    terminal: Terminal,
    record: Record,
}

impl Resume {
    /// `None` if the terminal doesn't resume programs, or awake can't report to it.
    pub(crate) fn new() -> Option<Self> {
        let token = env::var(RESUME_TOKEN)
            .ok()
            .filter(|token| is_token(token))?;
        let record = Record {
            token,
            owner: std::process::id(),
            program: program_name()?,
            reported: None,
            sent: false,
        };
        let terminal = Terminal::open("resume")?;
        Some(Self { terminal, record })
    }

    /// Reports awake with `state`, unless the terminal has it already.
    pub(crate) fn send(&mut self, state: &str) {
        // In the background, another program owns the record. Report again in the foreground.
        if !self.terminal.is_foreground() {
            self.record.reported = None;
            return;
        }
        if let Some(sequence) = self.record.report(state)
            && !self.terminal.send(&sequence, false)
        {
            self.record.reported = None;
        }
    }

    /// Removes the record once awake has stopped. Keeps it if `signal` stopped awake and is how
    /// a terminal ends awake, because that is when the terminal needs the record.
    ///
    /// Call it after awake has unblocked sleep, because it waits for a terminal with paused
    /// output.
    pub(crate) fn finish(mut self, signal: Option<Signal>) {
        if signal.is_some_and(Signal::ends_terminal) {
            return;
        }
        if let Some(clear) = self.record.clear()
            && !self.terminal.send(&clear, true)
        {
            // Not skipped like a status line, because the terminal would bring back an awake
            // that has stopped. If the terminal is gone, this goes nowhere.
            report_hint("the terminal may still resume awake · its output is paused");
        }
    }
}

#[derive(Debug)]
struct Record {
    token: String,
    owner: u32,
    program: String,
    /// The keys of the report the terminal has. `None` until the first report, and after one may
    /// have been lost.
    reported: Option<String>,
    /// Whether there may be a record to clear.
    sent: bool,
}

impl Record {
    /// The sequence that reports awake with `state`, or `None` if the terminal has it already.
    fn report(&mut self, state: &str) -> Option<String> {
        let argv: Vec<String> = [self.program.as_str(), "--resume", state]
            .into_iter()
            .map(|arg| base64(arg.as_bytes()))
            .collect();
        let keys = format!("argv={}", argv.join(","));
        if self.reported.as_ref() == Some(&keys) {
            return None;
        }
        let sequence = self.seal(&keys)?;
        self.reported = Some(keys);
        self.sent = true;
        Some(sequence)
    }

    /// The sequence that removes the record, or `None` if awake never reported.
    fn clear(&mut self) -> Option<String> {
        if !self.sent {
            return None;
        }
        self.reported = None;
        self.seal("clear=1")
    }

    fn seal(&self, keys: &str) -> Option<String> {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
        Some(sequence(self.owner, time, keys, &self.token))
    }
}

/// The limits of the resume command. `min_battery` and `max_drain` stop the resumed awake at the
/// same charge, `left` is the time left of the `--timeout`, and `lasted` is how long the other
/// counts have run.
pub(crate) fn limits(
    args: &Awake,
    min_battery: Percent,
    max_drain: Option<Percent>,
    left: Option<Duration>,
    lasted: Lasted,
    display: DisplayMode,
) -> Awake {
    // A count that doesn't run stays at zero.
    let minutes = |lasted: Duration| {
        if lasted.is_zero() {
            lasted
        } else {
            whole_minutes(lasted)
        }
    };
    Awake {
        min_battery,
        max_drain,
        timeout: left.map(whole_minutes),
        unplugged: args.unplugged,
        hot: args.hot,
        ignore_heat: args.ignore_heat,
        display,
        report_state: false,
        lasted: Lasted {
            unplugged: minutes(lasted.unplugged),
            hot: minutes(lasted.hot),
        },
    }
}

/// Rounds up, so the report changes once a minute. A resumed awake then never stops before its
/// `--timeout`, and never gets more of an `--unplugged` or `--hot` count than was left. At least
/// a minute, because a timeout must be longer than zero.
fn whole_minutes(left: Duration) -> Duration {
    let seconds = left.as_secs() + u64::from(left.subsec_nanos() > 0);
    Duration::from_mins(seconds.div_ceil(60).max(1))
}

fn sequence(owner: u32, time: u64, keys: &str, token: &str) -> String {
    let body = format!("pid={owner}:time={time}:{keys}");
    let mac = mac(&body, token);
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

fn mac(body: &str, token: &str) -> String {
    let digest = Sha256::new()
        .chain_update(body)
        .chain_update(":")
        .chain_update(token)
        .finalize();
    digest
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect()
}

fn is_token(token: &str) -> bool {
    (22..=64).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// The name awake was started by, which the terminal looks up on `PATH`. The absolute path if
/// awake was started by a path, because the terminal can't resume a relative one.
fn program_name() -> Option<String> {
    let name = env::args_os().next()?.into_string().ok()?;
    let program = if !name.is_empty() && !name.contains('/') && !name.starts_with('-') {
        name
    } else {
        env::current_exe()
            .ok()?
            .into_os_string()
            .into_string()
            .ok()?
    };
    (!program.chars().any(char::is_control)).then_some(program)
}

fn base64(bytes: &[u8]) -> String {
    fn digit(sextet: u8) -> char {
        char::from(match sextet & 63 {
            sextet @ 0..=25 => b'A' + sextet,
            sextet @ 26..=51 => b'a' + (sextet - 26),
            sextet @ 52..=61 => b'0' + (sextet - 52),
            62 => b'+',
            _ => b'/',
        })
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| chunk.get(at).copied().unwrap_or(0);
        let (a, b, c) = (byte(0), byte(1), byte(2));
        let digits = [a >> 2, (a << 4) | (b >> 4), (b << 2) | (c >> 6), c];
        for (at, sextet) in digits.into_iter().enumerate() {
            out.push(if at <= chunk.len() {
                digit(sextet)
            } else {
                '='
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{self, Run};
    use crate::power::percent;

    /// The token of the examples in the protocol, whose `mac`s are real.
    const TOKEN: &str = "dummy-token-replace-me";
    const TIME: u64 = 1_795_543_200;

    fn argv(args: &[&str]) -> String {
        let encoded: Vec<String> = args.iter().map(|arg| base64(arg.as_bytes())).collect();
        format!("argv={}", encoded.join(","))
    }

    #[test]
    fn matches_the_examples_in_the_protocol() {
        let nvim = argv(&[
            "nvim",
            "-S",
            "/home/user/.local/state/nvim/sessions/8f2c1d.vim",
        ]);
        assert_eq!(
            sequence(74877, TIME, &nvim, TOKEN),
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,\
             L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:\
             mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );
        assert_eq!(
            sequence(74877, TIME, "clear=1", TOKEN),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:\
             mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
        let wrap = argv(&["resume-wrap", "ssh", "devbox"]);
        assert_eq!(
            mac(&format!("pid=90412:time=1795543200:{wrap}"), TOKEN),
            "e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65"
        );
    }

    #[test]
    fn base64_pads_to_whole_quads() {
        for (text, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("2h 30m", "MmggMzBt"),
            ("\u{ff}?>", "w78/Pg=="),
        ] {
            assert_eq!(base64(text.as_bytes()), encoded, "{text:?}");
        }
    }

    #[test]
    fn a_token_is_long_and_plain() {
        assert!(is_token(TOKEN));
        assert!(is_token(&"a".repeat(64)));
        assert!(!is_token(&"a".repeat(21)));
        assert!(!is_token(&"a".repeat(65)));
        assert!(!is_token("dummy-token-replace-me:"));
    }

    fn record() -> Record {
        Record {
            token: TOKEN.to_owned(),
            owner: 812,
            program: "awake".to_owned(),
            reported: None,
            sent: false,
        }
    }

    fn args() -> anyhow::Result<Awake> {
        Ok(Awake {
            min_battery: percent(20)?,
            max_drain: Some(percent(20)?),
            timeout: Some(Duration::from_hours(2)),
            unplugged: Some(Duration::from_mins(30)),
            hot: Duration::from_mins(5),
            ignore_heat: false,
            display: DisplayMode::Off,
            report_state: false,
            lasted: Lasted::default(),
        })
    }

    #[test]
    fn reports_again_only_once_the_command_changes() {
        let mut record = record();
        assert_eq!(record.clear(), None);
        let (first, display_on) = ("b20_d20_u1800_h300_soff", "b20_d20_u1800_h300_son");
        let command = argv(&["awake", "--resume", first]);
        let report = record.report(first);
        assert!(
            report
                .as_deref()
                .is_some_and(|report| report.contains(&command)),
            "{report:?}"
        );
        assert_eq!(record.report(first), None);
        assert!(record.report(display_on).is_some());
        // As after a report that didn't reach the terminal.
        record.reported = None;
        assert!(record.report(display_on).is_some());
        let clear = record.clear();
        assert!(
            clear
                .as_deref()
                .is_some_and(|clear| clear.starts_with("\x1b]7577;pid=812:time=")
                    && clear.contains(":clear=1:mac=")),
            "{clear:?}"
        );
        assert!(record.report(first).is_some());
    }

    #[test]
    fn the_command_line_reads_the_limits_back() -> anyhow::Result<()> {
        let args = args()?;
        let left = Duration::from_secs(3_901);
        // The `--unplugged` count has run for 28 minutes and a second, and the `--hot` count
        // doesn't run.
        let lasted = Lasted {
            unplugged: Duration::from_secs(1_681),
            hot: Duration::ZERO,
        };
        let limits = limits(
            &args,
            percent(66)?,
            None,
            Some(left),
            lasted,
            DisplayMode::On,
        );
        assert_eq!(limits.resume_state(), "b66_doff_t3960_u1800_U1740_h300_son");
        let resumed = cli::parse(["awake", "--resume", &limits.resume_state()])?;
        assert_eq!(
            resumed,
            Run::Awake(Awake {
                min_battery: percent(66)?,
                max_drain: None,
                timeout: Some(Duration::from_mins(66)),
                display: DisplayMode::On,
                lasted: Lasted {
                    unplugged: Duration::from_mins(29),
                    hot: Duration::ZERO,
                },
                ..args
            })
        );
        Ok(())
    }

    #[test]
    fn rounds_the_time_left_up_to_a_minute() {
        for (seconds, minutes) in [(0, 1), (1, 1), (60, 1), (61, 2), (3_600, 60)] {
            assert_eq!(
                whole_minutes(Duration::from_secs(seconds)),
                Duration::from_mins(minutes),
                "{seconds}"
            );
        }
        assert_eq!(
            whole_minutes(Duration::from_millis(60_001)),
            Duration::from_mins(2)
        );
    }
}
