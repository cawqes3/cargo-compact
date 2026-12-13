//! Packaging a directory into the container defined in [`crate::format`].

use crate::format::{self, Entry};
use crate::level::Level;
use crate::paths::MAX_PACK_THREADS;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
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
    walk_checked(root).0
}

/// Same as [`walk`], but also reports whether the scan was exhaustive.
///
/// A directory that cannot be read, or an entry whose metadata cannot be
/// fetched, is skipped silently. That is fine for packing — the files simply
/// are not archived — but it is not fine for proving coverage: a tree with an
/// unreadable subdirectory would look "fully archived" and could then be
/// deleted with files still inside it.
fn walk_checked(root: &Path) -> (Vec<Item>, bool) {
    let mut out = Vec::new();
    let mut covered = true;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => {
                covered = false;
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // `DirEntry::metadata` follows links, which would make a symlink to
            // a regular file look like a regular file. The type of the directory
            // entry itself is what decides whether this format can store it.
            let is_link = entry.file_type().map(|t| t.is_symlink()).unwrap_or(false);
            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => {
                    covered = false;
                    continue;
                }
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
    (out, covered)
}

/// This tool's own bookkeeping inside `target/`. It changes on every run, so
/// archiving it would make every repack look dirty and defeat the no-change
/// fast path. The lock is always live by the time walking starts.
fn is_control_file(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n == crate::LOCK_FILE || n == crate::STAMP_FILE)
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
            // Windows has no permission bits to record; this is the conventional
            // default for a regular file, kept so the archive format is uniform.
            DEFAULT_FILE_MODE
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
    if index_off < format::HEADER_LEN as u64 || index_off > len - format::FOOTER_LEN as u64 {
        return Err(io::Error::other(
            "archive footer names an index outside the file",
        ));
    }
    f.seek(SeekFrom::Start(index_off))?;
    let index_len = (len - format::FOOTER_LEN as u64 - index_off) as usize;
    let mut buf = vec![0u8; index_len];
    f.read_exact(&mut buf)?;
    format::decode_index(&buf)
}

/// Decode every file frame in `archive` and check it against the index.
///
/// A readable index with in-bounds spans only proves the archive is
/// self-consistent, not that the bytes decode: a frame damaged without changing
/// its length passes every cheaper check. `pack --swap` deletes the only other
/// copy of these files, so the caller decodes them first. Frames are
/// independent, so the work is split across `threads`; each worker opens its own
/// handle and holds one chunk at a time, so peak memory stays flat.
pub fn verify_archive(archive: &Path, threads: u32) -> io::Result<()> {
    let files: Vec<Entry> = read_index(archive)?
        .into_iter()
        .filter(|e| !e.is_dir())
        .collect();
    if files.is_empty() {
        return Ok(());
    }
    let n = files.len();
    let workers = (threads.clamp(1, MAX_PACK_THREADS) as usize).min(n);
    let next = AtomicUsize::new(0);
    let failure: Mutex<Option<io::Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| verify_worker(archive, &files, &next, &failure));
        }
    });
    match failure.into_inner().unwrap_or_else(|p| p.into_inner()) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Decode frames from `files` until the list is exhausted or one fails.
///
/// Each worker keeps its own handle and one chunk buffer, so the work spreads
/// across threads without memory growing with the thread count.
fn verify_worker(
    archive: &Path,
    files: &[Entry],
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
    let mut buf = vec![0u8; STREAM_CHUNK];
    loop {
        // One failure is enough to reject the archive; the rest stop early.
        if failure.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return;
        }
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= files.len() {
            return;
        }
        if let Err(e) = verify_one(&mut file, &files[i], &mut buf) {
            return record(e);
        }
    }
}

