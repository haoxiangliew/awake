use super::command::{self, CommandError};

pub(crate) const PMSET: &str = "/usr/bin/pmset";

pub(crate) fn run(args: &[&str]) -> Result<String, CommandError> {
    command::output(PMSET, args)
}
