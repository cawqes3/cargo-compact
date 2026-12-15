//! High-level pack/unpack over the incremental archive format.
//!
//! The archive lives *outside* `target/` so `--swap` can delete the tree
//! completely. Unchanged files reuse their compressed bytes from the previous
//! archive, so a repack costs time proportional to what changed.

use crate::archive::{self, PackStats, Packed};
use crate::level::Level;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Directory holding archives, sibling to `target/`.
pub const ARCHIVE_DIR: &str = ".cargo-compact";
/// Name of the archive for the default `target/` directory.
pub const ARCHIVE_NAME: &str = "target.ccar";

/// Directory name a target stack gets in [`ARCHIVE_DIR`].
///
/// One archive per target directory, not per project. `cargo build --target-dir
/// target2` used to write the same `target.ccar` as `target/`, so two builds
/// could clobber each other and the loser's tree was deleted against an index
/// belonging to its sibling. The name comes from the directory itself, which
/// keeps `target/` on the established `target.ccar` name.
fn stem(target_dir: &Path) -> String {
    target_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "target".to_string())
}

/// Sidecar path inside `<project>/.cargo-compact/<stem>.<ext>`.
fn sidecar_path(target_dir: &Path, ext: &str) -> PathBuf {
    let project = target_dir.parent().unwrap_or(target_dir);
    project
        .join(ARCHIVE_DIR)
        .join(format!("{}.{ext}", stem(target_dir)))
}

/// Where the archive for `target_dir` lives.
pub fn archive_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "ccar")
}

/// Where the shared-CAS index for `target_dir` lives.
pub fn index_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "ccidx")
}

/// Where the shared-CAS store root for `target_dir` is recorded.
pub fn store_pointer_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "store")
}

/// Where the archive/tree I/O lock for `target_dir` lives.
pub fn lock_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "lock")
}

/// Where the single-instance daemon lock for `target_dir` lives.
pub fn daemon_lock_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "daemon.lock")
}

/// Where detached daemon stderr output for `target_dir` is written.
pub fn log_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "log")
}

/// Shared/exclusive advisory lock signalling that a build or restore is active on `target_dir`.
pub fn active_lock_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "active")
}

/// Sidecar next to the archive: `<archive dir>/<target dir>.toolchain`.
fn toolchain_path(target_dir: &Path) -> PathBuf {
    sidecar_path(target_dir, "toolchain")
}

/// The rustc that built the tree, as cargo itself recorded it.
///
/// `target/.rustc_info.json` is written by cargo and contains the full
/// `rustc -vV` output it probed. Reading it means the pack never has to guess
/// which toolchain a `+1.97 build` or a `rust-toolchain.toml` selected: cargo
/// already decided, and this is the decision.
pub fn packed_toolchain(target_dir: &Path) -> Option<String> {
    let text = fs::read_to_string(target_dir.join(".rustc_info.json")).ok()?;
    // The file embeds rustc's stdout as a JSON string with escaped newlines.
    // Pull the `release: X` line out without a JSON parser: the only `release:`
    // occurrence is inside that output.
    let i = text.find("release: ")?;
    let tail = &text[i + "release: ".len()..];
    let end = tail
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(tail.len());
    let id = tail[..end].trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// The version string of a specific rustup toolchain, or `None` if it cannot
/// be resolved. `toolchain` is the `+foo` name, e.g. `1.97` or `stable`.
pub fn toolchain_version(toolchain: &str) -> Option<String> {
    let out = std::process::Command::new("rustc")
        .arg(format!("+{toolchain}"))
        .arg("-vV")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find(|l| l.starts_with("release:"))
        .map(|l| l.trim_start_matches("release:").trim().to_string())
}

/// Does the archive belong to the toolchain the current invocation will use?
///
/// Fails open on any uncertainty. A wrong "no" turns every build cold and looks
/// exactly like the tool being broken; a wrong "yes" produces a loud `E0514`
/// that `cargo clean` recovers from. The asymmetry says restore when in doubt.
///
/// `requested` is the `+toolchain` the caller passed, if any.
pub fn toolchain_matches(target_dir: &Path, requested: Option<&str>) -> bool {
    let Ok(stored) = fs::read_to_string(toolchain_path(target_dir)) else {
        return true;
    };
    let stored = stored.trim().to_string();
    if stored.is_empty() {
        return false;
    }
    // No `+toolchain`: the build will use whatever `rustc` resolves to, which
    // is exactly what this asks. Returning "unknown, allow" here restored
    // 1.97 artifacts into a 1.94 build and failed with E0514.
    let now = match requested {
        Some(name) => toolchain_version(name),
        None => default_toolchain_version(),
    };
    match now {
        Some(now) => now == stored,
        // Cannot establish the running toolchain: do not risk an unlinkable
        // tree. A cold build is slow but correct; a bad restore is neither.
        None => false,
    }
}

/// Version of the `rustc` a plain `cargo build` would use.
fn default_toolchain_version() -> Option<String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out = std::process::Command::new(rustc)
        .arg("-vV")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find(|l| l.starts_with("release:"))
        .map(|l| l.trim_start_matches("release:").trim().to_string())
}

