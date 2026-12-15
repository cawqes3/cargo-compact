//! Restoring a tree from the container built by [`crate::archive`].

use crate::archive::read_index;
use crate::format::{self, Entry};
use crate::paths::{MAX_UNPACK_THREADS, default_unpack_threads};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::UNIX_EPOCH;

/// Unit for buffer sizing; see [`crate::archive`].
const KIB: u64 = 1024;
/// Buffer for streaming decompression and hashing.
pub(crate) const COPY_CHUNK: usize = (128 * KIB) as usize;

/// Number of files and total uncompressed bytes queued for restoration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestorePlan {
    pub files: u64,
    pub bytes: u64,
}

/// Restore every entry into `root`. Skips files that already match, which is
/// what makes repeated unpacking cheap.
pub fn extract_all(archive: &Path, root: &Path, skip_identical: bool) -> io::Result<u64> {
    extract_all_with_progress(
        archive,
        root,
        skip_identical,
        default_unpack_threads(),
        |_| {},
    )
    .map(|p| p.files)
}

/// Restore every entry into `root` in parallel, invoking `on_start(plan)` when at
/// least one file needs extraction.
pub fn extract_all_with_progress(
    archive: &Path,
    root: &Path,
    skip_identical: bool,
    threads: u32,
    on_start: impl FnOnce(RestorePlan),
) -> io::Result<RestorePlan> {
    let entries = read_index(archive)?;
    let mut todo: Vec<(Entry, PathBuf)> = Vec::new();
    for e in entries {
        // The index is data read from disk, so its paths are untrusted input:
        // an absolute path or a `..` component would write outside the target
        // tree. Refuse rather than sanitize, because a silently rewritten path
        // restores the wrong file and the caller cannot tell.
        let dest = safe_join(root, Path::new(&e.path))?;
        if e.is_dir() {
            restore_dir(root, &dest)?;
            continue;
        }
        if let Some(parent) = dest.parent() {
            ensure_inside(root, parent)?;
            fs::create_dir_all(parent)?;
        }
        if skip_identical && already_current(&dest, &e) {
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
    extract_batch(archive, &todo, threads)?;
    Ok(plan)
}

fn extract_batch(archive: &Path, todo: &[(Entry, PathBuf)], threads: u32) -> io::Result<u64> {
    let workers = (threads.clamp(1, MAX_UNPACK_THREADS) as usize).min(todo.len());
    if workers == 1 {
        let mut f = File::open(archive)?;
        for (e, dest) in todo {
            extract_from_handle(&mut f, e, dest)?;
        }
        return Ok(todo.len() as u64);
    }
    let next = AtomicUsize::new(0);
    let failure: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| extract_worker(archive, todo, &next, &failure));
        }
    });
    match failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
        Some(e) => Err(e),
        None => Ok(todo.len() as u64),
    }
}

fn extract_worker(
    archive: &Path,
    todo: &[(Entry, PathBuf)],
    next: &AtomicUsize,
    failure: &Mutex<Option<io::Error>>,
) {
    let record = |e: io::Error| {
        failure
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_or_insert(e);
    };
    let mut file = match File::open(archive) {
        Ok(f) => f,
        Err(e) => return record(e),
    };
    loop {
        if failure.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return;
        }
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some((entry, dest)) = todo.get(i) else {
            return;
        };
        if let Err(e) = extract_from_handle(&mut file, entry, dest) {
            return record(e);
        }
    }
}

/// Recreate one directory, refusing a parent that resolves outside the tree.
///
/// Directories get the same containment check as files: a live subdirectory
/// replaced by a symlink would otherwise send `create_dir_all` outside the tree
/// before any file is written.
pub(crate) fn restore_dir(root: &Path, dest: &Path) -> io::Result<()> {
    ensure_inside(root, dest.parent().unwrap_or(dest))?;
    fs::create_dir_all(dest)
}