/// Decode a single frame and check its length and content hash.
fn verify_one(file: &mut File, entry: &Entry, buf: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(entry.comp_off))?;
    let mut decoder = zstd::stream::read::Decoder::new(file.take(entry.comp_len))
        .map_err(|e| io::Error::other(format!("{} cannot be decoded: {e}", entry.path)))?;
    let mut hash = format::Hash64::new();
    let mut total = 0u64;
    loop {
        let n = decoder
            .read(buf)
            .map_err(|e| io::Error::other(format!("{} cannot be decoded: {e}", entry.path)))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        total += n as u64;
    }
    if total != entry.raw_len || hash.finish() != entry.hash {
        return Err(io::Error::other(format!(
            "frame for {} does not match its index entry",
            entry.path
        )));
    }
    Ok(())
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
    // One validated read of the previous archive decides everything that
    // follows: which frames are reusable, where new frames may be appended, and
    // whether appending is safe at all. Deciding append eligibility from the
    // footer alone would accept an archive whose header or index is unreadable
    // and then keep that broken header, so a repack could report success while
    // `unpack` still rejects the result.
    let (mut old_entries, old_file) = load_previous(previous);
    old_entries.sort_unstable_by(|a, b| a.path.as_str().cmp(b.path.as_str()));

    let files = walk(root);
    // Nothing changed: every path is present with the same size and mtime. The
    // archive already is the answer, so skip rewriting it — a repack of an idle
    // tree costs one stat per file and no I/O beyond the metadata.
    if let (Some(prev), true) = (previous, unchanged(&files, &old_entries)) {
        let bytes = fs::metadata(prev).map(|m| m.len()).unwrap_or(0);
        let dirs = files.iter().filter(|i| i.kind == Kind::Dir).count() as u64;
        let n = files.len() as u64 - dirs;
        return Ok(PackStats {
            files: n,
            dirs,
            reused: n,
            recompressed: 0,
            archive_bytes: bytes,
            unsupported: 0,
        });
    }

    // Appending in place is what makes a one-file change cheap: a reused frame
    // stays at its current offset and is never copied, so a repack writes only
    // the frames that changed plus the index.
    //
    // Appending never reclaims superseded frames, so a tree that is rebuilt
    // repeatedly grows the archive without bound — six rebuilds of one 4 MB
    // artifact produced a 24 MB archive. When dead bytes dominate, fall back to
    // a full rebuild, which copies only the live frames into a fresh file.
    let mut appending = if old_file.is_some() {
        append_start(archive, previous)
    } else {
        None
    };
    if let Some(at) = appending {
        let dead = dead_bytes(archive, &old_entries);
        // Rebuild once an eighth of the body is unreachable. At a quarter, a
        // tree rebuilt repeatedly grew 33 -> 43 -> 50 -> 60 MB in four cycles,
        // because each cycle appended fresh frames for the changed files while
        // the threshold left the superseded ones in place. Rebuilding costs one
        // pass over the live frames; leaving 25% garbage costs every store.
        if dead * 8 > at {
            appending = None;
        }
    }
    let mut sink = Sink::open(archive, appending, old_file.as_ref())?;

    let mut stats = PackStats::default();
    let mut entries = Vec::new();
    let ctx = PackCtx {
        old_file: old_file.as_ref(),
    };
    // Deciding what to do with each file is cheap: a stat, a binary search, and
    // for the slow path a read. Only compression is expensive, so decisions are
    // made here serially and the resulting payloads are compressed in parallel.
    let decisions: Vec<Plan> = files
        .into_iter()
        .map(|item| plan_item(item, &old_entries, &ctx, &mut stats))
        .collect::<io::Result<_>>()?;
    // Frames are written batch by batch instead of all at the end. Holding every
    // compressed payload would make peak memory scale with the tree, which is
    // exactly the cost this tool is supposed to remove.
    let sizes = batch_sizes(&decisions);
    let mut decisions = decisions.into_iter();
    for n in sizes {
        let batch: Vec<Plan> = decisions.by_ref().take(n).collect();
        let mut frames = compress_many(&batch, level, threads)?;
        for plan in batch {
            match plan {
                Plan::Skip => stats.unsupported += 1,
                Plan::Dir(entry) => entries.push(entry),
                Plan::Reused { entry, off, len } => {
                    // The slow path builds `entry` from the file, so it has no
                    // frame offset of its own; `off`/`len` are the source span.
                    // Handing the sink the bare entry would point it at offset
                    // zero. In append mode the frame never moves, so `at ==
                    // off`; a rebuild copies it, and the copy is what the index
                    // must name.
                    let source = Entry {
                        comp_off: off,
                        comp_len: len,
                        ..entry
                    };
                    let at = sink.reuse(&source)?;
                    entries.push(Entry {
                        comp_off: at,
                        ..source
                    });
                }
                Plan::Fresh { entry, .. } => {
                    let outcome = frames.pop_front().ok_or_else(|| {
                        io::Error::other(format!("no compressed frame produced for {}", entry.path))
                    })?;
                    match outcome {
                        // The worker read the file and found the bytes
                        // unchanged, so the old frame is kept — the same
                        // decision planning used to make, minus the extra read.
                        Outcome::Reuse(old) => {
                            stats.reused += 1;
                            stats.recompressed = stats.recompressed.saturating_sub(1);
                            // Identity comes from the frame being kept, not from
                            // the plan: the plan only saw the metadata and left
                            // `hash` unset, and its `raw_len` is the length before
                            // the worker read the file. Taking it from `old` keeps
                            // the index describing the bytes that are actually
                            // stored.
                            let source = Entry {
                                path: entry.path,
                                mode: entry.mode,
                                mtime_sec: entry.mtime_sec,
                                mtime_nsec: entry.mtime_nsec,
                                ..old
                            };
                            let at = sink.reuse(&source)?;
                            entries.push(Entry {
                                comp_off: at,
                                ..source
                            });
                        }
                        Outcome::Fresh(payload) => {
                            // A large file's frame is on a spool file, not in
                            // memory. Copy it in and drop the spool immediately
                            // so a failure later cannot leak it.
                            let (at, comp_len) = match payload.streamed {
                                Some(s) => {
                                    let at = sink.fresh_from(&s.spool, s.comp_len)?;
                                    // Best-effort: the spool is a scratch copy and
                                    // a leftover is reported, never fatal.
                                    if let Err(e) = std::fs::remove_file(&s.spool) {
                                        eprintln!(
                                            "cargo-compact: could not remove spool {}: {e}",
                                            s.spool.display()
                                        );
                                    }
                                    (at, s.comp_len)
                                }
                                None => (sink.fresh(&payload.frame)?, payload.frame.len() as u64),
                            };
                            // Length and hash come from the same bytes as the
                            // frame, so a file rewritten mid-pack cannot leave
                            // a stale identity.
                            entries.push(Entry {
                                raw_len: payload.raw_len,
                                hash: payload.hash,
                                comp_off: at,
                                comp_len,
                                ..entry
                            });
                        }
                    }
                }
            }
        }
    }

    let index_at = sink.cursor.max(sink.high_water);
    let index = format::encode_index(&entries);
    sink.file.seek(SeekFrom::Start(index_at))?;
    sink.file.write_all(&index)?;
    sink.file.write_all(&format::footer(index_at))?;
    // Truncate before the swap: the reader finds the index by seeking from the
    // physical end, so a stale tail would hide the footer just written.
    let end = index_at + index.len() as u64 + format::FOOTER_LEN as u64;
    sink.commit_end(end)?;
    // Make the bytes durable before the caller is allowed to delete the tree.
    // `flush` on a raw `File` does nothing; only `sync_all` forces the data out.
    // Without this, a power loss between the rename and the writeback leaves an
    // archive that was reported as written but does not exist on disk.
    sink.file.sync_all()?;
    // Only now does the archive stop pointing at the old index. Up to this
    // exact point, an interrupted run leaves the previous archive readable.
    sink.finish(archive, appending)?;
    if appending.is_none() {
        // A rename is only durable once the directory entry itself is synced.
        // A parent that cannot be opened is a real failure: the caller is about
        // to delete the only other copy, so it must know the archive is not
        // provably on disk. (A directory with mode 0300 lets the rename succeed
        // but denies the open.)
        if let Some(parent) = archive.parent() {
            let dir = File::open(parent).map_err(|e| {
                io::Error::other(format!(
                    "cannot open {} to sync it ({e}); archive may not be durable",
                    parent.display()
                ))
            })?;
            dir.sync_all()?;
        }
    }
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
    /// Staging file, present only when building from scratch. Dropped on error
    /// so a failed pack cannot strand a full-size archive next to the target.
    tmp: Option<PathBuf>,
    /// In append mode: the previous index and footer, plus where they start.
    /// Fresh frames are written over that region, so a pack that dies midway
    /// would leave the old archive pointing at bytes that no longer exist.
    /// Keeping the tail in memory and putting it back on the way out keeps the
    /// previous archive readable after any failure that is not a crash.
    tail: Option<(u64, Vec<u8>)>,
}

