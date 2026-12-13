//! Auto-start of the compactor daemon when a project depends on this crate.
//!
//! Running is the default: the point of the crate is a build that compacts
//! without anyone remembering to. A quiet, best-effort daemon spawn costs one
//! process launch and nothing else, so it is on unless switched off.
//!
//!   CARGO_COMPACT_DISABLE=1 cargo build   # one build, off
//!   cargo add cargo-compact --no-default-features   # permanently off
//!
//! The spawn never fails the build, and this script never touches the target
//! directory itself; it only asks the installed binary to.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_COMPACT_DISABLE");
    println!("cargo:rerun-if-env-changed=CARGO_COMPACT_AUTOSTART");

    if std::env::var_os("CARGO_COMPACT_DISABLE").is_some() || !enabled() {
        return;
    }

    let Some(target_dir) = target_dir() else { return };
    // A library dependency never builds this crate's binary, so the usual case
    // is a copy installed on PATH by `cargo install cargo-compact`. Local target
    // dirs are checked first for the case where it is built as a workspace bin.
    let Some(exe) = find_exe(&target_dir).or_else(on_path) else {
        eprintln!("cargo-compact: not installed; skipping autostart (cargo install cargo-compact)");
        return;
    };

    // Best effort: a missing binary or read-only target must not fail the build.
    //
    // Deliberately no `--swap`. Deleting the tree turns every later build into
    // a cold build: measured on ripgrep over 12 commits, `--swap` averaged
    // 9.9 s per build against 1.35 s for stock cargo, a 7.4x regression. The
    // archive is cheap to maintain in place (pack adds ~644 ms and the tree
    // stays warm), so autostart only ever archives. Reclaiming the tree is an
    // explicit choice: `cargo compact pack --swap`.
    if let Err(e) = Command::new(exe)
        .args(["daemon", "--detach", "--target-dir"])
        .arg(&target_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        eprintln!("cargo-compact: daemon spawn failed (non-fatal): {e}");
    }
}

/// On unless the crate was pulled in with `default-features = false`.
fn enabled() -> bool {
    std::env::var_os("CARGO_FEATURE_AUTOSTART").is_some()
}

/// OUT_DIR is `<target>/<profile>/build/<pkg>-<hash>/out`, so the target dir
/// sits four levels up. Only that layout is trusted; anything else is skipped
/// rather than guessed at.
fn target_dir() -> Option<PathBuf> {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR")?);
    out_dir.ancestors().nth(4).map(Path::to_path_buf)
}

fn find_exe(target_dir: &std::path::Path) -> Option<PathBuf> {
    let profile = std::env::var_os("PROFILE")?;
    let cand = target_dir.join(profile).join(exe_name());
    cand.is_file().then_some(cand)
}

/// Look for the binary on `PATH`, which is where `cargo install` puts it.
fn on_path() -> Option<PathBuf> {
    let name = exe_name();
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Ask the toolchain what executables are called here, instead of assuming the
/// `.exe` suffix. `EXE_SUFFIX` is set by cargo for the target being built, so a
/// cross build gets the host's suffix rather than a guess from the host OS.
fn exe_name() -> &'static str {
    let suffix = option_env!("EXE_SUFFIX").unwrap_or("");
    match suffix {
        ".exe" => "cargo-compact.exe",
        _ => "cargo-compact",
    }
}
