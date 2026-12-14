//! Single-instance lock, delegated to the OS rather than to pid guessing.

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PROBE_INTERVAL: Duration = Duration::from_millis(20);

/// Archive/tree I/O lock: `File::try_lock` succeeds only if no other process
/// holds it, and the kernel drops the lock when the holder exits.
/// Lives under `.cargo-compact/` so deleting `target/` cannot drop the inode.
pub fn acquire_lock(target_dir: &Path) -> io::Result<Lock> {
    let abs = crate::paths::absolute(target_dir)?;
    open_lock_at(&crate::packer::lock_path(&abs))?.try_lock_owned()
}

/// Single-instance daemon lock: held for a daemon's whole life (including waits
/// and `--watch` loops) without blocking `unpack` on the archive I/O lock.
pub fn acquire_daemon_lock(target_dir: &Path) -> io::Result<Lock> {
    let abs = crate::paths::absolute(target_dir)?;
    open_lock_at(&crate::packer::daemon_lock_path(&abs))?.try_lock_owned()
}

/// How long a restore will wait for the lock before giving up and letting the
/// build run cold.
const RESTORE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);
const RESTORE_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Take the lock exclusively, waiting as long as it takes.
///
/// The unbounded sibling of [`acquire_write_or_skip`], which is what restore
/// actually uses. This one exists for callers that must not proceed without
/// the lock — notably the test that proves a second holder really waits.
pub fn acquire_write(target_dir: &Path) -> io::Result<Lock> {
    let abs = crate::paths::absolute(target_dir)?;
    let lock = open_lock_at(&crate::packer::lock_path(&abs))?;
    lock.lock().map(|()| Lock { _file: lock })
}

/// Take the lock exclusively, but give up after [`RESTORE_WAIT`].
pub fn acquire_write_or_skip(target_dir: &Path) -> io::Result<Option<Lock>> {
    acquire_write_or_skip_with(target_dir, || {})
}

/// Like [`acquire_write_or_skip`], calling `on_wait` once on the first lock
/// contention so callers can surface a clear hint instead of appearing stalled.
pub fn acquire_write_or_skip_with(
    target_dir: &Path,
    mut on_wait: impl FnMut(),
) -> io::Result<Option<Lock>> {
    let abs = crate::paths::absolute(target_dir)?;
    let path = crate::packer::lock_path(&abs);
    let deadline = std::time::Instant::now() + RESTORE_WAIT;
    let mut notified = false;
    loop {
        let lock = open_lock_at(&path)?;
        match lock.try_lock() {
            Ok(()) => return Ok(Some(Lock { _file: lock })),
            Err(TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                if !notified {
                    on_wait();
                    notified = true;
                }
                std::thread::sleep(RESTORE_POLL);
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

fn open_lock_at(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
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

/// Shared OS lock held while a `cargo` build or restore is active on `target_dir`.
/// Dropping it releases the shared lock; running background packs poll this via
/// [`ActiveProbe`] and yield cleanly with `ErrorKind::Interrupted`.
pub struct ActiveGuard {
    _file: File,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

/// Acquire the shared active-build signal lock for `target_dir`.
pub fn acquire_active_guard(target_dir: &Path) -> io::Result<ActiveGuard> {
    let abs = crate::paths::absolute(target_dir)?;
    let file = open_lock_at(&crate::packer::active_lock_path(&abs))?;
    file.lock_shared()?;
    Ok(ActiveGuard { _file: file })
}

/// Throttled non-blocking probe for whether an [`ActiveGuard`] is currently held.
///
/// Wraps the lock file handle in a mutex so multi-threaded pack workers do not
/// contend on `try_lock()` against each other and falsely trip cancellation.
pub struct ActiveProbe {
    tripped: AtomicBool,
    state: Mutex<(File, Instant)>,
}

impl ActiveProbe {
    /// Open a probe for `target_dir` with no initial throttle delay.
    pub fn open(target_dir: &Path) -> io::Result<Self> {
        let abs = crate::paths::absolute(target_dir)?;
        let file = open_lock_at(&crate::packer::active_lock_path(&abs))?;
        let past = Instant::now() - Duration::from_secs(1);
        Ok(Self {
            tripped: AtomicBool::new(false),
            state: Mutex::new((file, past)),
        })
    }

    /// Return `true` if an active build/restore holds [`ActiveGuard`],
    /// throttling OS probes to at most once every 20 ms.
    pub fn is_active(&self) -> bool {
        self.check(true)
    }

    /// Immediately probe the OS lock without throttling (used before deleting `target/`).
    pub fn is_active_now(&self) -> bool {
        self.check(false)
    }

    fn check(&self, throttle: bool) -> bool {
        if self.tripped.load(Ordering::Relaxed) {
            return true;
        }
        let Ok(mut guard) = self.state.lock() else {
            return false;
        };
        if self.tripped.load(Ordering::Relaxed) {
            return true;
        }
        let now = Instant::now();
        if throttle && now.saturating_duration_since(guard.1) < PROBE_INTERVAL {
            return false;
        }
        guard.1 = now;
        match guard.0.try_lock() {
            Ok(()) => {
                let _ = guard.0.unlock();
                false
            }
            Err(TryLockError::WouldBlock) => {
                self.tripped.store(true, Ordering::Relaxed);
                true
            }
            Err(TryLockError::Error(_)) => false,
        }
    }
}