/// Record the toolchain that just built this tree.
fn write_toolchain(target_dir: &Path, id: &str) {
    if id.is_empty() {
        return;
    }
    let path = toolchain_path(target_dir);
    if let Some(dir) = path.parent()
        && let Err(e) = fs::create_dir_all(dir)
    {
        eprintln!("cargo-compact: could not create {}: {e}", dir.display());
        return;
    }
    if let Err(e) = fs::write(&path, id) {
        eprintln!("cargo-compact: could not record toolchain: {e}");
    }
}

fn remove_if_present(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("cargo-compact: could not remove {}: {e}", path.display()),
    }
}

/// Pack `target/`, reusing unchanged frames from the previous archive.
/// With `swap`, the tree is removed once the archive is written and non-empty.
pub fn pack(target_dir: &Path, level: Level, threads: u32, swap: bool) -> io::Result<PackStats> {
    let target_dir = &crate::paths::absolute(target_dir)?;
    if !target_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "target dir missing",
        ));
    }
    let probe = crate::lockfile::ActiveProbe::open(target_dir)?;
    if probe.is_active_now() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "cancelled: build active on target/",
        ));
    }
    let out = archive_path(target_dir);
    ensure_archive_dir(&out)?;
    let previous = out.is_file().then(|| out.clone());
    // Writing in place is what makes a repack cheap: a frame that did not change
    // stays where it is, and only the changed frames plus the index are written.
    // Appending requires the path being written to be the path whose frames are
    // reused, so a staging copy would disable it and force a full rewrite.
    //
    // Without a previous archive there is nothing to extend, and a half-built
    // file at the real path would be worse than none: stage beside it and
    // publish with a rename, which is atomic.
    let staged = out.with_extension("ccar.tmp");
    let writing = match &previous {
        Some(prev) => prev.clone(),
        None => {
            remove_if_present(&staged);
            staged.clone()
        }
    };
    // The idle path reads the previous archive and writes nothing, so there is
    // nothing to publish. Its stats describe what the archive already holds, so
    // a `--swap` still sees a complete, proven-recoverable tree.
    let packed = pack_staged(
        target_dir,
        &writing,
        level,
        threads,
        previous.as_deref(),
        Some(&probe),
    )?;
    if previous.is_none() && packed.wrote() {
        reject_empty(&staged, packed.stats())?;
        publish(&staged, &out)?;
    }
    let stats = packed.into_stats();
    record_toolchain(target_dir);
    if swap {
        refuse_incomplete(&stats)?;
        prove_recoverable(target_dir, &out, threads, Some(&probe))?;
        if probe.is_active_now() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled: build active on target/",
            ));
        }
        delete_tree(target_dir)?;
    }
    Ok(stats)
}

/// Refuse the swap when the archive is provably incomplete.
///
/// The format stores regular files and directories only, so a symlink or special
/// file cannot be restored. Deleting the tree anyway is how a build silently
/// loses files the archive never held; the archive itself is still written, so
/// the next pack starts from what is there.
pub(crate) fn refuse_incomplete(stats: &PackStats) -> io::Result<()> {
    if stats.unsupported == 0 {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{} entries cannot be archived (symlinks or special files); target/ kept, archive written",
        stats.unsupported
    )))
}

