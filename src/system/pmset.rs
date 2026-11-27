//! `pmset`, the macOS power management tool. awake reads the battery and the sleep settings with
//! it, and turns `disablesleep` on and off.

use std::process::{Command, Stdio};

use super::command::{self, CommandError};

/// An absolute path, so `sudo` and a changed `PATH` can't run another `pmset`.
pub(crate) const PMSET: &str = "/usr/bin/pmset";

pub(crate) fn query(args: &[&str]) -> Result<String, CommandError> {
    let mut pmset = Command::new(PMSET);
    pmset.args(args);
    command::run(pmset, Stdio::null())
}
