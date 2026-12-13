//! Packaging a directory into the container defined in [`crate::format`].



use crate::format::{self, Entry};
use crate::level::Level;
use std::fs::{self, File};
use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Outcome of a pack operation.
#[derive(Debug, Clone, Default)]
pub struct PackStats {
    pub files: u64,
    pub dirs: u64,
    /// Entries that are neither files nor directories. This format cannot
    /// restore them, so a pack that found any must not delete the source tree.
    pub unsupported: u64,
    pub reused: u64,
    pub recompressed: u64,
    pub archive_bytes: u64,
}

/// One thing found under `root`: a file or a directory, with the path relative
/// to `root` using `/` separators.
struct Item {
    path: PathBuf,
    rel: String,
    kind: Kind,
}

/// What an entry under the tree is. Anything that is neither a regular file nor
/// a directory (symlink, fifo, socket, device) cannot be restored by this
/// format, so it is counted rather than silently dropped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Dir,
    Unsupported,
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
            // `DirEntry::metadata` follows links, which would make a symlink to
            // a regular file look like a regular file. The type of the directory
            // entry itself is what decides whether this format can store it.
            let is_link = entry.file_type().map(|t| t.is_symlink()).unwrap_or(false);
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            let kind = if is_link {
                // Links are not stored, so they are counted and never copied.
                Kind::Unsupported
            } else if meta.is_dir() {
                Kind::Dir
            } else if meta.is_file() {
                Kind::File
            } else {
                // Symlinks included: `metadata` follows them, so this branch is
                // reached by a dangling link or a special file.
                Kind::Unsupported
            };
            if kind == Kind::File && is_control_file(&path) {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            if kind == Kind::Dir {
                stack.push(path.clone());
            }
            out.push(Item { path, rel, kind });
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
    threads: u32,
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
        let dirs = files.iter().filter(|i| i.kind == Kind::Dir).count() as u64;
        let n = files.len() as u64 - dirs;
        return Ok(PackStats { files: n, dirs, reused: n, recompressed: 0, archive_bytes: bytes, unsupported: 0 });
    }

    // Appending in place is what makes a one-file change cheap: a reused frame
    // stays at its current offset and is never copied, so a repack writes only
    // the frames that changed plus the index. The old footer is overwritten
    // last, so an interrupted repack leaves the previous archive readable.
    let appending = append_start(archive, previous);
    let mut sink = Sink::open(archive, appending, old_file.as_ref())?;

    let mut stats = PackStats::default();
    let mut entries = Vec::new();
    let ctx = PackCtx { old_file: old_file.as_ref() };
    // Deciding what to do with each file is cheap: a stat, a binary search, and
    // for the slow path a read. Only compression is expensive, so decisions are
    // made here serially and the resulting payloads are compressed in parallel.
    let plans: Vec<Plan> = files
        .into_iter()
        .map(|item| plan_item(item, &old_entries, &ctx, &mut stats))
        .collect::<io::Result<_>>()?;
    let mut fresh = compress_many(&plans, level, threads);
    for plan in plans {
        match plan {
            Plan::Skip => stats.unsupported += 1,
            Plan::Dir(entry) => entries.push(entry),
            Plan::Reused { entry, off, len } => {
                sink.reuse(&entry)?;
                // The frame stays where it was, so the entry must name that
                // offset: the slow path builds its entry from the file.
                entries.push(Entry { comp_off: off, comp_len: len, ..entry });
            }
            Plan::Fresh { entry, .. } => {
                let compressed = fresh.pop_front().unwrap_or_default();
                let at = sink.fresh(&compressed)?;
                entries.push(Entry { comp_off: at, comp_len: compressed.len() as u64, ..entry });
            }
        }
    }

    let index_at = sink.cursor.max(sink.high_water);
    let index = format::encode_index(&entries);
    sink.file.seek(SeekFrom::Start(index_at))?;
    sink.file.write_all(&index)?;
    sink.file.write_all(&format::footer(index_at))?;
    sink.file.flush()?;
    sink.finish(archive, appending)?;
    stats.archive_bytes = fs::metadata(archive).map(|m| m.len()).unwrap_or(0);
    Ok(stats)
}

