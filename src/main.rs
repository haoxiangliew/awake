//! The `awake` command. [`system`] explains how each system blocks sleep.

mod awake;
mod cli;
mod power;
mod sleep;
mod system;

use std::error::Error as StdError;
use std::fmt::{self, Display};
use std::io::{self, Write as _};
use std::process::ExitCode;

use crate::cli::Run;

fn main() -> ExitCode {
    let run = match cli::parse(std::env::args_os()) {
        Ok(run) => run,
        Err(err) => {
            // Help and version go to stdout with code 0, and errors to stderr with code 2.
            if err.print().is_err() {
                return ExitCode::FAILURE;
            }
            return u8::try_from(err.exit_code()).map_or(ExitCode::FAILURE, ExitCode::from);
        }
    };

    let result = match run {
        Run::Awake(args) => awake::run(&args),
        Run::Restore => awake::restore(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            report_error(&err);
            if let Some(hint) = err.hint() {
                report_hint(hint);
            }
            ExitCode::FAILURE
        }
    }
}

/// Reports awake's status. Skips it if the write would stall awake, because a stalled awake keeps
/// sleep blocked without checking its limits.
fn report(message: impl Display) {
    if !system::write_stalls(io::stderr()) {
        print(message);
    }
}

/// Reports `err` even if the write stalls awake, because awake is about to exit.
fn report_error(err: &dyn StdError) {
    print(Chain(err));
}

fn report_hint(hint: &str) {
    print(hint);
}

fn print(message: impl Display) {
    // If stderr is gone, there is nowhere left to report to.
    drop(writeln!(io::stderr().lock(), "awake: {message}"));
}

/// Shows an error and its chain of sources on one line, separated by `: `.
struct Chain<'a>(&'a dyn StdError);

impl Display for Chain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(err) = source {
            write!(f, ": {err}")?;
            source = err.source();
        }
        Ok(())
    }
}
