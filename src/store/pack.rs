//! Packing a `target/` directory into the shared content-addressed store.

use super::locks::{acquire_pack_slot, acquire_store_read_lock};
use super::{TempGuard, blob_path, ref_path, write_atomic};
use crate::archive::{
    PackStats, drift_after_pack_entries, entry_meta, old_entry, read_index_with_magic, walk,
};
use crate::extract::COPY_CHUNK;
use crate::format::{self, Entry};
use crate::level::Level;
use crate::lockfile::ActiveProbe;
use crate::packer::{
    delete_tree, index_path, record_toolchain, refuse_incomplete, store_pointer_path,
};
use crate::paths::{MAX_PACK_THREADS, absolute};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct Job {
    slot: usize,
    path: PathBuf,
    rel: String,
    mode: u32,
    sec: i64,
    nsec: u32,
}

/// Pack `target_dir` into `store`, writing `<project>/.cargo-compact/<stem>.ccidx`.
/// With `swap`, verifies all referenced blobs + drift and removes `target_dir`.
pub fn pack_shared(
    target_dir: &Path,
    store: &Path,
    level: Level,
    threads: u32,
    swap: bool,
) -> io::Result<PackStats> {
    let target_dir = absolute(target_dir)?;
    if !target_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "target dir missing",
        ));
    }
    let probe = ActiveProbe::open(&target_dir)?;
    if probe.is_active_now() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "cancelled: build active on target/",
        ));
    }
    fs::create_dir_all(store)?;
    let store = fs::canonicalize(store).unwrap_or_else(|_| store.to_path_buf());
    let _slot = acquire_pack_slot(&store, &probe)?;
    let _store_read = acquire_store_read_lock(&store)?;

    let idx_path = index_path(&target_dir);
    let mut old_entries = read_index_with_magic(&idx_path, format::CAS_MAGIC).unwrap_or_default();
    let have_old = idx_path.is_file() && !old_entries.is_empty();
    old_entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));

    let items = walk(&target_dir);
    if have_old && !items.iter().any(|i| i.kind == crate::archive::Kind::File) {
        return Err(io::Error::other(
            "no regular files to archive; kept the previous index",
        ));
    }

    let (mut entries, jobs, mut stats) = plan_items(items, &old_entries, &store)?;
    let outcomes = run_jobs(&jobs, &store, level, threads, &probe)?;
    let mut new_blobs: HashSet<(u64, u64, u64)> = HashSet::new();
    for (slot, entry, reused) in outcomes {
        if reused {
            stats.reused += 1;
        } else {
            stats.recompressed += 1;
            new_blobs.insert((entry.comp_off, entry.hash, entry.raw_len));
        }
        stats.archive_bytes += entry.comp_len;
        entries[slot] = Some(entry);
    }

    let entries: Vec<Entry> = entries.into_iter().flatten().collect();
    publish_index(&idx_path, &target_dir, &store, &entries)?;
    record_toolchain(&target_dir);

    if swap {
        refuse_incomplete(&stats)?;
        verify_shared(&store, &entries, &new_blobs, threads, &probe)?;
        check_drift(&target_dir, entries)?;
        if probe.is_active_now() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled: build active on target/",
            ));
        }
        delete_tree(&target_dir)?;
    }
    Ok(stats)
}

fn plan_items(
    items: Vec<crate::archive::Item>,
    old: &[Entry],
    store: &Path,
) -> io::Result<(Vec<Option<Entry>>, Vec<Job>, PackStats)> {
    let mut entries = Vec::with_capacity(items.len());
    let mut jobs = Vec::new();
    let mut stats = PackStats::default();
    for item in items {
        match item.kind {
            crate::archive::Kind::Unsupported => stats.unsupported += 1,
            crate::archive::Kind::Dir => {
                let (mode, sec, nsec) = entry_meta(&fs::metadata(&item.path)?);
                let _ = mode;
                stats.dirs += 1;
                entries.push(Some(Entry {
                    path: item.rel,
                    mode: format::DIR_MODE,
                    mtime_sec: sec,
                    mtime_nsec: nsec,
                    raw_len: 0,
                    hash: 0,
                    comp_off: 0,
                    comp_len: 0,
                }));
            }
            crate::archive::Kind::File => {
                let meta = fs::metadata(&item.path)?;
                let (mode, sec, nsec) = entry_meta(&meta);
                stats.files += 1;
                if let Some(prev) = old_entry(old, &item.rel)
                    && prev.raw_len == meta.len()
                    && prev.mtime_sec == sec
                    && prev.mtime_nsec == nsec
                    && prev.comp_len > 0
                    && blob_path(store, prev.comp_off, prev.hash, prev.raw_len).is_file()
                {
                    stats.reused += 1;
                    stats.archive_bytes += prev.comp_len;
                    entries.push(Some(prev.clone()));
                } else {
                    let slot = entries.len();
                    entries.push(None);
                    jobs.push(Job {
                        slot,
                        path: item.path,
                        rel: item.rel,
                        mode,
                        sec,
                        nsec,
                    });
                }
            }
        }
    }
    Ok((entries, jobs, stats))
}