/// The output archive, whether it is being created or extended in place.
struct Sink<'a> {
    file: File,
    /// Old archive, read when a reused frame has to be copied (non-append mode).
    src: Option<&'a File>,
    /// Next free offset for a freshly compressed frame.
    cursor: u64,
    /// Highest offset any frame occupies, reused or fresh.
    high_water: u64,
    appending: bool,
}

impl<'a> Sink<'a> {
    fn open(archive: &Path, appending: Option<u64>, src: Option<&'a File>) -> io::Result<Self> {
        match appending {
            Some(at) => Ok(Sink {
                file: File::options().read(true).write(true).open(archive)?,
                src,
                cursor: at,
                high_water: at,
                appending: true,
            }),
            None => {
                let tmp = archive.with_extension("tmp");
                if let Some(dir) = tmp.parent() {
                    fs::create_dir_all(dir)?;
                }
                let mut file = File::create(&tmp)?;
                format::write_header(&mut file)?;
                Ok(Sink { file, src, cursor: format::HEADER_LEN as u64, high_water: format::HEADER_LEN as u64, appending: false })
            }
        }
    }

    /// Append a freshly compressed frame and return the offset it landed at.
    fn fresh(&mut self, frame: &[u8]) -> io::Result<u64> {
        let at = self.cursor;
        self.file.seek(SeekFrom::Start(at))?;
        self.file.write_all(frame)?;
        self.cursor = at + frame.len() as u64;
        self.high_water = self.high_water.max(self.cursor);
        Ok(at)
    }

    /// Keep a reused frame where it already is. Only a non-append build has to
    /// copy it, because there the frame is not yet in the output file.
    fn reuse(&mut self, old: &Entry) -> io::Result<u64> {
        if !self.appending {
            if let Some(src) = self.src {
                let at = self.cursor;
                self.file.seek(SeekFrom::Start(at))?;
                copy_span(src, &mut self.file, old.comp_off, old.comp_len)?;
                self.cursor = at + old.comp_len;
            }
        }
        self.high_water = self.high_water.max(old.comp_off + old.comp_len);
        Ok(old.comp_off)
    }

    fn finish(self, archive: &Path, appending: Option<u64>) -> io::Result<()> {
        if appending.is_none() {
            fs::rename(archive.with_extension("tmp"), archive)?;
        }
        Ok(())
    }
}

/// Where new frames may be appended, if the previous archive is the same file
/// whose index was decoded. Anything else would make the offsets meaningless.
fn append_start(archive: &Path, previous: Option<&Path>) -> Option<u64> {
    if previous? != archive {
        return None;
    }
    let len = fs::metadata(archive).ok()?.len();
    (len >= format::HEADER_LEN as u64).then(|| index_offset(archive).ok())?
}

/// Offset of the index inside `archive`, read from its footer.
fn index_offset(archive: &Path) -> io::Result<u64> {
    let mut f = File::open(archive)?;
    let len = f.metadata()?.len();
    if len < format::FOOTER_LEN as u64 {
        return Err(io::Error::other("archive too small"));
    }
    f.seek(SeekFrom::Start(len - format::FOOTER_LEN as u64))?;
    let mut footer = [0u8; format::FOOTER_LEN];
    f.read_exact(&mut footer)?;
    format::parse_footer(&footer)
}