/// Create the directory the archive will be written into.
fn ensure_archive_dir(out: &Path) -> io::Result<()> {
    match out.parent() {
        Some(dir) => fs::create_dir_all(dir),
        None => Ok(()),
    }
}

/// Run the pack into `writing`, mapping failures to the caller's terms.
///
/// Only a staged file is removed on failure. When `writing` is the archive
/// itself (the common in-place case) the bytes there belong to the previous
/// archive, which `pack_dir` has already restored to a readable state, and
/// deleting them would destroy the only copy of the tree.
fn pack_staged(
    target_dir: &Path,
    writing: &Path,
    level: Level,
    threads: u32,
    previous: Option<&Path>,
    probe: Option<&crate::lockfile::ActiveProbe>,
) -> io::Result<Packed> {
    match archive::pack_dir_with_probe(target_dir, writing, level, threads, previous, probe) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
            if previous != Some(writing) {
                remove_if_present(writing);
            }
            Err(e)
        }
        Err(e) => {
            if previous != Some(writing) {
                remove_if_present(writing);
            }
            Err(io::Error::other(format!("{e}; target/ kept")))
        }
    }
}

/// Refuse to publish a fresh archive that describes nothing.
///
/// A tree with no regular files restores none of what was there, and with no
/// previous archive to fall back on the staged file is all there is. (A repack
/// over an existing archive rejects emptiness earlier, inside `pack_dir`, before
/// anything is written.)
fn reject_empty(staged: &Path, stats: &PackStats) -> io::Result<()> {
    if stats.files > 0 {
        return Ok(());
    }
    remove_if_present(staged);
    Err(io::Error::other("empty archive; refusing to delete target"))
}

/// Move a written staging file into place.
///
/// The idle fast path returns without writing anything, so there is nothing to
/// publish: the existing archive already is the answer. Only a real write
/// produced a staged file, and only then does the rename mean anything.
fn publish(staged: &Path, out: &Path) -> io::Result<()> {
    if !staged.is_file() {
        return Ok(());
    }
    fs::rename(staged, out).map_err(|e| {
        remove_if_present(staged);
        io::Error::other(format!("cannot publish archive ({e}); target/ kept"))
    })
}

/// Record which rustc produced these artifacts so a restore under a different
/// toolchain is skipped instead of breaking the build with E0514.
///
/// Read from cargo's own `.rustc_info.json`: the pack has no idea which
/// toolchain a `+1.97` or `rust-toolchain.toml` selected, and cargo does.
pub(crate) fn record_toolchain(target_dir: &Path) {
    if let Some(id) = packed_toolchain(target_dir) {
        write_toolchain(target_dir, &id);
    }
}

///
/// Three separate questions, all answered before the only copy is renamed:
/// is the index well-formed, do the frames actually decode, and is the live
/// tree still exactly what was packed. Any "no" keeps `target/`.
fn prove_recoverable(
    target_dir: &Path,
    out: &Path,
    threads: u32,
    probe: Option<&crate::lockfile::ActiveProbe>,
) -> io::Result<()> {
    let entries = archive::read_index(out)
        .map_err(|e| io::Error::other(format!("archive is unreadable ({e}); target/ kept")))?;
    let len = fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    let mut files = 0u64;
    for e in entries.iter().filter(|e| !e.is_dir()) {
        if e.comp_off.saturating_add(e.comp_len) > len {
            return Err(io::Error::other(format!(
                "archive index for {} points past the end of the file; target/ kept",
                e.path
            )));
        }
        files += 1;
    }
    if files == 0 {
        return Err(io::Error::other("archive has no files; target/ kept"));
    }
    // In-bounds spans only prove the index is self-consistent. A frame damaged
    // without changing its length still passes that check, and this is the last
    // moment the source bytes exist to compare against.
    archive::verify_archive_with_probe(out, threads, probe).map_err(|e| {
        if e.kind() == io::ErrorKind::Interrupted {
            e
        } else {
            io::Error::other(format!(
                "archive does not decode ({e}); target/ kept, archive written"
            ))
        }
    })?;
    // The pack lock is advisory and cargo never takes it, so a build can still
    // be writing into the tree. Anything that appeared or changed after the walk
    // is not in the archive and must not be deleted.
    let drifted = archive::drift_after_pack(target_dir, out).map_err(|e| {
        io::Error::other(format!(
            "cannot verify archive coverage ({e}); target/ kept"
        ))
    })?;
    if drifted.is_empty() {
        return Ok(());
    }
    let sample: Vec<&str> = drifted.iter().take(5).map(|s| s.as_str()).collect();
    Err(io::Error::other(format!(
        "{} file(s) changed during the pack ({}); archive written but target/ kept",
        drifted.len(),
        sample.join(", ")
    )))
}

