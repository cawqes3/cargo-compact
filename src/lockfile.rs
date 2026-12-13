//! Single-instance lock, delegated to the OS rather than to pid guessing.

use crate::LOCK_FILE;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// Single-instance lock on `target/`: `File::try_lock` succeeds only if no
/// other process holds it, and the kernel drops the lock when the holder exits.
/// No pid file, no `/proc` polling, and a crash cannot leave a stale lock.
pub fn acquire_lock(target_dir: &Path) -> io::Result<Lock> {
    let path = target_dir.join(LOCK_FILE);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(Lock { path, _file: file }),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another cargo-compact holds it",
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

pub struct Lock {
    path: PathBuf,
    /// Held for the lock's lifetime; unlocking happens on drop.
    _file: File,
}

impl Drop for Lock {
    fn drop(&mut self) {
        // The file itself is removed too, so a later run starts clean. The
        // unlink races nobody: the lock is advisory and scoped to this fd.
        if let Err(e) = fs::remove_file(&self.path)
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!(
                "cargo-compact: could not remove {}: {e}",
                self.path.display()
            );
        }
    }
}