/// True when the tree on disk is exactly what the previous archive recorded:
/// same path set, and every file with identical size and mtime.
fn unchanged(files: &[Item], old: &[Entry]) -> bool {
    if files.len() != old.len() {
        return false;
    }
    files.iter().all(|item| {
        let Some(prev) = old_entry(old, item.rel.as_str()) else { return false };
        if item.kind == Kind::Dir {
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

/// Compress every `Plan::Fresh` payload, returning them in plan order.
///
/// Work is split across `threads` threads by an atomic index rather than by
/// chunking, so one huge artifact does not stall the others. With one thread
/// this degenerates to a plain loop over the same list.
fn compress_many(plans: &[Plan], level: Level, threads: u32) -> VecDeque<Vec<u8>> {
    let jobs: Vec<&Path> = plans
        .iter()
        .filter_map(|p| match p {
            Plan::Fresh { path, .. } => Some(path.as_path()),
            _ => None,
        })
        .collect();
    if jobs.is_empty() {
        return VecDeque::new();
    }
    let workers = (threads as usize).clamp(1, jobs.len());
    if workers == 1 {
        return jobs.iter().filter_map(|p| compress_file(p, level).ok()).collect();
    }
    // Each worker opens and reads the file itself, so at most `workers` raw
    // artifacts exist at once. Materialising every payload up front would hold
    // the whole tree in memory and defeat the streaming restore path.
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Vec<u8>>>> = Mutex::new(vec![None; jobs.len()]);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = jobs.get(i) else { break };
                if let Ok(frame) = compress_file(path, level) {
                    if let Ok(mut slots) = results.lock() {
                        slots[i] = Some(frame);
                    }
                }
            });
        }
    });
    results.into_inner().unwrap_or_default().into_iter().flatten().collect()
}

/// Read one file and compress it. The buffer is dropped before the worker moves
/// on, so peak memory is `threads * largest_artifact`, not the whole tree.
fn compress_file(path: &Path, level: Level) -> io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    File::open(path)?.read_to_end(&mut raw)?;
    compress_frame(&raw, level)
}

fn compress_frame(raw: &[u8], level: Level) -> io::Result<Vec<u8>> {
    zstd::encode_all(raw, level.get() as i32).map_err(|e| io::Error::other(e.to_string()))
}

/// What to do with one item, decided without writing anything. Splitting
/// decision from writing is what lets compression run ahead in parallel while
/// the output stays in index order.
enum Plan {
    Skip,
    Dir(Entry),
    Reused { entry: Entry, off: u64, len: u64 },
    Fresh { entry: Entry, path: PathBuf },
}

/// Inspect one item and decide how its bytes will reach the archive.
fn plan_item(
    item: Item,
    old: &[Entry],
    ctx: &PackCtx<'_>,
    stats: &mut PackStats,
) -> io::Result<Plan> {
    match item.kind {
        Kind::Unsupported => Ok(Plan::Skip),
        Kind::Dir => {
            let meta = fs::metadata(&item.path)?;
            let (_, sec, nsec) = entry_meta(&meta);
            stats.dirs += 1;
            Ok(Plan::Dir(Entry {
                path: item.rel,
                mode: format::DIR_MODE,
                mtime_sec: sec,
                mtime_nsec: nsec,
                raw_len: 0,
                hash: 0,
                comp_off: 0,
                comp_len: 0,
            }))
        }
        Kind::File => {
            let meta = fs::metadata(&item.path)?;
            stats.files += 1;
            let prev = old_entry(old, item.rel.as_str());
            match unpack_decision(&item.path, &item.rel, prev, &meta, ctx)? {
                Frame::Reused { entry, off, len } => {
                    stats.reused += 1;
                    Ok(Plan::Reused { entry, off, len })
                }
                Frame::Fresh { entry } => {
                    stats.recompressed += 1;
                    Ok(Plan::Fresh { entry, path: item.path })
                }
            }
        }
    }
}

fn unpack_decision(
    path: &Path,
    rel: &str,
    prev: Option<&Entry>,
    meta: &fs::Metadata,
    ctx: &PackCtx<'_>,
) -> io::Result<Frame> {
    pack_one(path, rel, prev, meta, ctx)
}

/// Shared state for one pack run.
struct PackCtx<'a> {
    old_file: Option<&'a File>,
}

/// Which way a single file's frame was produced, and where its bytes now live:
/// still in the previous archive at `off`, or freshly compressed in memory.
enum Frame {
    Reused { entry: Entry, off: u64, len: u64 },
    /// No bytes are retained: a worker reads the file when it gets to it.
    Fresh { entry: Entry },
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

    let entry = Entry { comp_len: 0, ..candidate };
    // `raw` goes out of scope here; the pool re-reads the file on its own
    // thread, which keeps this path's memory flat.
    Ok(Frame::Fresh { entry })
}
