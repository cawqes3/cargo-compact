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
        let dest = root.join(&e.path);
        if e.is_dir() {
            fs::create_dir_all(&dest)?;
            continue;
        }
        if skip_identical && already_current(&dest, e) {
            continue;
        }
        extract_file(archive, e, &dest)?;
        restored += 1;
    }
    Ok(restored)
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
