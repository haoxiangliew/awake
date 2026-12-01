//! The `awake` command. [`system`] explains how each system blocks sleep.

mod awake;
mod cli;
mod power;
mod sleep;
mod system;

use std::process::ExitCode;

use crate::cli::Run;
use crate::system::report::{load_time_zone, report_error, report_hint};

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
        Run::Awake(args) => {
            // Before awake handles signals, so that Ctrl-C still ends a lookup that hangs.
            load_time_zone();
            awake::run(&args)
        }
        // Re-enabling sleep must not wait for a time zone lookup, and neither must the error if
        // it fails.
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
