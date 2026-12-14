//! Core of cargo-compact: sweep stale build units, then archive idle trees.
//!
//! The only dependency is `zstd`, used to compress one frame per file so an
//! unchanged file's bytes can be copied into a new archive without recompression.
//! No clap, no toml, no serde: the two text formats read here (Cargo.lock and a
//! Cargo config file) are line-oriented and tiny.

pub mod archive;
mod artifact;
pub mod cargo_config;
mod compress;
pub mod extract;
pub mod format;
mod level;
mod lockfile;
mod packer;
mod paths;
mod sweep;

pub use artifact::artifact_stem;
pub use extract::{extract_all, extract_file};
pub use level::Level;
pub use lockfile::{Lock, acquire_lock, acquire_write};
pub use packer::{ARCHIVE_DIR, ARCHIVE_NAME, archive_path, pack, toolchain_matches, unpack};
pub use paths::{default_threads, find_target_dir, idle_for, profile_dir};
pub use sweep::{lock_names, normalize_crate_name, sweep};

/// Name of the single-instance lock file inside the target dir.
pub const LOCK_FILE: &str = ".cargo-compact.lock";
/// Name of the idle-stamp file inside the target dir.
pub const STAMP_FILE: &str = ".cargo-compact.stamp";
/// Maximum supported zstd level, used for clamping in [`Level`].
pub const MAX_ZSTD_LEVEL: u8 = 22;

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub scanned: u64,
    pub removed_files: u64,
    pub removed_bytes: u64,
    pub kept_files: u64,
    pub packed_bytes: Option<u64>,
    /// Why the run did nothing. `&'static str` because every reason is a fixed
    /// literal, so reporting one never allocates.
    pub skipped_reason: Option<&'static str>,
}

impl Report {
    pub fn json(&self) -> String {
        let skipped = match self.skipped_reason {
            Some(s) => format!("\"{}\"", escape(s)),
            None => "null".into(),
        };
        format!(
            "{{\"scanned\":{},\"removed_files\":{},\"removed_bytes\":{},\"kept_files\":{},\"packed_bytes\":{},\"skipped\":{}}}",
            self.scanned,
            self.removed_files,
            self.removed_bytes,
            self.kept_files,
            self.packed_bytes
                .map(|b| b.to_string())
                .unwrap_or_else(|| "null".into()),
            skipped
        )
    }
}

/// Escape a string for embedding inside a JSON string literal.
pub fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
