//! Target-dir resolution and idle probing. No files are modified here.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Absolute form of `p`, resolved against the cwd. archiving needs a real
/// parent path even when the caller passed a bare relative name.
pub fn absolute(p: &Path) -> std::io::Result<PathBuf> {
    if p.is_absolute() {
        return Ok(p.to_path_buf());
    }
    Ok(std::env::current_dir()?.join(p))
}

/// Cargo profile name -> on-disk dir name. `dev` lives in `debug/`.
pub fn profile_dir(profile: &str) -> &str {
    match profile {
        "dev" => "debug",
        "bench" => "release",
        other => other,
    }
}

/// Resolve `target/`: CARGO_TARGET_DIR, else nearest ancestor `target` next to Cargo.toml.
pub fn find_target_dir(start: &Path) -> Option<PathBuf> {
    if let Some(d) = std::env::var_os("CARGO_TARGET_DIR") {
        return Some(PathBuf::from(d));
    }
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join("Cargo.toml").is_file() {
            return Some(dir.join("target"));
        }
        cur = dir.parent();
    }
    None
}

/// mtime of the newest file directly in `target/<profile>/deps` (cheap idle probe).
pub fn deps_mtime(target_dir: &Path, profile: &str) -> Option<SystemTime> {
    let deps = target_dir.join(profile_dir(profile)).join("deps");
    let mut newest: Option<SystemTime> = None;
    for e in fs::read_dir(deps).ok()?.flatten() {
        if let Ok(m) = e.metadata() {
            if let Ok(t) = m.modified() {
                newest = Some(newest.map_or(t, |n| n.max(t)));
            }
        }
    }
    newest
}

pub fn idle_for(target_dir: &Path, profile: &str, idle: Duration) -> bool {
    match deps_mtime(target_dir, profile) {
        Some(t) => SystemTime::now().duration_since(t).map(|d| d >= idle).unwrap_or(false),
        None => true,
    }
}

/// Default thread cap for packing: all cores but two, min 1. Leaves headroom so
/// a compaction never starves the builds of other agents on the same box.
pub fn default_threads() -> u32 {
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2) as u32;
    n.saturating_sub(2).max(1)
}