/// Rename before deleting: atomic, and on Windows a still-open file only delays
/// cleanup rather than failing the swap.
pub(crate) fn delete_tree(target_dir: &Path) -> io::Result<()> {
    let doomed = target_dir.with_extension("cargo-compact-removing");
    fs::rename(target_dir, &doomed)?;
    if let Err(e) = fs::remove_dir_all(&doomed) {
        eprintln!(
            "cargo-compact: archived, but left {} for later cleanup: {e}",
            doomed.display()
        );
    }
    Ok(())
}

/// True when either a local `.ccar` archive or a shared `.ccidx` index exists.
pub fn has_archive(target_dir: &Path) -> bool {
    archive_path(target_dir).is_file() || index_path(target_dir).is_file()
}

/// Restore `target/` from the archive. Returns the number of files written.
///
/// Holds the lock exclusively for the duration. Restore both reads the archive
/// and writes the tree, so running it alongside a pack (which appends in place)
/// or alongside another restore corrupts what it produces.
pub fn unpack(target_dir: &Path) -> io::Result<u64> {
    unpack_with_hints(target_dir, || {}, |_| {}).map(|p| p.files)
}

/// Like [`unpack`], invoking `on_wait` on lock contention and `on_start(plan)`
/// right before decompressing missing or changed files.
pub fn unpack_with_hints(
    target_dir: &Path,
    on_wait: impl FnMut(),
    on_start: impl FnOnce(crate::extract::RestorePlan),
) -> io::Result<crate::extract::RestorePlan> {
    let target_dir = &crate::paths::absolute(target_dir)?;
    let archive = archive_path(target_dir);
    let idx = index_path(target_dir);
    if !archive.is_file() && !idx.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no archive at {}", archive.display()),
        ));
    }
    let use_shared = should_use_shared(&idx, &archive);
    // Signal active build/restore before waiting on the pack lock so any running
    // background pack yields cooperatively instead of making restore wait.
    let _active = crate::lockfile::acquire_active_guard(target_dir).ok();
    let _write = match crate::lockfile::acquire_write_or_skip_with(target_dir, on_wait)? {
        Some(lock) => lock,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "archive busy; skipping restore (next build will use it)",
            ));
        }
    };
    fs::create_dir_all(target_dir)?;
    let threads = crate::paths::default_unpack_threads();
    if use_shared {
        let store = resolve_store_for_unpack(target_dir)?;
        crate::store::unpack_shared(target_dir, &store, threads, on_start)
    } else {
        crate::extract::extract_all_with_progress(&archive, target_dir, true, threads, on_start)
    }
}

fn should_use_shared(idx: &Path, archive: &Path) -> bool {
    if !idx.is_file() {
        return false;
    }
    if !archive.is_file() {
        return true;
    }
    let idx_t = fs::metadata(idx).and_then(|m| m.modified()).ok();
    let arch_t = fs::metadata(archive).and_then(|m| m.modified()).ok();
    match (idx_t, arch_t) {
        (Some(i), Some(a)) => i >= a,
        _ => true,
    }
}

fn resolve_store_for_unpack(target_dir: &Path) -> io::Result<PathBuf> {
    if let Ok(text) = fs::read_to_string(store_pointer_path(target_dir)) {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    crate::store::default_store_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no shared store configured"))
}