impl Drop for Sink<'_> {
    fn drop(&mut self) {
        // An append that did not reach `finish` has already written fresh frames
        // over the region the old footer points at. Put the old index and footer
        // back so the previous archive is readable again; the bytes are stale
        // but self-consistent, which is the whole guarantee.
        if let Some((at, tail)) = self.tail.take()
            && self
                .file
                .seek(SeekFrom::Start(at))
                .and_then(|_| self.file.write_all(&tail))
                .is_ok()
        {
            // Restoring the old tail is best-effort by construction: this runs
            // while unwinding or erroring, and there is no caller left to
            // report to. A failure here leaves the archive as broken as it
            // already was.
            if let Err(e) = self
                .file
                .set_len(at + tail.len() as u64)
                .and_then(|()| self.file.sync_all())
            {
                eprintln!("cargo-compact: could not restore the previous index: {e}");
            }
        }
        // Only the staged build has a temp file, and only a successful
        // `finish` clears it. Anything else — a read error, a full disk, a
        // panic — leaves it for us to remove. A tool that exists to reclaim
        // disk must not leak its own leftovers.
        if let Some(tmp) = self.tmp.take() {
            match fs::remove_file(&tmp) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("cargo-compact: could not remove {}: {e}", tmp.display()),
            }
        }
    }
}

