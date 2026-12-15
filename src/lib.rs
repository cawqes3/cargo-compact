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
mod hook;
mod level;
mod lockfile;
mod packer;
pub mod paths;
pub mod store;
mod sweep;

pub use artifact::artifact_stem;
pub use extract::{RestorePlan, extract_all, extract_all_with_progress, extract_file};
pub use hook::autostart;
pub use level::Level;
pub use lockfile::{
    ActiveGuard, ActiveProbe, Lock, acquire_active_guard, acquire_daemon_lock, acquire_lock,
    acquire_write, acquire_write_or_skip, acquire_write_or_skip_with,
};
pub use packer::{
    ARCHIVE_DIR, ARCHIVE_NAME, active_lock_path, archive_path, daemon_lock_path, has_archive,
    index_path, lock_path, log_path, pack, store_pointer_path, toolchain_matches, unpack,
    unpack_with_hints,
};
pub use paths::{default_threads, default_unpack_threads, find_target_dir, idle_for, profile_dir};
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

/// Format a byte count into human-readable binary units (`B`, `KiB`, `MiB`, `GiB`).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.0} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Format a duration concisely (`ms` under 1s, `s` at 1s and above).
pub fn format_duration(d: std::time::Duration) -> String {
    let secs = d.as_secs_f64();
    if secs >= 1.0 {
        format!("{secs:.2}s")
    } else {
        format!("{:.0} ms", secs * 1000.0)
    }
}
