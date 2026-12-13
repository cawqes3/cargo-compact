//! Deciding how each file reaches the archive, and compressing it.
//!
//! Split from `archive` because the memory budget (one shared in-flight
//! reservation, bounded batches, streaming for oversized files) is a subject of
//! its own: it is what keeps a pack inside a fixed footprint regardless of how
//! large the tree or how many threads are used.

use crate::format::{self, Entry};
use crate::level::Level;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

/// A compressed frame together with the identity of the bytes it came from.
pub(crate) struct Payload {
    pub(crate) frame: Vec<u8>,
    pub(crate) raw_len: u64,
    pub(crate) hash: u64,
    /// Set when the file was too large to buffer: the compressed bytes are on
    /// disk already and `frame` is empty. The caller finalises it.
    pub(crate) streamed: Option<StreamedFrame>,
}

/// A compressed frame written straight to the archive's staging area because
/// holding it in memory would break the cap.
pub(crate) struct StreamedFrame {
    /// Where the compressed bytes were written while counting them.
    pub(crate) spool: PathBuf,
    pub(crate) comp_len: u64,
}

/// Compress every `Plan::Fresh` payload in a batch, returning them in plan order.
///
/// A batch is capped at [`BATCH_BYTES`] of input, so the compressed output held
/// at once is bounded by that budget however big the tree is. Work is split
/// across `threads` threads by an atomic index rather than by chunking, so one
/// huge artifact does not stall the others.
pub(crate) fn compress_many(
    plans: &[Plan],
    level: Level,
    threads: u32,
) -> io::Result<VecDeque<Outcome>> {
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
pub(crate) enum Outcome {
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
pub(crate) const STREAM_CHUNK: usize = 128 * 1024;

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
pub(crate) fn batch_sizes(plans: &[Plan]) -> Vec<usize> {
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
pub(crate) enum Plan {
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
