//! Reading Cargo.lock and sweeping orphaned artifacts.

use crate::Report;
use crate::artifact::artifact_stem;
use crate::paths::profile_dir;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// Cargo package names use `-`; artifact file names use `_` (rustc's symbol
/// mangling). Normalize so `unicode-ident` and `libunicode_ident-*.rlib` match.
pub fn normalize_crate_name(name: &str) -> String {
    name.replace('-', "_")
}

/// Parse crate names out of a Cargo.lock without a TOML dependency.
/// Names are normalized with [`normalize_crate_name`].
pub fn lock_names(lock_path: &Path) -> io::Result<HashSet<String>> {
    Ok(lock_counts(lock_path)?.into_keys().collect())
}

/// Like [`lock_names`], but counts how many `[[package]]` entries share a name
/// (several versions of one crate).
fn lock_counts(lock_path: &Path) -> io::Result<HashMap<String, u32>> {
    let mut map = HashMap::new();
    let text = fs::read_to_string(lock_path)?;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("name = \"")
            && let Some(end) = rest.find('"')
        {
            *map.entry(normalize_crate_name(&rest[..end])).or_insert(0) += 1;
        }
    }
    Ok(map)
}

/// Locate a usable lock: beside `target/` first, then the workspace root.
fn live_counts(target_dir: &Path) -> Option<HashMap<String, u32>> {
    let direct = target_dir.join("Cargo.lock");
    if let Ok(s) = lock_counts(&direct)
        && !s.is_empty()
    {
        return Some(s);
    }
    let parent = target_dir
        .parent()
        .unwrap_or(Path::new("."))
        .join("Cargo.lock");
    lock_counts(&parent).ok()
}

/// Sweep `profile/deps` of artifacts whose crate is not in the lock.
/// Returns a report describing what happened; never fails — missing inputs
/// are recorded in `skipped_reason`.
pub fn sweep(target_dir: &Path, profile: &str, dry_run: bool) -> Report {
    let mut rep = Report::default();
    let pdir = target_dir.join(profile_dir(profile));
    if !pdir.join("deps").is_dir() {
        rep.skipped_reason = Some("no deps dir");
        return rep;
    }
    match live_counts(target_dir) {
        Some(counts) => {
            let live: HashSet<String> = counts.keys().cloned().collect();
            sweep_orphans(&pdir.join("deps"), &live, dry_run, &mut rep);
            // Only stems that name exactly one package in Cargo.lock are
            // generation-swept: test binaries (`integration-<hash>` shared by
            // many members), multi-version crates and custom build scripts
            // are never in that set, so distinct live units are never
            // mistaken for stale generations of one another.
            let single: HashSet<String> = counts
                .into_iter()
                .filter_map(|(k, n)| (n == 1).then_some(k))
                .collect();
            sweep_generations(&pdir, &single, dry_run, &mut rep);
        }
        None => rep.skipped_reason = Some("no usable Cargo.lock"),
    }
    if rep.removed_files > 0 {
        rep.skipped_reason = None;
    }
    rep
}

