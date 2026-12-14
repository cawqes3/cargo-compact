//! Lightweight `build.rs` hook for projects adding `cargo-compact` as a
//! `[build-dependencies]` entry.
//!
//! Call [`autostart`] from your `build.rs` (`cargo_compact::autostart();`): it
//! adds zero bytes to your final binary, emits a single `cargo:warning` if the
//! CLI isn't installed yet, and otherwise detaches a background compactor after
//! the build finishes.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Spawn a detached background compactor for the current Cargo build.
///
/// Safe no-op when `CARGO_COMPACT_DISABLE`, `CI`, or the `cargo` shim
/// (`CARGO_COMPACT_SHIM_DEPTH`) is already active. Never fails the build.
pub fn autostart() {
    for var in [
        "CARGO_COMPACT_DISABLE",
        "CARGO_COMPACT_SHIM_DEPTH",
        "CI",
        "CARGO_COMPACT_SHARED",
        "CARGO_COMPACT_STORE",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    if is_disabled() {
        return;
    }

    let Some(target_dir) = resolve_target_dir() else {
        return;
    };

    let Some(exe) = find_exe(&target_dir).or_else(on_path) else {
        println!(
            "cargo:warning=cargo-compact: binary not found — run `cargo install cargo-compact` to enable background compaction"
        );
        return;
    };

    let mut cmd = Command::new(&exe);
    cmd.args(["daemon", "--detach", "--idle", "0", "--target-dir"])
        .arg(&target_dir);
    if crate::store::shared_enabled() {
        cmd.arg("--shared");
    }
    match (shim_installed(&exe), parent_pid()) {
        (true, Some(pid)) => {
            cmd.arg("--swap").arg("--wait-pid").arg(pid.to_string());
        }
        (false, Some(pid)) => {
            cmd.arg("--wait-pid").arg(pid.to_string());
        }
        (_, None) => {}
    }

    if let Err(e) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        println!("cargo:warning=cargo-compact: daemon spawn skipped ({e})");
    }
}

fn is_disabled() -> bool {
    if std::env::var_os("CARGO_COMPACT_DISABLE").is_some()
        || std::env::var_os("CARGO_COMPACT_SHIM_DEPTH").is_some()
    {
        return true;
    }
    std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0" && v != "false")
}

fn resolve_target_dir() -> Option<PathBuf> {
    if let Some(out) = std::env::var_os("OUT_DIR")
        && let Some(dir) = Path::new(&out).ancestors().nth(4)
    {
        return Some(dir.to_path_buf());
    }
    std::env::var_os("CARGO_TARGET_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn exe_name() -> &'static str {
    if cfg!(windows) {
        "cargo-compact.exe"
    } else {
        "cargo-compact"
    }
}

fn find_exe(target_dir: &Path) -> Option<PathBuf> {
    let profile = std::env::var_os("PROFILE")?;
    let cand = target_dir.join(profile).join(exe_name());
    cand.is_file().then_some(cand)
}

fn on_path() -> Option<PathBuf> {
    let name = exe_name();
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn shim_installed(exe: &Path) -> bool {
    if std::env::var_os("CARGO_COMPACT_SWAP").is_some() {
        return true;
    }
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    let me = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let shim = if cfg!(windows) { "cargo.exe" } else { "cargo" };
    std::env::split_paths(&path)
        .map(|d| d.join(shim))
        .find(|p| p.is_file())
        .and_then(|p| p.canonicalize().ok())
        .is_some_and(|hit| {
            hit == me
                || hit
                    .file_stem()
                    .is_some_and(|s| s == "cargo-compact" || s == "cargo_compact")
        })
}

#[cfg(unix)]
fn parent_pid() -> Option<u32> {
    unsafe extern "C" {
        fn getppid() -> i32;
    }
    // SAFETY: `getppid(2)` has no preconditions and cannot fail.
    let pid = unsafe { getppid() };
    (pid > 1).then_some(pid as u32)
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}
