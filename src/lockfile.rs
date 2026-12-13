//! Single-instance lock, delegated to the OS rather than to pid guessing.

use crate::LOCK_FILE;
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

/// Single-instance lock on `target/`: `File::try_lock` succeeds only if no
/// other process holds it, and the kernel drops the lock when the holder exits.
/// No pid file, no `/proc` polling, and a crash cannot leave a stale lock.
pub fn acquire_lock(target_dir: &Path) -> io::Result<Lock> {
    let path = target_dir.join(LOCK_FILE);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(Lock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "another cargo-compact holds it",
        )),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Held for the lock's lifetime. The backing file is deliberately *not*
/// unlinked on drop: removing it races two other processes. B can open the
/// file and take the lock while C opens the same path; if this drop removed it
/// first, C would create a new inode and both would believe they hold an
/// exclusive lock. The kernel drops the lock when this fd closes, so the
/// leftover file is already unlocked and costs nothing — `walk` skips it.
pub struct Lock {
    _file: File,
}
