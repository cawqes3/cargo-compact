//! Garbage collection of unreferenced blobs in the shared CAS store.

use super::blob_filename;
use crate::archive::read_index_with_magic;
use crate::format;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const STALE_TEMP_AGE: Duration = Duration::from_secs(3600);

/// Summary of a `gc_store` run.
#[derive(Debug, Clone, Default)]
pub struct GcStats {
    pub live_refs: u64,
    pub pruned_refs: u64,
    pub live_blobs: u64,
    pub removed_blobs: u64,
    pub removed_bytes: u64,
}

impl GcStats {
    pub fn json(&self) -> String {
        format!(
            "{{\"live_refs\":{},\"pruned_refs\":{},\"live_blobs\":{},\"removed_blobs\":{},\"removed_bytes\":{}}}",
            self.live_refs,
            self.pruned_refs,
            self.live_blobs,
            self.removed_blobs,
            self.removed_bytes
        )
    }
}

/// Remove unreferenced blobs and stale refs from `store`.
pub fn gc_store(store: &Path, dry_run: bool) -> io::Result<GcStats> {
    if !store.exists() {
        return Ok(GcStats::default());
    }
    let _store_write = super::locks::acquire_store_write_lock(store)?;
    let mut stats = GcStats::default();
    let live = collect_live_blobs(&store.join("refs"), dry_run, &mut stats)?;
    sweep_blobs(&store.join("blobs"), &live, dry_run, &mut stats)?;
    Ok(stats)
}

fn collect_live_blobs(
    refs_dir: &Path,
    dry_run: bool,
    stats: &mut GcStats,
) -> io::Result<HashSet<String>> {
    let mut live = HashSet::new();
    let Ok(entries) = fs::read_dir(refs_dir) else {
        return Ok(live);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("ref") {
            continue;
        }
        let target = fs::read_to_string(&path).unwrap_or_default();
        let idx = PathBuf::from(target.trim());
        if let Ok(idx_entries) = read_index_with_magic(&idx, format::CAS_MAGIC) {
            stats.live_refs += 1;
            for e in idx_entries.iter().filter(|e| !e.is_dir()) {
                live.insert(blob_filename(e.comp_off, e.hash, e.raw_len));
            }
        } else {
            stats.pruned_refs += 1;
            if !dry_run {
                let _ = fs::remove_file(&path);
            }
        }
    }
    Ok(live)
}

fn sweep_blobs(
    blobs_dir: &Path,
    live: &HashSet<String>,
    dry_run: bool,
    stats: &mut GcStats,
) -> io::Result<()> {
    let Ok(shards) = fs::read_dir(blobs_dir) else {
        return Ok(());
    };
    let now = SystemTime::now();
    for shard in shards.flatten() {
        let Ok(files) = fs::read_dir(shard.path()) else {
            continue;
        };
        for file in files.flatten() {
            sweep_one_file(&file.path(), live, now, dry_run, stats);
        }
    }
    Ok(())
}

fn sweep_one_file(
    path: &Path,
    live: &HashSet<String>,
    now: SystemTime,
    dry_run: bool,
    stats: &mut GcStats,
) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    if name.starts_with(".tmp-") {
        let stale = meta
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_none_or(|age| age >= STALE_TEMP_AGE);
        if stale && (dry_run || fs::remove_file(path).is_ok()) {
            stats.removed_bytes += meta.len();
        }
        return;
    }
    if !name.ends_with(".zst") {
        return;
    }
    if live.contains(name) {
        stats.live_blobs += 1;
    } else if dry_run || fs::remove_file(path).is_ok() {
        stats.removed_blobs += 1;
        stats.removed_bytes += meta.len();
    }
}