impl<'a> Sink<'a> {
    fn open(archive: &Path, appending: Option<u64>, src: Option<&'a File>) -> io::Result<Self> {
        match appending {
            Some(at) => {
                let mut file = File::options().read(true).write(true).open(archive)?;
                // Everything from the old index to EOF, held so a failed append
                // can be undone. It is the index and the footer only — the
                // frames themselves are never overwritten in append mode.
                let mut tail = Vec::new();
                file.seek(SeekFrom::Start(at))?;
                file.read_to_end(&mut tail)?;
                Ok(Sink {
                    file,
                    src,
                    cursor: at,
                    high_water: at,
                    appending: true,
                    tmp: None,
                    tail: Some((at, tail)),
                })
            }
            None => {
                let tmp = archive.with_extension("tmp");
                if let Some(dir) = tmp.parent() {
                    fs::create_dir_all(dir)?;
                }
                let mut file = File::create(&tmp)?;
                format::write_header(&mut file)?;
                Ok(Sink {
                    file,
                    src,
                    cursor: format::HEADER_LEN as u64,
                    high_water: format::HEADER_LEN as u64,
                    appending: false,
                    tmp: Some(tmp),
                    tail: None,
                })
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

    /// Append a frame that was compressed straight to a spool file, copying it
    /// in chunks so the compressed bytes are never resident.
    fn fresh_from(&mut self, spool: &Path, expected: u64) -> io::Result<u64> {
        let at = self.cursor;
        self.file.seek(SeekFrom::Start(at))?;
        let mut src = io::BufReader::with_capacity(STREAM_CHUNK, File::open(spool)?);
        let copied = io::copy(&mut src, &mut self.file)?;
        // The length recorded in the index must describe what was written, not
        // what the spool claimed, or the frame span points past its end.
        if copied != expected {
            return Err(io::Error::other(format!(
                "spooled frame for {} is {copied} bytes, expected {expected}",
                spool.display()
            )));
        }
        self.cursor = at + copied;
        self.high_water = self.high_water.max(self.cursor);
        Ok(at)
    }

    /// Keep a reused frame where it already is, and return the offset it now
    /// occupies in the output. Only a non-append build has to copy it, because
    /// there the frame is not yet in the output file. In that case the frame
    /// moves, so the caller must index the copy, not the original.
    fn reuse(&mut self, old: &Entry) -> io::Result<u64> {
        if !self.appending {
            let at = self.cursor;
            if let Some(src) = self.src {
                self.file.seek(SeekFrom::Start(at))?;
                copy_span(src, &mut self.file, old.comp_off, old.comp_len)?;
            } else {
                // Nothing to copy from: a rebuild without the previous bytes
                // cannot reuse the frame, and indexing it would point at
                // garbage. Fail instead of writing an unreadable archive.
                return Err(io::Error::other(format!(
                    "cannot reuse {} without the previous archive open",
                    old.path
                )));
            }
            self.cursor = at + old.comp_len;
            self.high_water = self.high_water.max(self.cursor);
            return Ok(at);
        }
        self.high_water = self.high_water.max(old.comp_off + old.comp_len);
        Ok(old.comp_off)
    }

    /// Make the committed file end exactly at the new footer.
    ///
    /// The reader locates the index by seeking from the physical end of the
    /// file, so a repack that removes entries would otherwise leave the old
    /// footer past the new one and every later read would find stale offsets.
    fn commit_end(&mut self, end: u64) -> io::Result<()> {
        self.file.set_len(end)?;
        Ok(())
    }

    fn finish(mut self, archive: &Path, appending: Option<u64>) -> io::Result<()> {
        // The new index is durable from here on; the old tail must not be put
        // back by the Drop guard.
        self.tail = None;
        if appending.is_none() {
            // Take the path out of `tmp` first: once the rename succeeds the
            // staged file is the archive, and the Drop guard must not unlink
            // it. If the rename fails, the guard still cleans up.
            let tmp = self
                .tmp
                .take()
                .unwrap_or_else(|| archive.with_extension("tmp"));
            fs::rename(&tmp, archive)?;
        }
        Ok(())
    }
}

/// Where new frames may be appended, if the previous archive is the same file
/// whose index was decoded. Anything else would make the offsets meaningless.
/// Read the previous archive, if there is one and it is intact.
///
/// One validated read decides everything that follows: which frames are
/// reusable, where new frames may be appended, and whether appending is safe at
/// all. Deciding append eligibility from the footer alone would accept an
/// archive whose header or index is unreadable and then keep that broken
/// header, so a repack could report success while `unpack` still rejects it.
fn load_previous(previous: Option<&Path>) -> (Vec<Entry>, Option<File>) {
    let Some(prev) = previous else {
        return (Vec::new(), None);
    };
    match (read_index(prev), File::open(prev)) {
        (Ok(entries), Ok(file)) => (entries, Some(file)),
        _ => (Vec::new(), None),
    }
}

fn append_start(archive: &Path, previous: Option<&Path>) -> Option<u64> {
    if previous? != archive {
        return None;
    }
    let len = fs::metadata(archive).ok()?.len();
    (len >= format::HEADER_LEN as u64).then(|| index_offset(archive).ok())?
}

/// Bytes of the archive body that no live entry points at plus the gap between
/// the end of the live frames and the index. Appending leaves old frames
/// behind, so this is what a compaction would reclaim.
fn dead_bytes(archive: &Path, old: &[Entry]) -> u64 {
    let Ok(at) = index_offset(archive) else {
        return 0;
    };
    let live: u64 = old.iter().map(|e| e.comp_len).sum();
    at.saturating_sub(live)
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

/// Re-walk `root` and report any file that appeared or changed since the
/// archive was written.
///
/// This is the guard against deleting a tree that a concurrent `cargo build`
/// was still writing into. The pack lock is advisory and cargo never takes it,
/// so a build can create `incremental/` entries between the walk inside
/// `pack_dir` and the `remove_dir_all` in `packer`. Anything found here was not
/// archived and must not be destroyed.
pub fn drift_after_pack(root: &Path, archive: &Path) -> io::Result<Vec<String>> {
    let entries = read_index(archive)?;
    let mut known: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    known.sort_unstable();
    let mut out = Vec::new();
    let (found, covered) = walk_checked(root);
    // An incomplete scan cannot prove that everything under `root` is in the
    // archive. Report the root itself so the caller keeps the tree rather than
    // deleting files it never saw.
    if !covered {
        out.push(".".to_string());
    }
    for item in found {
        let Ok(idx) = known.binary_search(&item.rel.as_str()) else {
            out.push(item.rel);
            continue;
        };
        let prev = &entries[idx];
        // Same path is not the same thing. A regular file replaced by a symlink
        // still has that path in the index, but unpack cannot recreate the link,
        // and the first walk saw a file so it never counted as unsupported.
        match item.kind {
            Kind::Unsupported => {
                out.push(item.rel);
                continue;
            }
            Kind::Dir if !prev.is_dir() => {
                out.push(item.rel);
                continue;
            }
            Kind::File if prev.is_dir() => {
                out.push(item.rel);
                continue;
            }
            _ => {}
        }
        if item.kind != Kind::File {
            continue;
        }
        let Ok(meta) = fs::metadata(&item.path) else {
            out.push(item.rel);
            continue;
        };
        let (_, sec, nsec) = entry_meta(&meta);
        if prev.raw_len != meta.len() || prev.mtime_sec != sec || prev.mtime_nsec != nsec {
            out.push(item.rel);
        }
    }
    Ok(out)
}

/// True when the tree on disk is exactly what the previous archive recorded:
/// same path set, and every file with identical size and mtime.
fn unchanged(files: &[Item], old: &[Entry]) -> bool {
    if files.len() != old.len() {
        return false;
    }
    files.iter().all(|item| match item.kind {
        // The archive cannot restore this, so the tree is not already archived
        // no matter what the metadata says. Treating it as a regular file would
        // let a symlink pass on the size and mtime of its target.
        Kind::Unsupported => false,
        Kind::Dir => old_entry(old, item.rel.as_str()).is_some_and(|prev| prev.is_dir()),
        Kind::File => {
            let Some(prev) = old_entry(old, item.rel.as_str()) else {
                return false;
            };
            if prev.is_dir() {
                return false;
            }
            let Ok(meta) = fs::metadata(&item.path) else {
                return false;
            };
            let (_, sec, nsec) = entry_meta(&meta);
            prev.raw_len == meta.len() && prev.mtime_sec == sec && prev.mtime_nsec == nsec
        }
    })
}

/// Look up a previous entry by its archive path. The slice is pre-sorted.
fn old_entry<'a>(old: &'a [Entry], path: &str) -> Option<&'a Entry> {
    old.binary_search_by(|e| e.path.as_str().cmp(path))
        .ok()
        .map(|i| &old[i])
}

/// A compressed frame together with the identity of the bytes it came from.
struct Payload {
    frame: Vec<u8>,
    raw_len: u64,
    hash: u64,
    /// Set when the file was too large to buffer: the compressed bytes are on
    /// disk already and `frame` is empty. The caller finalises it.
    streamed: Option<StreamedFrame>,
}

/// A compressed frame written straight to the archive's staging area because
/// holding it in memory would break the cap.
struct StreamedFrame {
    /// Where the compressed bytes were written while counting them.
    spool: PathBuf,
    comp_len: u64,
}

/// Compress every `Plan::Fresh` payload in a batch, returning them in plan order.
///
/// A batch is capped at [`BATCH_BYTES`] of input, so the compressed output held
/// at once is bounded by that budget however big the tree is. Work is split
/// across `threads` threads by an atomic index rather than by chunking, so one
/// huge artifact does not stall the others.
fn compress_many(plans: &[Plan], level: Level, threads: u32) -> io::Result<VecDeque<Outcome>> {
    let jobs: Vec<(&Path, u64, Option<&Entry>)> = plans
        .iter()
        .filter_map(|p| match p {
            Plan::Fresh { path, entry, prev } => {
                Some((path.as_path(), entry.raw_len, prev.as_ref()))
            }
            _ => None,
        })
        .collect();
    if jobs.is_empty() {
        return Ok(VecDeque::new());
    }
    let workers = (threads as usize).clamp(1, jobs.len());
    if workers == 1 {
        return jobs
            .iter()
            .map(|(p, _, prev)| compress_file(p, *prev, level))
            .collect::<io::Result<Vec<Outcome>>>()
            .map(VecDeque::from);
    }
    // A worker reads its file into memory before compressing it, so without a
    // cap peak memory would be `workers * largest_artifact` and grow with the
    // thread count — the opposite of what this tool is for on a small VM. The
    // budget is shared: workers block until the bytes are free, which keeps
    // every thread busy on small files while a large one is in flight.
    let budget = InFlight::new(INFLIGHT_BYTES);
    let next = AtomicUsize::new(0);
    let blank = || (0..jobs.len()).map(|_| None).collect::<Vec<_>>();
    let results: Mutex<Vec<Option<Result<Outcome, String>>>> = Mutex::new(blank());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some((path, raw_len, prev)) = jobs.get(i) else {
                        break;
                    };
                    let ticket = budget.acquire(*raw_len);
                    let outcome = compress_file(path, *prev, level)
                        .map_err(|e| format!("{}: {e}", path.display()));
                    budget.release(ticket);
                    if let Ok(mut slots) = results.lock() {
                        slots[i] = Some(outcome);
                    }
                }
            });
        }
    });
    let slots = results
        .into_inner()
        .map_err(|_| io::Error::other("compression worker panicked"))?;
    slots
        .into_iter()
        .map(|slot| match slot {
            Some(Ok(payload)) => Ok(payload),
            Some(Err(e)) => Err(io::Error::other(e)),
            None => Err(io::Error::other("compression worker skipped a file")),
        })
        .collect()
}

