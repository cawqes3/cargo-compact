//! Shared content-addressed blob store (`v2`) for multi-worktree deduplication.
//!
//! Each worktree keeps a lightweight `.ccidx` index in `.cargo-compact/`, while
//! compressed zstd blobs live in a shared cache keyed by 128-bit content hash
//! and uncompressed byte length. Across 10+ parallel agent worktrees, identical
//! dependency artifacts are compressed once and shared on disk.

pub mod gc;
pub mod locks;
pub mod pack;
pub mod unpack;

pub use gc::{GcStats, gc_store};
pub use locks::max_packers;
pub use pack::pack_shared;
pub use unpack::unpack_shared;

use crate::format;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Guard that deletes a temporary file if dropped before [`TempGuard::disarm`].
pub(crate) struct TempGuard(pub(crate) PathBuf);

impl TempGuard {
    pub(crate) fn disarm(&mut self) {
        self.0 = PathBuf::new();
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

/// Default shared store directory (`$CARGO_COMPACT_STORE`, else OS cache dir).
pub fn default_store_dir() -> Option<PathBuf> {
    if let Some(p) = non_empty_env("CARGO_COMPACT_STORE") {
        return Some(PathBuf::from(p));
    }
    #[cfg(unix)]
    {
        if let Some(xdg) = non_empty_env("XDG_CACHE_HOME") {
            return Some(PathBuf::from(xdg).join("cargo-compact"));
        }
        non_empty_env("HOME").map(|h| PathBuf::from(h).join(".cache").join("cargo-compact"))
    }
    #[cfg(not(unix))]
    {
        if let Some(local) = non_empty_env("LOCALAPPDATA") {
            return Some(PathBuf::from(local).join("cargo-compact"));
        }
        non_empty_env("USERPROFILE").map(|h| PathBuf::from(h).join(".cache").join("cargo-compact"))
    }
}

/// True when shared CAS mode is enabled via `CARGO_COMPACT_STORE` or `CARGO_COMPACT_SHARED`.
pub fn shared_enabled() -> bool {
    if non_empty_env("CARGO_COMPACT_STORE").is_some() {
        return true;
    }
    non_empty_env("CARGO_COMPACT_SHARED").is_some_and(|v| v != "0" && v != "false")
}

fn non_empty_env(key: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(key).filter(|v| !v.is_empty())
}

/// Filename of a content-addressed blob inside its shard directory.
pub fn blob_filename(hi: u64, lo: u64, raw_len: u64) -> String {
    format!("{hi:016x}{lo:016x}-{raw_len}.zst")
}

/// Full path of a content-addressed blob inside `store`.
pub fn blob_path(store: &Path, hi: u64, lo: u64, raw_len: u64) -> PathBuf {
    let prefix = format!("{:02x}", (hi >> 56) as u8);
    store
        .join("blobs")
        .join(prefix)
        .join(blob_filename(hi, lo, raw_len))
}

/// Ref file inside `store/refs/` pointing back to an index file so `gc` knows
/// which worktrees still reference blobs.
pub(crate) fn ref_path(store: &Path, idx_path: &Path) -> PathBuf {
    let (lo, hi) = format::hash128(idx_path.to_string_lossy().as_bytes());
    store.join("refs").join(format!("{hi:016x}{lo:016x}.ref"))
}

/// Atomically write `bytes` to `path` via a sibling temp file + `sync_all` + rename.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut guard = TempGuard(tmp.clone());
    let mut f = File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    guard.disarm();
    Ok(())
}