fn run_jobs(
    jobs: &[Job],
    store: &Path,
    level: Level,
    threads: u32,
    probe: &ActiveProbe,
) -> io::Result<Vec<(usize, Entry, bool)>> {
    if jobs.is_empty() {
        return Ok(Vec::new());
    }
    let workers = (threads.clamp(1, MAX_PACK_THREADS) as usize).min(jobs.len());
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, Entry, bool)>> = Mutex::new(Vec::with_capacity(jobs.len()));
    let failure: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                while failure.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
                    if probe.is_active() {
                        failure
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "cancelled: build active on target/",
                            ));
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(i) else { break };
                    match store_job(job, store, level) {
                        Ok(res) => results.lock().unwrap_or_else(|p| p.into_inner()).push(res),
                        Err(e) => {
                            failure
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .get_or_insert(e);
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
        return Err(e);
    }
    Ok(results.into_inner().unwrap_or_else(|p| p.into_inner()))
}

fn store_job(job: &Job, store: &Path, level: Level) -> io::Result<(usize, Entry, bool)> {
    let ((lo, hi), raw_len) = format::hash_file128_len(&job.path, COPY_CHUNK)?;
    let dst = blob_path(store, hi, lo, raw_len);
    let (comp_len, reused) = if let Ok(md) = fs::metadata(&dst)
        && md.is_file()
        && (md.len() > 0 || raw_len == 0)
    {
        (md.len(), true)
    } else {
        (compress_blob(&job.path, &dst, level)?, false)
    };
    Ok((
        job.slot,
        Entry {
            path: job.rel.clone(),
            mode: job.mode,
            mtime_sec: job.sec,
            mtime_nsec: job.nsec,
            raw_len,
            hash: lo,
            comp_off: hi,
            comp_len,
        },
        reused,
    ))
}

fn compress_blob(src: &Path, dst: &Path, level: Level) -> io::Result<u64> {
    let parent = dst
        .parent()
        .ok_or_else(|| io::Error::other("blob path missing parent"))?;
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".tmp-{}-{seq}", std::process::id()));
    let mut guard = TempGuard(tmp.clone());

    let mut input = io::BufReader::with_capacity(COPY_CHUNK, File::open(src)?);
    let out = File::create(&tmp)?;
    let mut enc = zstd::stream::write::Encoder::new(out, level.get() as i32)
        .map_err(|e| io::Error::other(e.to_string()))?;
    io::copy(&mut input, &mut enc)?;
    let mut out = enc.finish().map_err(|e| io::Error::other(e.to_string()))?;
    out.flush()?;
    let comp_len = out.metadata()?.len();
    drop(out);

    match fs::rename(&tmp, dst) {
        Ok(()) => {
            guard.disarm();
            Ok(comp_len)
        }
        Err(e) if dst.is_file() => {
            let _ = e;
            Ok(fs::metadata(dst)?.len())
        }
        Err(e) => Err(e),
    }
}

fn publish_index(
    idx_path: &Path,
    target_dir: &Path,
    store: &Path,
    entries: &[Entry],
) -> io::Result<()> {
    let mut buf = Vec::new();
    format::write_header_with(&mut buf, format::CAS_MAGIC)?;
    let index = format::encode_index(entries);
    buf.extend_from_slice(&index);
    buf.extend_from_slice(&format::footer(format::HEADER_LEN as u64));
    write_atomic(idx_path, &buf)?;
    write_atomic(
        &store_pointer_path(target_dir),
        store.to_string_lossy().as_bytes(),
    )?;
    write_atomic(
        &ref_path(store, idx_path),
        idx_path.to_string_lossy().as_bytes(),
    )
}

