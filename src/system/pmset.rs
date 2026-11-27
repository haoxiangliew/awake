//! `pmset`, the macOS power management tool. awake reads the battery and the sleep settings with
//! it, turns `disablesleep` on and off, and turns the display off.

use super::command::{self, CommandError};

pub(crate) const PMSET: &str = "/usr/bin/pmset";

pub(crate) fn run(args: &[&str]) -> Result<String, CommandError> {
    command::output(PMSET, args)
}
