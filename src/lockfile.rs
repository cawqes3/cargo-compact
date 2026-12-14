//! Single-instance lock, delegated to the OS rather than to pid guessing.

use crate::LOCK_FILE;
use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

/// Single-instance lock on `target/`: `File::try_lock` succeeds only if no
/// other process holds it, and the kernel drops the lock when the holder exits.
/// No pid file, no `/proc` polling, and a crash cannot leave a stale lock.
pub fn acquire_lock(target_dir: &Path) -> io::Result<Lock> {
    open_lock(target_dir)?.try_lock_owned()
}

/// How long a restore will wait for the lock before giving up and letting the
/// build run cold. The packer holds the lock only for the duration of one pack,
/// but the daemon takes it *before* waiting up to ten minutes for a build to
/// exit, so an unbounded wait here would stall every build that overlaps a
/// daemon's wait window. Going cold costs a rebuild; blocking costs minutes.
const RESTORE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const RESTORE_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Take the lock exclusively, waiting as long as it takes.
///
/// The unbounded sibling of [`acquire_write_or_skip`], which is what restore
/// actually uses. This one exists for callers that must not proceed without
/// the lock — notably the test that proves a second holder really waits.
///
/// Exclusive, not shared: two restores running at once write the same files,
/// and `extract_file` truncates before it writes, so an interleaved pair can
/// leave a partially written artifact. Sharing would also let a restore read
/// the index while a pack is mid-append.
pub fn acquire_write(target_dir: &Path) -> io::Result<Lock> {
    let lock = open_lock(target_dir)?;
    lock.lock().map(|()| Lock { _file: lock })
}

/// Take the lock exclusively, but give up after [`RESTORE_WAIT`].
///
/// The timeout matters because a pack legitimately holds the lock for its whole
/// duration, and a build waiting behind a large pack should fall back to a cold
/// build rather than stalling for the length of it.
pub fn acquire_write_or_skip(target_dir: &Path) -> io::Result<Option<Lock>> {
    let deadline = std::time::Instant::now() + RESTORE_WAIT;
    loop {
        let lock = open_lock(target_dir)?;
        match lock.try_lock() {
            Ok(()) => return Ok(Some(Lock { _file: lock })),
            Err(TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(RESTORE_POLL);
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

fn open_lock(target_dir: &Path) -> io::Result<File> {
    let path = target_dir.join(LOCK_FILE);
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
}

trait TryLockOwned {
    fn try_lock_owned(self) -> io::Result<Lock>;
}

impl TryLockOwned for File {
    fn try_lock_owned(self) -> io::Result<Lock> {
        match self.try_lock() {
            Ok(()) => Ok(Lock { _file: self }),
            Err(TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "another cargo-compact holds it",
            )),
            Err(TryLockError::Error(e)) => Err(e),
        }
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
