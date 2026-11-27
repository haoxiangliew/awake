use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use super::PmsetError;

/// Only one awake may own `disablesleep`. Otherwise the first to stop would re-enable sleep while
/// the other still needs it.
pub(super) const LOCK: &str = "/var/run/awake.lock";

/// Holds [`LOCK`] until every copy of the file is closed. The kernel releases it when awake exits,
/// even by SIGKILL.
#[derive(Debug)]
pub(super) struct RunLock {
    file: File,
}

impl RunLock {
    pub(super) fn acquire() -> Result<Self, PmsetError> {
        Self::acquire_at(Path::new(LOCK))
    }

    pub(super) fn acquire_at(path: &Path) -> Result<Self, PmsetError> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(PmsetError::Lock)?;
        file.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => PmsetError::Running,
            TryLockError::Error(err) => PmsetError::Lock(err),
        })?;
        Ok(Self { file })
    }

    /// A copy of the lock file. A process that holds it keeps the lock after awake exits.
    pub(super) fn share(&self) -> io::Result<File> {
        self.file.try_clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_run_holds_the_lock() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("awake.lock");
        let _first = RunLock::acquire_at(&path)?;
        assert!(matches!(
            RunLock::acquire_at(&path),
            Err(PmsetError::Running)
        ));
        Ok(())
    }
}