fn verify_shared(
    store: &Path,
    entries: &[Entry],
    new_blobs: &HashSet<(u64, u64, u64)>,
    threads: u32,
    probe: &ActiveProbe,
) -> io::Result<()> {
    let mut to_decode: Vec<(u64, u64, u64)> = Vec::with_capacity(new_blobs.len());
    let mut cached: Vec<(u64, u64, u64)> = Vec::new();
    for e in entries.iter().filter(|e| !e.is_dir()) {
        let key = (e.comp_off, e.hash, e.raw_len);
        if new_blobs.contains(&key) {
            to_decode.push(key);
        } else {
            cached.push(key);
        }
    }
    to_decode.sort_unstable();
    to_decode.dedup();
    cached.sort_unstable();
    cached.dedup();

    for &(hi, lo, raw_len) in &cached {
        if probe.is_active() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled: build active on target/",
            ));
        }
        let path = blob_path(store, hi, lo, raw_len);
        let md = fs::metadata(&path).map_err(|e| {
            io::Error::other(format!("cached blob {} missing ({e})", path.display()))
        })?;
        if !md.is_file() || (md.len() == 0 && raw_len > 0) {
            return Err(io::Error::other(format!(
                "cached blob {} is incomplete",
                path.display()
            )));
        }
    }

    if to_decode.is_empty() {
        return Ok(());
    }
    let workers = (threads.clamp(1, MAX_PACK_THREADS) as usize).min(to_decode.len());
    let next = AtomicUsize::new(0);
    let failure: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let mut buf = vec![0u8; COPY_CHUNK];
                while failure.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
                    if probe.is_active() {
                        failure
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .get_or_insert(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "cancelled: build active on target/",
                            ));
                        break;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&(hi, lo, raw_len)) = to_decode.get(i) else {
                        break;
                    };
                    if let Err(e) = verify_one_blob(store, hi, lo, raw_len, &mut buf) {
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
        None => Ok(()),
    }
}

fn verify_one_blob(store: &Path, hi: u64, lo: u64, raw_len: u64, buf: &mut [u8]) -> io::Result<()> {
    let path = blob_path(store, hi, lo, raw_len);
    let mut dec = zstd::stream::read::Decoder::new(File::open(&path)?)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let mut h = format::Hash128::new();
    let mut total = 0u64;
    loop {
        let n = dec.read(buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
    }
    if total != raw_len || h.finish() != (lo, hi) {
        return Err(io::Error::other(format!(
            "blob {} failed integrity verification",
            path.display()
        )));
    }
    Ok(())
}

fn check_drift(target_dir: &Path, entries: Vec<Entry>) -> io::Result<()> {
    let drifted = drift_after_pack_entries(target_dir, entries)?;
    if drifted.is_empty() {
        return Ok(());
    }
    let sample: Vec<&str> = drifted.iter().take(5).map(String::as_str).collect();
    Err(io::Error::other(format!(
        "{} file(s) changed during the pack ({}); index written but target/ kept",
        drifted.len(),
        sample.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_shared_rejects_missing_cached_blob() {
        let base = std::env::temp_dir().join(format!("cc-verify-cached-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let target = base.join("target");
        let store = base.join("store");
        fs::create_dir_all(target.join("debug/deps")).unwrap();
        let file = target.join("debug/deps/liba.rlib");
        fs::write(&file, b"cached-payload").unwrap();

        pack_shared(&target, &store, Level::new(1), 1, false).unwrap();
        let entries = read_index_with_magic(&index_path(&target), format::CAS_MAGIC).unwrap();
        let entry = entries.iter().find(|e| !e.is_dir()).unwrap();
        fs::remove_file(blob_path(&store, entry.comp_off, entry.hash, entry.raw_len)).unwrap();

        let probe = ActiveProbe::open(&target).unwrap();
        let err = verify_shared(&store, &entries, &HashSet::new(), 1, &probe).unwrap_err();
        assert!(err.to_string().contains("missing"), "unexpected err: {err}");
        let _ = fs::remove_dir_all(&base);
    }
}
