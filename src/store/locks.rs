//! Store-wide locks: RW lock against `gc` and bounded concurrency slots for `pack_shared`.

use crate::lockfile::ActiveProbe;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_MAX_PACKERS: usize = 2;
const MAX_PACKERS_CAP: usize = 16;
const SLOT_POLL: Duration = Duration::from_millis(5);

/// Maximum concurrent shared-store packers (`CARGO_COMPACT_MAX_PACKERS`, default `2`).
pub fn max_packers() -> usize {
    parse_max_packers(std::env::var("CARGO_COMPACT_MAX_PACKERS").ok().as_deref())
}

fn parse_max_packers(raw: Option<&str>) -> usize {
    raw.and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_PACKERS)
        .clamp(1, MAX_PACKERS_CAP)
}

/// Shared lock held by `pack_shared` / `unpack_shared` so `gc` waits instead of racing.
pub(crate) struct StoreReadLock {
    _file: File,
}

impl Drop for StoreReadLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

/// Exclusive lock held by `gc_store` so no pack or unpack runs concurrently.
pub(crate) struct StoreWriteLock {
    _file: File,
}

impl Drop for StoreWriteLock {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

/// Semaphore slot bounding concurrent `pack_shared` invocations against one store.
pub(crate) struct PackSlot {
    _file: File,
}

impl Drop for PackSlot {
    fn drop(&mut self) {
        let _ = self._file.unlock();
    }
}

fn locks_dir(store: &Path) -> PathBuf {
    store.join("locks")
}

fn open_lock(path: &Path) -> io::Result<File> {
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

pub(crate) fn acquire_store_read_lock(store: &Path) -> io::Result<StoreReadLock> {
    let f = open_lock(&locks_dir(store).join("store.lock"))?;
    f.lock_shared()?;
    Ok(StoreReadLock { _file: f })
}

pub(crate) fn acquire_store_write_lock(store: &Path) -> io::Result<StoreWriteLock> {
    let f = open_lock(&locks_dir(store).join("store.lock"))?;
    f.lock()?;
    Ok(StoreWriteLock { _file: f })
}

pub(crate) fn acquire_pack_slot(store: &Path, probe: &ActiveProbe) -> io::Result<PackSlot> {
    let slots = max_packers();
    let dir = locks_dir(store);
    loop {
        if probe.is_active_now() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled: build active on target/",
            ));
        }
        for slot in 0..slots {
            let f = open_lock(&dir.join(format!("pack-{slot}.lock")))?;
            match f.try_lock() {
                Ok(()) => return Ok(PackSlot { _file: f }),
                Err(TryLockError::WouldBlock) => continue,
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        std::thread::sleep(SLOT_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_max_packers_defaults_and_clamps() {
        assert_eq!(parse_max_packers(None), 2);
        assert_eq!(parse_max_packers(Some("")), 2);
        assert_eq!(parse_max_packers(Some("abc")), 2);
        assert_eq!(parse_max_packers(Some("0")), 1);
        assert_eq!(parse_max_packers(Some("4")), 4);
        assert_eq!(parse_max_packers(Some("99")), MAX_PACKERS_CAP);
    }
}
