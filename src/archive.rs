//! Packaging a directory into the container defined in [`crate::format`].



use crate::format::{self, Entry};
use crate::level::Level;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Outcome of a pack operation.
#[derive(Debug, Clone, Default)]
pub struct PackStats {
    pub files: u64,
    pub dirs: u64,
    pub reused: u64,
    pub recompressed: u64,
    pub archive_bytes: u64,
}

/// One thing found under `root`: a file or a directory, with the path relative
/// to `root` using `/` separators.
struct Item {
    path: PathBuf,
    rel: String,
    dir: bool,
}

/// Everything under `root` except the root itself and this tool's own control
/// files. Directories are included, because Cargo needs `build/*/out` to exist
/// even when it is empty and restoring the files alone would not recreate it.
fn walk(root: &Path) -> Vec<Item> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let is_dir = meta.is_dir();
            if !is_dir && !meta.is_file() {
                continue;
            }
            if !is_dir && is_control_file(&path) {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if is_dir {
                stack.push(path.clone());
            }
            out.push(Item { path, rel, dir: is_dir });
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
}

/// This tool's own bookkeeping inside `target/`. It changes on every run, so
/// archiving it would make every repack look dirty and defeat the no-change
/// fast path. The lock is always live by the time walking starts.
fn is_control_file(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == crate::LOCK_FILE || n == crate::STAMP_FILE)
}

fn entry_meta(meta: &fs::Metadata) -> (u32, i64, u32) {
    let mode = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode()
        }
        #[cfg(not(unix))]
        {
            0o644
        }
    };
    let (sec, nsec) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
        .unwrap_or((0, 0));
    (mode, sec, nsec)
}

/// Read the existing archive's index, if the file is a valid archive.
pub fn read_index(archive: &Path) -> io::Result<Vec<Entry>> {
    let mut f = File::open(archive)?;
    format::read_header(&mut f)?;
    let len = f.metadata()?.len();
    if len < (format::HEADER_LEN + format::FOOTER_LEN) as u64 {
        return Err(io::Error::other("archive too small"));
    }
    f.seek(SeekFrom::Start(len - format::FOOTER_LEN as u64))?;
    let mut footer = [0u8; format::FOOTER_LEN];
    f.read_exact(&mut footer)?;
    let index_off = format::parse_footer(&footer)?;
    f.seek(SeekFrom::Start(index_off))?;
    let index_len = (len - format::FOOTER_LEN as u64 - index_off) as usize;
    let mut buf = vec![0u8; index_len];
    f.read_exact(&mut buf)?;
    format::decode_index(&buf)
}

/// Compress `root` into `archive`. When `previous` is a readable archive,
/// unchanged files reuse their compressed bytes instead of being recompressed.
pub fn pack_dir(
    root: &Path,
    archive: &Path,
    level: Level,
    previous: Option<&Path>,
) -> io::Result<PackStats> {
    // Borrowed view: entries stay in the decoded vector, lookups are by &str.
    // No path is cloned, and the sort lets `binary_search_by` do the matching.
    let mut old_entries = previous.and_then(|p| read_index(p).ok()).unwrap_or_default();
    old_entries.sort_unstable_by(|a, b| a.path.as_str().cmp(b.path.as_str()));
    let old_file = previous.filter(|p| p.is_file()).and_then(|p| File::open(p).ok());

    let files = walk(root);
    // Nothing changed: every path is present with the same size and mtime. The
    // archive already is the answer, so skip rewriting it — a repack of an idle
    // tree costs one stat per file and no I/O beyond the metadata.
    if let (Some(prev), true) = (previous, unchanged(&files, &old_entries)) {
        let bytes = fs::metadata(prev).map(|m| m.len()).unwrap_or(0);
        let dirs = files.iter().filter(|i| i.dir).count() as u64;
        let n = files.len() as u64 - dirs;
        return Ok(PackStats { files: n, dirs, reused: n, recompressed: 0, archive_bytes: bytes });
    }

    let tmp = archive.with_extension("tmp");
    if let Some(dir) = tmp.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut out = File::create(&tmp)?;
    format::write_header(&mut out)?;

    let mut stats = PackStats::default();
    let mut entries = Vec::new();
    let mut body_off: u64 = format::HEADER_LEN as u64;

    let ctx = PackCtx { level, old_file: old_file.as_ref() };
    let mut runs = Runs { src: old_file.as_ref(), pending: None };
    for item in files {
        stats.dirs += u64::from(item.dir);
        let entry = write_item(item, &old_entries, &ctx, &mut runs, &mut out, &mut stats)?;
        let len = entry.comp_len;
        entries.push(Entry { comp_off: body_off, ..entry });
        body_off += len;
    }
    runs.drain(&mut out)?;

    let index = format::encode_index(&entries);
    out.write_all(&index)?;
    out.write_all(&format::footer(body_off))?;
    out.flush()?;
    fs::rename(&tmp, archive)?;
    stats.archive_bytes = fs::metadata(archive).map(|m| m.len()).unwrap_or(0);
    Ok(stats)
}