/// Read one file and hash it in the same pass, then compress. Hashing here
/// rather than at planning time means the entry's length and hash describe
/// exactly the bytes that were compressed, even if a build rewrote the file
/// between planning and this read.
/// What a worker produced for one file: either the bytes turned out identical
/// to the previous frame (so it is reused in place), or a fresh frame.
enum Outcome {
    Reuse(Entry),
    Fresh(Payload),
}

/// Read a file once, then decide from the same buffer: if it matches the
/// previous entry's content, reuse that frame; otherwise compress it.
///
/// The read happens here and only here. Planning no longer touches file
/// contents, which removes a whole extra pass over the tree.
fn compress_file(path: &Path, prev: Option<&Entry>, level: Level) -> io::Result<Outcome> {
    // A file bigger than the per-worker budget cannot be buffered without
    // breaking the memory cap: one 144 MB object measured 299 MB RSS. Those
    // stream through a spool file instead, so peak memory stays one chunk.
    if let Ok(md) = std::fs::metadata(path)
        && md.len() > large_threshold()
    {
        return compress_streamed(path, prev, level, md.len());
    }
    let mut raw = Vec::new();
    File::open(path)?.read_to_end(&mut raw)?;
    let raw_len = raw.len() as u64;
    let hash = format::hash64(&raw);
    // Same identity as the previous frame: keep the old bytes and skip zstd.
    // mtime moved but content did not, which is common after a rebuild.
    if let Some(old) = prev
        && old.raw_len == raw_len
        && old.hash == hash
        && old.comp_len > 0
    {
        return Ok(Outcome::Reuse(old.clone()));
    }
    let frame = compress_frame(&raw, level)?;
    Ok(Outcome::Fresh(Payload {
        frame,
        raw_len,
        hash,
        streamed: None,
    }))
}

