//! Restoring a tree from the container built by [`crate::archive`].

use crate::archive::read_index;
use crate::format::{self, Entry};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::UNIX_EPOCH;

/// Unit for buffer sizing; see [`crate::archive`].
const KIB: u64 = 1024;
/// Buffer for streaming decompression.
const COPY_CHUNK: usize = (128 * KIB) as usize;

/// Restore every entry into `root`. Skips files that already match, which is
/// what makes repeated unpacking cheap.
pub fn extract_all(archive: &Path, root: &Path, skip_identical: bool) -> io::Result<u64> {
    let entries = read_index(archive)?;
    let mut restored = 0;
    for e in &entries {
        // The index is data read from disk, so its paths are untrusted input:
        // an absolute path or a `..` component would write outside the target
        // tree. Refuse rather than sanitize, because a silently rewritten path
        // restores the wrong file and the caller cannot tell.
        let dest = safe_join(root, Path::new(&e.path))?;
        if e.is_dir() {
            restore_dir(root, &dest)?;
            continue;
        }
        if skip_identical && already_current(&dest, e) {
            continue;
        }
        restore_file(archive, root, e, &dest)?;
        restored += 1;
    }
    Ok(restored)
}

/// Recreate one directory, refusing a parent that resolves outside the tree.
///
/// Directories get the same containment check as files: a live subdirectory
/// replaced by a symlink would otherwise send `create_dir_all` outside the tree
/// before any file is written.
fn restore_dir(root: &Path, dest: &Path) -> io::Result<()> {
    ensure_inside(root, dest.parent().unwrap_or(dest))?;
    fs::create_dir_all(dest)
}

/// Write one file, checking the resolved parent first.
///
/// A symlinked parent can redirect the write even with a clean relative path,
/// so the resolved parent has to stay inside the tree.
fn restore_file(archive: &Path, root: &Path, e: &Entry, dest: &Path) -> io::Result<()> {
    if let Some(parent) = dest.parent() {
        ensure_inside(root, parent)?;
    }
    extract_file(archive, e, dest)
}

/// Join an archive path onto `root`, rejecting absolute paths and `..`.
fn safe_join(root: &Path, rel: &Path) -> io::Result<std::path::PathBuf> {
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

/// Ensure `dir` resolves to somewhere under `root`. `dir` may not exist yet, so
/// walk up to the nearest existing ancestor and check that instead.
///
/// That ancestor may legitimately be `root` itself or one of its parents, which
/// is the normal case on a fresh restore: nothing under the tree exists yet, so
/// there is no symlink to be redirected by. Only an existing ancestor that is
/// *below* `root` and resolves outside it is an escape.
fn ensure_inside(root: &Path, dir: &Path) -> io::Result<()> {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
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
    f.seek(SeekFrom::Start(entry.comp_off))?;
    let limited = f.take(entry.comp_len);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    stream_decompress(limited, dest)?;
    restore_mtime(dest, entry)?;
    restore_mode(dest, entry.mode)
}

/// Decode a zstd stream straight onto disk, so peak memory is one chunk.
fn stream_decompress(src: impl Read, dest: &Path) -> io::Result<()> {
    let mut reader =
        zstd::stream::read::Decoder::new(src).map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = io::BufWriter::with_capacity(COPY_CHUNK, File::create(dest)?);
    io::copy(&mut reader, &mut out)?;
    out.flush()
}

#[cfg(unix)]
fn restore_mode(dest: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dest, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restore_mode(_dest: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Put back the recorded mtime. Without this the fast path in `pack_dir` never
/// hits after an unpack, because every restored file looks freshly written.
fn restore_mtime(dest: &Path, entry: &Entry) -> io::Result<()> {
    if entry.mtime_sec <= 0 {
        return Ok(());
    }
    let t = UNIX_EPOCH + std::time::Duration::new(entry.mtime_sec as u64, entry.mtime_nsec);
    let f = File::options().write(true).open(dest)?;
    f.set_times(fs::FileTimes::new().set_modified(t))
}

/// A file on disk already matches the archive entry: same size and same
/// content hash. Reading beats decompressing, so this is still the cheap path.
fn already_current(dest: &Path, e: &Entry) -> bool {
    let Ok(meta) = fs::metadata(dest) else {
        return false;
    };
    if meta.len() != e.raw_len {
        return false;
    }
    let Ok(mut f) = File::open(dest) else {
        return false;
    };
    let mut buf = Vec::with_capacity(e.raw_len as usize);
    if f.read_to_end(&mut buf).is_err() {
        return false;
    }
    format::hash64(&buf) == e.hash
}
