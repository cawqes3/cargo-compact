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
    println!("cargo:rerun-if-env-changed=CARGO_COMPACT_SHIM_DEPTH");
    println!("cargo:rerun-if-env-changed=CI");

    if is_disabled() || !enabled() {
        return;
    }

    let Some(target_dir) = target_dir() else {
        return;
    };
    // A library dependency never builds this crate's binary, so the usual case
    // is a copy installed on PATH by `cargo install cargo-compact`. Local target
    // dirs are checked first for the case where it is built as a workspace bin.
    let Some(exe) = find_exe(&target_dir).or_else(on_path) else {
        println!(
            "cargo:warning=cargo-compact: binary not found — run `cargo install cargo-compact` to enable background compaction"
        );
        return;
    };

    // Best effort: a missing binary or read-only target must not fail the build.
    //
    // `--idle 0` — the daemon's default idle threshold is 900 s, and a one-shot
    // daemon that finds the tree busy simply exits. A build script runs at the
    // *end* of a build, so the tree was touched microseconds ago and every
    // autostart was skipped. Measured: the detached child lived ~5 ms and
    // archived nothing, which is why a 578 MB target/ never shrank. The daemon
    // still waits for the tree to settle before touching it.
    //
    // Deliberately no `--swap`. A build script runs *inside* the build that
    // started it, so deleting target/ here removes files cargo is still waiting
    // on. Measured: the next build failed with `extern location for zstd does
    // not exist` and left two files behind. Deletion belongs after cargo exits,
    // which is exactly what the `cargo` shim does.
    //
    // `target/<profile>.tar.zst` is the archive location used before the
    // `.cargo-compact/target.ccar` format. It is never read again, so it is a
    // pure leak; if one is lying around it is removed after a successful pack.
    let legacy = {
        let profile = std::env::var_os("PROFILE").unwrap_or_default();
        let mut p = target_dir.clone();
        p.push(format!("{}.tar.zst", profile.to_string_lossy()));
        p
    };

    // `--wait-pid` with cargo's own pid is what makes deletion safe here: this
    // script runs *inside* the build, so the daemon blocks until cargo exits,
    // then packs and swaps. That reclaim is the difference between archiving
    // 94 MB next to the tree and actually freeing it — measured: without the
    // wait, deleting here broke the next build with `extern location for zstd
    // does not exist`.
    let mut cmd = Command::new(&exe);
    cmd.args(["daemon", "--detach", "--idle", "0", "--target-dir"])
        .arg(&target_dir);
    if shared_enabled() {
        cmd.arg("--shared");
    }
    // Deletion needs two things at once: something that will put the tree back
    // (the shim shadowing `cargo` on PATH) and proof that this build has exited
    // (`--wait-pid` against cargo's own pid). Either one missing turns a reclaim
    // into an anonymous tree that the next ordinary `cargo build` compiles cold,
    // which is the exact failure this crate exists to avoid. Without both, the
    // daemon still archives; it just leaves target/ in place.
    match (shim_installed(&exe), parent_pid()) {
        (true, Some(pid)) => {
            cmd.arg("--swap").arg("--wait-pid").arg(pid.to_string());
        }
        (true, None) => {
            eprintln!(
                "cargo-compact: cannot resolve the parent pid; target/ archived but not reclaimed"
            );
        }
        (false, Some(pid)) => {
            cmd.arg("--wait-pid").arg(pid.to_string());
        }
        (false, None) => {}
    }
    if let Err(e) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        eprintln!("cargo-compact: daemon spawn failed (non-fatal): {e}");
    } else if legacy.is_file() {
        // The daemon is the only writer of the old layout, and it just started.
        // Removing the stale archive here is safe: the new format does not read
        // it, and leaving it defeats the point of compacting at all.
        if let Err(e) = std::fs::remove_file(&legacy) {
            eprintln!(
                "cargo-compact: could not remove stale {}: {e}",
                legacy.display()
            );
        }
    }
}

/// Is the `cargo` that will run next actually our shim?
///
/// The shim is installed by placing a `cargo` symlink to this binary earlier on
/// PATH than the real toolchain. Checked rather than assumed: deleting a tree
/// that nothing will restore is the one mistake this crate must never make by
/// default. An explicit `CARGO_COMPACT_SWAP=1` overrides the detection.
fn shim_installed(exe: &Path) -> bool {
    if std::env::var_os("CARGO_COMPACT_SWAP").is_some() {
        return true;
    }
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    // `current_exe()` inside a build script is the build-script binary, not the
    // compactor, so identity has to come from the path already resolved above.
    let me = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    // The shim is named `cargo`, not `cargo-compact`: it works by shadowing.
    let shim = if exe_name() == "cargo-compact.exe" {
        "cargo.exe"
    } else {
        "cargo"
    };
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

/// Parent process ID on Unix (`getppid(2)` works on both Linux and macOS).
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

fn is_disabled() -> bool {
    if std::env::var_os("CARGO_COMPACT_DISABLE").is_some()
        || std::env::var_os("CARGO_COMPACT_SHIM_DEPTH").is_some()
    {
        return true;
    }
    std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0" && v != "false")
}

fn shared_enabled() -> bool {
    if std::env::var_os("CARGO_COMPACT_STORE").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    std::env::var_os("CARGO_COMPACT_SHARED")
        .is_some_and(|v| !v.is_empty() && v != "0" && v != "false")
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