fn compress_frame(raw: &[u8], level: Level) -> io::Result<Vec<u8>> {
    zstd::encode_all(raw, level.get() as i32).map_err(|e| io::Error::other(e.to_string()))
}

/// Files above this size stream instead of buffering. Kept under the in-flight
/// budget so one large file plus the workers still fits the cap.
fn large_threshold() -> u64 {
    const MIB: u64 = 1024 * 1024;
    std::env::var("CARGO_COMPACT_LARGE_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(16 * MIB)
}

/// Size of the chunks used when streaming a large file through zstd.
const STREAM_CHUNK: usize = 128 * 1024;

/// Mode recorded for a regular file on platforms without permission bits.
#[cfg(not(unix))]
const DEFAULT_FILE_MODE: u32 = 0o644;

/// Hash and compress a file that is too large to hold in memory.
///
/// The file is read twice: once to hash the exact bytes, once to compress them.
/// Both passes are chunked, so peak memory is one chunk regardless of file size.
/// The compressed output goes to a spool file rather than a `Vec`, which is what
/// makes the cap hold for arbitrarily large artifacts.
fn compress_streamed(
    path: &Path,
    prev: Option<&Entry>,
    level: Level,
    raw_len: u64,
) -> io::Result<Outcome> {
    let hash = hash_file(path)?;
    if let Some(old) = prev
        && old.raw_len == raw_len
        && old.hash == hash
        && old.comp_len > 0
    {
        return Ok(Outcome::Reuse(old.clone()));
    }
    let spool = spool_path(path);
    let comp_len = compress_to_spool(path, &spool, level)?;
    Ok(Outcome::Fresh(Payload {
        frame: Vec::new(),
        raw_len,
        hash,
        streamed: Some(StreamedFrame { spool, comp_len }),
    }))
}

/// Hash a file in fixed-size chunks; its size never affects peak memory.
fn hash_file(path: &Path) -> io::Result<u64> {
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; STREAM_CHUNK];
    let mut h = format::Hash64::new();
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finish())
}

