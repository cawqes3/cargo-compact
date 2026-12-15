//! Restoring a `target/` directory from the shared content-addressed store.

use super::blob_path;
use crate::archive::read_index_with_magic;
use crate::extract::{
    COPY_CHUNK, RestorePlan, ensure_inside, restore_dir, restore_mode, restore_mtime, safe_join,
    stream_decompress,
};
use crate::format::{self, Entry};
use crate::packer::index_path;
use crate::paths::MAX_UNPACK_THREADS;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

/// Restore every missing or changed file in `target_dir` from `store`.
pub fn unpack_shared(
    target_dir: &Path,
    store: &Path,
    threads: u32,
    on_start: impl FnOnce(RestorePlan),
) -> io::Result<RestorePlan> {
    let _store_read = super::locks::acquire_store_read_lock(store)?;
    let idx = index_path(target_dir);
    let entries = read_index_with_magic(&idx, format::CAS_MAGIC)?;
    let mut todo: Vec<(Entry, PathBuf)> = Vec::new();
    for e in entries {
        let dest = safe_join(target_dir, Path::new(&e.path))?;
        if e.is_dir() {
            restore_dir(target_dir, &dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            ensure_inside(target_dir, parent)?;
            fs::create_dir_all(parent)?;
        }
        if already_current_shared(&dest, &e) {
            continue;
        }
        todo.push((e, dest));
    }
    if todo.is_empty() {
        return Ok(RestorePlan::default());
    }
    let plan = RestorePlan {
        files: todo.len() as u64,
        bytes: todo.iter().map(|(e, _)| e.raw_len).sum(),
    };
    on_start(plan);
    extract_shared_batch(store, &todo, threads)?;
    Ok(plan)
}

fn extract_shared_batch(store: &Path, todo: &[(Entry, PathBuf)], threads: u32) -> io::Result<u64> {
    let workers = (threads.clamp(1, MAX_UNPACK_THREADS) as usize).min(todo.len());
    let next = AtomicUsize::new(0);
    let failure: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while failure.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((entry, dest)) = todo.get(i) else {
                        break;
                    };
                    if let Err(e) = extract_one_blob(store, entry, dest) {
                        failure
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(e);
                        break;
                    }
                }
            });
        }
    });
    match failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
        Some(e) => Err(e),
        None => Ok(todo.len() as u64),
    }
}

fn extract_one_blob(store: &Path, entry: &Entry, dest: &Path) -> io::Result<()> {
    let blob = blob_path(store, entry.comp_off, entry.hash, entry.raw_len);
    stream_decompress(File::open(&blob)?, dest)?;
    restore_mtime(dest, entry)?;
    restore_mode(dest, entry.mode)
}

fn already_current_shared(dest: &Path, e: &Entry) -> bool {
    let Ok(meta) = fs::metadata(dest) else {
        return false;
    };
    if !meta.is_file() || meta.len() != e.raw_len {
        return false;
    }
    if e.mtime_sec > 0
        && let Ok(modified) = meta.modified()
        && let Ok(dur) = modified.duration_since(UNIX_EPOCH)
        && dur.as_secs() == e.mtime_sec as u64
        && dur.subsec_nanos() == e.mtime_nsec
    {
        return true;
    }
    format::hash_file128(dest, COPY_CHUNK).is_ok_and(|h| h == (e.hash, e.comp_off))
}