/// Coalesces runs of reused frames. Neighbouring frames sit back to back in both
/// archives, so a whole run is one positional read and one write instead of a
/// pair per file; a run breaks only where a recompressed file splits it.
struct Runs<'a> {
    src: Option<&'a File>,
    pending: Option<(u64, u64)>,
}

impl Runs<'_> {
    fn push(&mut self, off: u64, len: u64, out: &mut File) -> io::Result<()> {
        match self.pending {
            Some((o, l)) if o + l == off => self.pending = Some((o, l + len)),
            _ => {
                self.drain(out)?;
                self.pending = Some((off, len));
            }
        }
        Ok(())
    }

    fn fresh(&mut self, frame: &[u8], out: &mut File) -> io::Result<()> {
        self.drain(out)?;
        out.write_all(frame)
    }

    fn drain(&mut self, out: &mut File) -> io::Result<()> {
        if let (Some((off, len)), Some(src)) = (self.pending.take(), self.src) {
            copy_span(src, out, off, len)?;
        }
        Ok(())
    }
}

/// True when the tree on disk is exactly what the previous archive recorded:
/// same path set, and every file with identical size and mtime.
fn unchanged(files: &[Item], old: &[Entry]) -> bool {
    if files.len() != old.len() {
        return false;
    }
    files.iter().all(|item| {
        let Some(prev) = old_entry(old, item.rel.as_str()) else { return false };
        if item.dir {
            return prev.is_dir();
        }
        if prev.is_dir() {
            return false;
        }
        let Ok(meta) = fs::metadata(&item.path) else { return false };
        let (_, sec, nsec) = entry_meta(&meta);
        prev.raw_len == meta.len() && prev.mtime_sec == sec && prev.mtime_nsec == nsec
    })
}

/// Look up a previous entry by its archive path. The slice is pre-sorted.
fn old_entry<'a>(old: &'a [Entry], path: &str) -> Option<&'a Entry> {
    old.binary_search_by(|e| e.path.as_str().cmp(path))
        .ok()
        .map(|i| &old[i])
}

fn compress_frame(raw: &[u8], level: Level) -> io::Result<Vec<u8>> {
    zstd::encode_all(raw, level.get() as i32).map_err(|e| io::Error::other(e.to_string()))
}

