//! Reading Cargo.lock and sweeping orphaned artifacts.

use crate::Report;
use crate::artifact::artifact_stem;
use crate::paths::profile_dir;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

/// Cargo package names use `-`; artifact file names use `_` (rustc's symbol
/// mangling). Normalize so `unicode-ident` and `libunicode_ident-*.rlib` match.
pub fn normalize_crate_name(name: &str) -> String {
    name.replace('-', "_")
}

/// Parse crate names out of a Cargo.lock without a TOML dependency.
/// Names are normalized with [`normalize_crate_name`].
pub fn lock_names(lock_path: &Path) -> io::Result<HashSet<String>> {
    let mut set = HashSet::new();
    let text = fs::read_to_string(lock_path)?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("name = \"")
            && let Some(end) = rest.find('"')
        {
            set.insert(normalize_crate_name(&rest[..end]));
        }
    }
    Ok(set)
}

/// Locate a usable lock: beside `target/` first, then the workspace root.
fn live_crates(target_dir: &Path) -> Option<HashSet<String>> {
    let direct = target_dir.join("Cargo.lock");
    if let Ok(s) = lock_names(&direct)
        && !s.is_empty()
    {
        return Some(s);
    }
    let parent = target_dir
        .parent()
        .unwrap_or(Path::new("."))
        .join("Cargo.lock");
    lock_names(&parent).ok()
}

/// Sweep `profile/deps` of artifacts whose crate is not in the lock.
/// Returns a report describing what happened; never fails — missing inputs
/// are recorded in `skipped_reason`.
pub fn sweep(target_dir: &Path, profile: &str, dry_run: bool) -> Report {
    let mut rep = Report::default();
    let live = match live_crates(target_dir) {
        Some(s) => s,
        None => {
            rep.skipped_reason = Some("no usable Cargo.lock");
            return rep;
        }
    };

    let deps = target_dir.join(profile_dir(profile)).join("deps");
    let entries = match fs::read_dir(&deps) {
        Ok(e) => e,
        Err(_) => {
            rep.skipped_reason = Some("no deps dir");
            return rep;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        rep.scanned += 1;
        let Some(stem) = artifact_stem(name) else {
            rep.kept_files += 1;
            continue;
        };
        if live.contains(&normalize_crate_name(stem)) {
            rep.kept_files += 1;
            continue;
        }
        let bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if dry_run || fs::remove_file(entry.path()).is_ok() {
            rep.removed_files += 1;
            rep.removed_bytes += bytes;
        }
    }
    rep
}