/// Compress `src` into `dst` chunk by chunk, returning the compressed length.
fn compress_to_spool(src: &Path, dst: &Path, level: Level) -> io::Result<u64> {
    let mut input = io::BufReader::with_capacity(STREAM_CHUNK, File::open(src)?);
    let out = File::create(dst)?;
    let mut enc = zstd::stream::write::Encoder::new(out, level.get() as i32)
        .map_err(|e| io::Error::other(e.to_string()))?;
    io::copy(&mut input, &mut enc)?;
    let mut out = enc.finish().map_err(|e| io::Error::other(e.to_string()))?;
    out.flush()?;
    Ok(out.metadata()?.len())
}

/// Where a streamed frame is staged before it is copied into the archive.
fn spool_path(src: &Path) -> PathBuf {
    let mut s = src.as_os_str().to_owned();
    s.push(".ccstream");
    PathBuf::from(s)
}

/// Bytes of uncompressed input allowed to be resident across all compression
/// workers at once. Combined with [`BATCH_BYTES`] this is what keeps a pack
/// inside a fixed memory budget no matter how large the tree or the thread
/// count is.
const INFLIGHT_BYTES: u64 = 32 * 1024 * 1024;

/// A shared byte budget. Workers reserve the size of the file they are about to
/// read and hand the reservation back afterwards. A file larger than the whole
/// budget is granted the entire budget, so it still runs — just alone.
struct InFlight {
    free: Mutex<u64>,
    ready: Condvar,
}

impl InFlight {
    fn new(bytes: u64) -> Self {
        InFlight {
            free: Mutex::new(bytes),
            ready: Condvar::new(),
        }
    }

    /// Block until `want` bytes are available, then take them. Returns the
    /// amount actually reserved, which the caller must pass back to `release`.
    fn acquire(&self, want: u64) -> u64 {
        let want = want.clamp(1, INFLIGHT_BYTES);
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free < want {
            free = self.ready.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= want;
        want
    }

    fn release(&self, took: u64) {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        *free = (*free + took).min(INFLIGHT_BYTES);
        self.ready.notify_all();
    }
}

/// Input bytes compressed before any output is handed back for writing.
///
/// This is the knob that bounds pack memory. While a wave is being compressed
/// both the raw input (one buffer per active worker) and the resulting frames
/// are alive at once, so peak is roughly twice this plus a fixed zstd cost.
/// A wave larger than this would let a cold tree of poorly compressible
/// artifacts push peak memory up in proportion to the tree.
const BATCH_BYTES: u64 = 32 * 1024 * 1024;

/// Split the plan list into consecutive batches whose fresh payloads sum to at
/// most [`BATCH_BYTES`]. A single file larger than the budget gets a batch of
/// its own, because a frame cannot be split across batches.
fn batch_sizes(plans: &[Plan]) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut run = 0usize;
    let mut bytes = 0u64;
    for plan in plans {
        let cost = match plan {
            Plan::Fresh { entry, .. } => entry.raw_len.max(1),
            _ => 1,
        };
        if run > 0 && bytes + cost > BATCH_BYTES {
            sizes.push(run);
            run = 0;
            bytes = 0;
        }
        run += 1;
        bytes += cost;
    }
    if run > 0 {
        sizes.push(run);
    }
    sizes
}