/// Emit one walked item into the body, updating the run accumulator, and return
/// the index entry describing it. A directory contributes no bytes.
fn write_item(
    item: Item,
    old: &[Entry],
    ctx: &PackCtx<'_>,
    runs: &mut Runs<'_>,
    out: &mut File,
    stats: &mut PackStats,
) -> io::Result<Entry> {
    if item.dir {
        let (_, sec, nsec) = entry_meta(&fs::metadata(&item.path)?);
        return Ok(Entry {
            path: item.rel,
            mode: format::DIR_MODE,
            mtime_sec: sec,
            mtime_nsec: nsec,
            raw_len: 0,
            hash: 0,
            comp_off: 0,
            comp_len: 0,
        });
    }
    let meta = fs::metadata(&item.path)?;
    stats.files += 1;
    let prev = old_entry(old, item.rel.as_str());
    match pack_one(&item.path, &item.rel, prev, &meta, ctx)? {
        Frame::Reused { entry, off, len } => {
            stats.reused += 1;
            runs.push(off, len, out)?;
            Ok(entry)
        }
        Frame::Fresh { entry, compressed } => {
            stats.recompressed += 1;
            runs.fresh(&compressed, out)?;
            Ok(entry)
        }
    }
}

/// Shared state for one pack run.
struct PackCtx<'a> {
    level: Level,
    old_file: Option<&'a File>,
}

/// Which way a single file's frame was produced, and where its bytes now live:
/// still in the previous archive at `off`, or freshly compressed in memory.
enum Frame {
    Reused { entry: Entry, off: u64, len: u64 },
    Fresh { entry: Entry, compressed: Vec<u8> },
}

/// Largest single read into memory when copying a run of frames.
const RUN_CHUNK: u64 = 8 * 1024 * 1024;

/// Copy `len` bytes starting at `off` in `src` into `out`, positionally.
fn copy_span(src: &File, out: &mut File, off: u64, len: u64) -> io::Result<u64> {
    let mut buf = vec![0u8; len.min(RUN_CHUNK) as usize];
    let mut filled = 0u64;
    while filled < len {
        let want = (len - filled).min(buf.len() as u64) as usize;
        match read_at(src, &mut buf[..want], off + filled) {
            Ok(0) => return Err(io::Error::other("archive ended inside a frame")),
            Ok(n) => {
                out.write_all(&buf[..n])?;
                filled += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(len)
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    f.read_at(buf, off)
}

#[cfg(not(unix))]
fn read_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = f;
    f.seek(SeekFrom::Start(off))?;
    f.read(buf)
}

/// Produce the frame for one file: reuse when provably unchanged, else compress.
fn pack_one(
    path: &Path,
    rel: &str,
    prev: Option<&Entry>,
    meta: &fs::Metadata,
    ctx: &PackCtx<'_>,
) -> io::Result<Frame> {
    let (mode, sec, nsec) = entry_meta(meta);

    // Fast path: identical size and mtime means the file was not touched, so
    // its frame is reused without reading a byte. This is what makes a repack
    // cost time proportional to changes rather than to tree size.
    let untouched = prev.filter(|old| {
        old.raw_len == meta.len() && old.mtime_sec == sec && old.mtime_nsec == nsec
    });
    if let (Some(old), Some(_src)) = (untouched, ctx.old_file) {
        let frame = Frame::Reused { entry: old.clone(), off: old.comp_off, len: old.comp_len };
        return Ok(frame);
    }

    let mut raw = Vec::new();
    File::open(path)?.read_to_end(&mut raw)?;
    let candidate = Entry {
        path: rel.to_string(),
        mode,
        mtime_sec: sec,
        mtime_nsec: nsec,
        raw_len: raw.len() as u64,
        hash: format::fnv1a(&raw),
        comp_off: 0,
        comp_len: 0,
    };

    // Slow path: mtime or size moved, so confirm by content hash first. A
    // touched-but-identical file still reuses its frame — and the entry must
    // carry the frame's real length, or every later offset in the index drifts.
    if let (Some(old), Some(_src)) = (prev, ctx.old_file) {
        if old.same_content(&candidate) {
            let off = old.comp_off;
            let len = old.comp_len;
            let entry = Entry { comp_len: len, ..candidate };
            return Ok(Frame::Reused { entry, off, len });
        }
    }

    let compressed = compress_frame(&raw, ctx.level)?;
    let entry = Entry { comp_len: compressed.len() as u64, ..candidate };
    Ok(Frame::Fresh { entry, compressed })
}