fn sweep_orphans(deps: &Path, live: &HashSet<String>, dry_run: bool, rep: &mut Report) {
    let Ok(entries) = fs::read_dir(deps) else {
        return;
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
}

/// Generations of one crate kept regardless of age (e.g. `cargo test` + `cargo build`).
const KEEP_NEWEST: usize = 2;

fn gen_window() -> Duration {
    let secs = std::env::var("CARGO_COMPACT_GEN_WINDOW_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3600);
    Duration::from_secs(secs)
}

/// Split `foo-bar-<16 hex>[.ext...]` into (`foo-bar`, `<hash>`).
fn split_hash(name: &str) -> Option<(&str, &str)> {
    let b = name.as_bytes();
    let mut i = 0;
    while let Some(off) = name[i..].find('-') {
        let at = i + off;
        let h = at + 1;
        if h + 16 <= b.len()
            && b[h..h + 16].iter().all(u8::is_ascii_hexdigit)
            && (h + 16 == b.len() || b[h + 16] == b'.')
        {
            return Some((&name[..at], &name[h..h + 16]));
        }
        i = at + 1;
    }
    None
}

/// Split an incremental session dir `crate-<13 base36>` into (`crate`, hash).
fn split_incr(name: &str) -> Option<(&str, &str)> {
    let at = name.len().checked_sub(14)?;
    if !name.is_char_boundary(at) {
        return None;
    }
    let (stem, rest) = name.split_at(at);
    let hash = rest.strip_prefix('-')?;
    hash.bytes()
        .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        .then_some((stem, hash))
}

/// (file count, bytes, newest *file* mtime). Directory mtimes are ignored
/// because restoring an archive resets them; file mtimes survive.
fn tree_stats(p: &Path) -> (u64, u64, Option<SystemTime>) {
    let Ok(md) = fs::symlink_metadata(p) else {
        return (0, 0, None);
    };
    if !md.is_dir() {
        return (1, md.len(), md.modified().ok());
    }
    let (mut files, mut bytes, mut newest): (u64, u64, Option<SystemTime>) = (0, 0, None);
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            let (f, b, m) = tree_stats(&e.path());
            files += f;
            bytes += b;
            newest = newest.max(m);
        }
    }
    if newest.is_none() {
        newest = md.modified().ok();
    }
    (files, bytes, newest)
}

fn is_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Remove all but the newest build generations of each crate in `deps/`,
/// `build/` and `incremental/` (a generation is one metadata hash) for crates
/// that appear exactly once in `Cargo.lock`. Always
/// keeps the newest [`KEEP_NEWEST`] and anything within the age window of the
/// newest; removal only ever costs a rebuild, never correctness.
fn sweep_generations(pdir: &Path, single: &HashSet<String>, dry_run: bool, rep: &mut Report) {
    let window = gen_window();
    for sub in ["deps", "build", "incremental"] {
        let dir = pdir.join(sub);
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        // stem -> hash -> paths
        let mut groups: std::collections::HashMap<
            String,
            std::collections::HashMap<String, Vec<std::path::PathBuf>>,
        > = Default::default();
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            let mut add = |stem: &str, hash: &str, path: std::path::PathBuf| {
                let key = normalize_crate_name(stem);
                let bare = key.strip_prefix("lib").unwrap_or(&key);
                if !single.contains(&key) && !single.contains(bare) {
                    return;
                }
                groups
                    .entry(stem.to_string())
                    .or_default()
                    .entry(hash.to_string())
                    .or_default()
                    .push(path);
            };
            let parsed = if sub == "incremental" {
                split_incr(name)
            } else {
                split_hash(name)
            };
            if let Some((stem, hash)) = parsed {
                if !(stem.starts_with("build_script_build") || stem == "build-script-build") {
                    add(stem, hash, e.path());
                }
            } else if sub == "build" && e.path().is_dir() {
                // Newer Cargo layout: build/<pkg>/<hash>/
                if let Ok(kids) = fs::read_dir(e.path()) {
                    for k in kids.flatten() {
                        let kn = k.file_name();
                        if let Some(kn) = kn.to_str()
                            && is_hex16(kn)
                        {
                            add(name, kn, k.path());
                        }
                    }
                }
            }
        }
        for gens in groups.into_values() {
            if gens.len() <= KEEP_NEWEST {
                continue;
            }
            let mut ranked: Vec<(SystemTime, Vec<std::path::PathBuf>)> = gens
                .into_values()
                .map(|paths| {
                    let m = paths
                        .iter()
                        .filter_map(|p| tree_stats(p).2)
                        .max()
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    (m, paths)
                })
                .collect();
            ranked.sort_by_key(|r| std::cmp::Reverse(r.0));
            let newest = ranked[0].0;
            for (m, paths) in ranked.into_iter().skip(KEEP_NEWEST) {
                if newest.duration_since(m).unwrap_or_default() <= window {
                    continue;
                }
                for p in paths {
                    let (files, bytes, _) = tree_stats(&p);
                    let ok = dry_run
                        || if p.is_dir() {
                            fs::remove_dir_all(&p).is_ok()
                        } else {
                            fs::remove_file(&p).is_ok()
                        };
                    if ok {
                        rep.removed_files += files;
                        rep.removed_bytes += bytes;
                    }
                }
            }
        }
    }
}