/// What to do with one item, decided without writing anything. Splitting
/// decision from writing is what lets compression run ahead in parallel while
/// the output stays in index order.
enum Plan {
    Skip,
    Dir(Entry),
    Reused {
        entry: Entry,
        off: u64,
        len: u64,
    },
    /// `prev` travels with the job so the worker can still reuse the old frame
    /// when the bytes turn out to be identical — the check needs the content,
    /// which only the worker has.
    Fresh {
        entry: Entry,
        path: PathBuf,
        prev: Option<Entry>,
    },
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
                    Ok(Plan::Fresh {
                        entry,
                        path: item.path,
                        prev: prev.cloned(),
                    })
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
    Reused {
        entry: Entry,
        off: u64,
        len: u64,
    },
    /// No bytes are retained: a worker reads the file when it gets to it.
    Fresh {
        entry: Entry,
    },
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
///
/// Nothing is read here. Reading at planning time and again at compression time
/// doubled the I/O and put every byte through a hash pass on the single
/// planning thread. A file that is not provably unchanged is handed to a
/// worker, which reads it once and hashes the same buffer it compresses.
fn pack_one(
    _path: &Path,
    rel: &str,
    prev: Option<&Entry>,
    meta: &fs::Metadata,
    ctx: &PackCtx<'_>,
) -> io::Result<Frame> {
    let (mode, sec, nsec) = entry_meta(meta);

    // Fast path: identical size and mtime means the file was not touched, so
    // its frame is reused without reading a byte. This is what makes a repack
    // cost time proportional to changes rather than to tree size.
    let untouched = prev
        .filter(|old| old.raw_len == meta.len() && old.mtime_sec == sec && old.mtime_nsec == nsec);
    if let (Some(old), Some(_src)) = (untouched, ctx.old_file) {
        let frame = Frame::Reused {
            entry: old.clone(),
            off: old.comp_off,
            len: old.comp_len,
        };
        return Ok(frame);
    }

    let entry = Entry {
        path: rel.to_string(),
        mode,
        mtime_sec: sec,
        mtime_nsec: nsec,
        raw_len: meta.len(),
        hash: 0,
        comp_off: 0,
        comp_len: 0,
    };
    Ok(Frame::Fresh { entry })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cc-{tag}-{}", std::process::id()));
        // A leftover from an earlier panic is expected here, not an error.
        if let Err(e) = fs::remove_dir_all(&d) {
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "stale scratch dir: {e}");
        }
        fs::create_dir_all(d.join("tree/sub")).unwrap();
        d
    }

    /// An append writes fresh frames over the region the old footer points at.
    /// If the pack is abandoned (error, full disk, cancelled build) the archive
    /// must still describe the previous tree rather than a half-written one.
    #[test]
    fn an_abandoned_append_leaves_the_previous_archive_readable() {
        let d = scratch("abandoned-append");
        let tree = d.join("tree");
        fs::write(tree.join("a.bin"), vec![7u8; 4096]).unwrap();
        fs::write(tree.join("sub/b.bin"), vec![9u8; 4096]).unwrap();
        let archive = d.join("a.ccar");
        pack_dir(&tree, &archive, Level::new(1), 1, None).unwrap();
        let before = read_index(&archive).unwrap();

        let appending = append_start(&archive, Some(&archive)).expect("append should be possible");
        let file = File::open(&archive).unwrap();
        {
            let mut sink = Sink::open(&archive, Some(appending), Some(&file)).unwrap();
            sink.fresh(b"a frame that does not belong to any index")
                .unwrap();
            // Dropped without `finish`: the old footer is gone at this point.
        }

        let after = read_index(&archive).expect("previous index must survive an abandoned append");
        assert_eq!(
            before.iter().map(|e| e.path.clone()).collect::<Vec<_>>(),
            after.iter().map(|e| e.path.clone()).collect::<Vec<_>>(),
        );
        fs::remove_dir_all(&d).expect("cleanup");
    }
}
