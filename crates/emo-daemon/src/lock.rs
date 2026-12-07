//! The exclusive file lock and its deterministic release.
//!
//! The daemon owns one home at a time, and the CLI serializes setup writes
//! for one home. Both use an advisory `flock` on a dedicated lock file, and
//! both must release it deterministically, so they share this module.

use std::fs::{File, OpenOptions};
use std::path::Path;

use fs2::FileExt;

/// Why an exclusive file lock could not be taken.
#[derive(Debug)]
pub enum LockError {
    /// The lock file could not be opened, or the lock call itself failed.
    Io(std::io::Error),
    /// Another holder already owns the lock.
    Contended,
}

impl std::fmt::Display for LockError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "lock file error: {error}"),
            Self::Contended => write!(formatter, "the lock is held by another owner"),
        }
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Contended => None,
        }
    }
}

/// An exclusive advisory lock whose release is deterministic.
///
/// A `flock` lock belongs to the *open file description*, not to the process
/// and not to the descriptor. Any duplicate of that description keeps the lock
/// alive after the holder closes its own descriptor. A child that inherits a
/// descriptor across `fork` holds exactly such a duplicate, and the duplicate
/// exists for as long as the child is between `fork` and `exec`.
///
/// Releasing therefore issues an explicit unlock before the descriptor is
/// closed. Unlocking clears the lock on the shared open file description
/// regardless of how many duplicates of it exist elsewhere, so the lock is
/// gone as soon as the owner releases it. Closing the descriptor alone would
/// leave the lock held for as long as any duplicate survives, and the next
/// owner of the same home would then be refused.
#[derive(Debug)]
pub struct ExclusiveFileLock {
    /// `None` once the lock has been released.
    file: Option<File>,
}

impl ExclusiveFileLock {
    /// Open `path` and take the exclusive lock without waiting.
    ///
    /// The exclusive semantics are unchanged: the lock is still refused while
    /// any other open file description holds it.
    pub fn try_acquire(path: &Path) -> Result<Self, LockError> {
        Self::try_lock_file(open_lock_file(path)?)
    }

    /// Open `path` and take the exclusive lock, waiting for the current
    /// holder to release it.
    pub fn acquire(path: &Path) -> Result<Self, LockError> {
        Self::lock_file(open_lock_file(path)?)
    }

    /// Take the exclusive lock on an already-open file without waiting.
    ///
    /// Use this when the file must have its permissions adjusted before it
    /// becomes the lock file.
    pub fn try_lock_file(file: File) -> Result<Self, LockError> {
        file.try_lock_exclusive()
            .map_err(|_| LockError::Contended)?;
        Ok(Self { file: Some(file) })
    }

    /// Take the exclusive lock on an already-open file, waiting for the
    /// current holder to release it.
    pub fn lock_file(file: File) -> Result<Self, LockError> {
        file.lock_exclusive().map_err(LockError::Io)?;
        Ok(Self { file: Some(file) })
    }

    /// The locked descriptor.
    ///
    /// A duplicate of this descriptor refers to the same open file
    /// description, and therefore keeps the lock alive exactly as a
    /// descriptor inherited across `fork` does.
    pub fn descriptor(&self) -> &File {
        self.file
            .as_ref()
            .expect("the lock descriptor is present until it is released")
    }

    /// Release the lock.
    ///
    /// This is idempotent: the lock is unlocked exactly once, and the
    /// descriptor is closed as part of the release.
    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            // Unlock first, close second. Unlocking clears the lock on the
            // shared open file description even when another duplicate of it
            // is still open elsewhere; closing first would leave that
            // duplicate holding the lock.
            //
            // The trait is named explicitly because `std::fs::File` also
            // exposes an inherent `unlock`.
            let _ = FileExt::unlock(&file);
            drop(file);
        }
    }
}

impl Drop for ExclusiveFileLock {
    fn drop(&mut self) {
        self.release();
    }
}

fn open_lock_file(path: &Path) -> Result<File, LockError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(LockError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_while_the_lock_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let _held = ExclusiveFileLock::try_acquire(&path).unwrap();
        let error = ExclusiveFileLock::try_acquire(&path).unwrap_err();
        assert!(matches!(error, LockError::Contended));
    }

    #[test]
    fn the_lock_is_free_again_after_a_release() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let held = ExclusiveFileLock::try_acquire(&path).unwrap();
        drop(held);
        let _replacement = ExclusiveFileLock::try_acquire(&path).unwrap();
    }

    #[test]
    fn release_frees_the_lock_even_while_a_duplicate_descriptor_exists() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let mut held = ExclusiveFileLock::try_acquire(&path).unwrap();
        // A duplicate descriptor refers to the same open file description.
        // This is the state a child process is in between `fork` and `exec`.
        let duplicate = held.descriptor().try_clone().unwrap();
        held.release();
        // The duplicate still references the open file description, so the
        // lock must already be gone. Releasing by closing the descriptor
        // alone would leave the home locked.
        let _replacement = ExclusiveFileLock::try_acquire(&path)
            .expect("the lock must be free even though a duplicate descriptor exists");
        drop(duplicate);
    }

    #[test]
    fn release_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("lock");
        let mut held = ExclusiveFileLock::try_acquire(&path).unwrap();
        held.release();
        held.release();
        let _replacement = ExclusiveFileLock::try_acquire(&path).unwrap();
    }
}