/// Join an archive path onto `root`, rejecting absolute paths and `..`.
pub(crate) fn safe_join(root: &Path, rel: &Path) -> io::Result<PathBuf> {
    use std::path::Component;
    if rel.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("archive path is absolute: {}", rel.display()),
        ));
    }
    for c in rel.components() {
        if matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("archive path escapes the tree: {}", rel.display()),
            ));
        }
    }
    Ok(root.join(rel))
}

/// Canonicalize the longest existing prefix of `path` and re-append the rest.
///
/// A root that does not exist yet (fresh restore) must still be compared in
/// canonical form: on macOS `/var` is a symlink to `/private/var`, so a raw
/// root would never match the canonicalized ancestor and every restore into a
/// new directory under a temp dir was refused.
fn canonicalize_lenient(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut probe = path;
    loop {
        if let Ok(real) = probe.canonicalize() {
            return missing.iter().rev().fold(real, |acc, c| acc.join(c));
        }
        match (probe.parent(), probe.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name);
                probe = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Ensure `dir` resolves to somewhere under `root`. `dir` may not exist yet, so
/// walk up to the nearest existing ancestor and check that instead.
///
/// That ancestor may legitimately be `root` itself or one of its parents, which
/// is the normal case on a fresh restore: nothing under the tree exists yet, so
/// there is no symlink to be redirected by. Only an existing ancestor that is
/// *below* `root` and resolves outside it is an escape.
pub(crate) fn ensure_inside(root: &Path, dir: &Path) -> io::Result<()> {
    let root = canonicalize_lenient(root);
    let mut probe = dir;
    loop {
        match probe.canonicalize() {
            Ok(real) => {
                // `real.starts_with(root)`: inside the tree. `root.starts_with(real)`:
                // an ancestor of the tree, which contains it and cannot redirect it.
                return if real.starts_with(&root) || root.starts_with(&real) {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "refusing to write through {} outside the target tree",
                            probe.display()
                        ),
                    ))
                };
            }
            Err(_) => match probe.parent() {
                Some(p) => probe = p,
                None => return Ok(()),
            },
        }
    }
}

/// Decompress one file's frame straight to disk in fixed-size chunks, so peak
/// memory is a chunk buffer rather than the whole file.
pub fn extract_file(archive: &Path, entry: &Entry, dest: &Path) -> io::Result<()> {
    let mut f = File::open(archive)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    extract_from_handle(&mut f, entry, dest)
}

fn extract_from_handle(f: &mut File, entry: &Entry, dest: &Path) -> io::Result<()> {
    f.seek(SeekFrom::Start(entry.comp_off))?;
    let limited = (&mut *f).take(entry.comp_len);
    stream_decompress(limited, dest)?;
    restore_mtime(dest, entry)?;
    restore_mode(dest, entry.mode)
}

/// Decode a zstd stream straight onto disk, so peak memory is one chunk.
pub(crate) fn stream_decompress(src: impl Read, dest: &Path) -> io::Result<()> {
    let mut reader =
        zstd::stream::read::Decoder::new(src).map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = io::BufWriter::with_capacity(COPY_CHUNK, File::create(dest)?);
    io::copy(&mut reader, &mut out)?;
    out.flush()
}

#[cfg(unix)]
pub(crate) fn restore_mode(dest: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dest, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
pub(crate) fn restore_mode(_dest: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Put back the recorded mtime. Without this the fast path in `pack_dir` never
/// hits after an unpack, because every restored file looks freshly written.
pub(crate) fn restore_mtime(dest: &Path, entry: &Entry) -> io::Result<()> {
    if entry.mtime_sec <= 0 {
        return Ok(());
    }
    let t = UNIX_EPOCH + std::time::Duration::new(entry.mtime_sec as u64, entry.mtime_nsec);
    let f = File::options().write(true).open(dest)?;
    f.set_times(fs::FileTimes::new().set_modified(t))
}

/// A file on disk already matches the archive entry: fast-path on matching
/// `(len, mtime)`, falling back to a chunked streaming hash so RAM stays flat.
fn already_current(dest: &Path, e: &Entry) -> bool {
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
    format::hash_file64(dest, COPY_CHUNK).is_ok_and(|h| h == e.hash)
}
