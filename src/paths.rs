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
        if let Ok(m) = e.metadata()
            && let Ok(t) = m.modified()
        {
            newest = Some(newest.map_or(t, |n| n.max(t)));
        }
    }
    newest
}

pub fn idle_for(target_dir: &Path, profile: &str, idle: Duration) -> bool {
    match deps_mtime(target_dir, profile) {
        Some(t) => SystemTime::now()
            .duration_since(t)
            .map(|d| d >= idle)
            .unwrap_or(false),
        None => true,
    }
}

/// Default thread cap for packing.
///
/// Measured on a 10-core machine over a 293 MB tree, wall time is flat past
/// four workers (0.97 s at 4, 0.89 s at 14) while peak memory keeps climbing,
/// because zstd allocates a working area per encoder. Four is therefore the
/// point where speed stops paying for memory, and it keeps a pack near 100 MB
/// even when several agents run at once.
pub fn default_threads() -> u32 {
    let n = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2) as u32;
    n.clamp(1, MAX_PACK_THREADS)
}

/// Workers for restoring an archive. Unlike packing, unpacking streams each
/// file through a small buffer, so extra workers cost ~2 MB each, and they
/// scale on filesystems that can absorb the writes (tmpfs: 4 workers 2.2 s,
/// 16 workers 1.1 s for 7.4 GiB). `CARGO_COMPACT_UNPACK_THREADS` overrides.
pub fn default_unpack_threads() -> u32 {
    if let Some(n) = std::env::var("CARGO_COMPACT_UNPACK_THREADS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    {
        return n.clamp(1, MAX_UNPACK_THREADS);
    }
    let n = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2) as u32;
    n.clamp(1, MAX_UNPACK_THREADS)
}

/// Upper bound for [`default_unpack_threads`].
pub const MAX_UNPACK_THREADS: u32 = 16;

/// Most compression workers used by default. See [`default_threads`].
pub const MAX_PACK_THREADS: u32 = 4;
