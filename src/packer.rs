//! High-level pack/unpack over the incremental archive format.
//!
//! The archive lives *outside* `target/` so `--swap` can delete the tree
//! completely. Unchanged files reuse their compressed bytes from the previous
//! archive, so a repack costs time proportional to what changed.

use crate::archive::{self, PackStats};
use crate::level::Level;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Directory holding archives, sibling to `target/`.
pub const ARCHIVE_DIR: &str = ".cargo-compact";
/// Name of the whole-tree archive inside [`ARCHIVE_DIR`].
pub const ARCHIVE_NAME: &str = "target.ccar";

/// Where the archive for `target_dir` lives.
pub fn archive_path(target_dir: &Path) -> PathBuf {
    let project = target_dir.parent().unwrap_or(target_dir);
    project.join(ARCHIVE_DIR).join(ARCHIVE_NAME)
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
        return Err(io::Error::new(io::ErrorKind::NotFound, "target dir missing"));
    }
    let out = archive_path(target_dir);
    if let Some(dir) = out.parent() {
        fs::create_dir_all(dir)?;
    }
    let previous = out.is_file().then(|| out.clone());

    let stats = match archive::pack_dir(target_dir, &out, level, threads, previous.as_deref()) {
        Ok(s) => s,
        Err(e) => return Err(io::Error::other(format!("{e}; target/ kept"))),
    };
    // A tree with no regular files is not a reason to throw away the only copy
    // of what used to be there. The archive just written describes an empty
    // tree, which restores nothing, so keep the previous one instead.
    if stats.files == 0 {
        if previous.is_some() {
            return Err(io::Error::other(
                "no regular files to archive; kept the previous archive and target/",
            ));
        }
        remove_if_present(&out);
        return Err(io::Error::other("empty archive; refusing to delete target"));
    }
    // The format stores regular files and directories. A symlink or special
    // file is not representable, so the archive is provably incomplete and the
    // source must survive; deleting it here is how a tree silently loses files.
    if stats.unsupported > 0 && swap {
        return Err(io::Error::other(format!(
            "{} entries cannot be archived (symlinks or special files); target/ kept, archive written",
            stats.unsupported
        )));
    }
    if swap {
        // Never delete a tree until the archive has been proven readable. A
        // pack can return success while still producing something `unpack`
        // rejects (an inherited frame span pointing past EOF, a truncated
        // write). Checking here is the last chance before the data is gone.
        let entries = archive::read_index(&out)
            .map_err(|e| io::Error::other(format!("archive is unreadable ({e}); target/ kept")))?;
        let files = entries.iter().filter(|e| !e.is_dir()).count() as u64;
        let len = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        for e in entries.iter().filter(|e| !e.is_dir()) {
            if e.comp_off.saturating_add(e.comp_len) > len {
                return Err(io::Error::other(format!(
                    "archive index for {} points past the end of the file; target/ kept",
                    e.path
                )));
            }
        }
        if files == 0 {
            return Err(io::Error::other("archive has no files; target/ kept"));
        }
        // The pack lock is advisory and cargo never takes it, so a build can
        // still be writing into the tree. Anything that appeared or changed
        // after the walk is not in the archive and must not be deleted.
        let drifted = archive::drift_after_pack(target_dir, &out)
            .map_err(|e| io::Error::other(format!("cannot verify archive coverage ({e}); target/ kept")))?;
        if !drifted.is_empty() {
            let sample: Vec<&str> = drifted.iter().take(5).map(|s| s.as_str()).collect();
            return Err(io::Error::other(format!(
                "{} file(s) changed during the pack ({}); archive written but target/ kept",
                drifted.len(),
                sample.join(", ")
            )));
        }
        // Rename before deleting: atomic, and on Windows a still-open file only
        // delays cleanup rather than failing the swap.
        let doomed = target_dir.with_extension("cargo-compact-removing");
        fs::rename(target_dir, &doomed)?;
        if let Err(e) = fs::remove_dir_all(&doomed) {
            eprintln!(
                "cargo-compact: archived, but left {} for later cleanup: {e}",
                doomed.display()
            );
        }
    }
    Ok(stats)
}

/// Restore `target/` from the archive. Returns the number of files written.
pub fn unpack(target_dir: &Path) -> io::Result<u64> {
    let target_dir = &crate::paths::absolute(target_dir)?;
    let archive = archive_path(target_dir);
    if !archive.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no archive at {}", archive.display()),
        ));
    }
    fs::create_dir_all(target_dir)?;
    crate::extract::extract_all(&archive, target_dir, true)
}
