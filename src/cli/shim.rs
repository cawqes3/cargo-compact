//! `cargo` shim: auto-restore before a build and detached `--swap` reclaim after.

use super::commands::fail;
use cargo_compact::*;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

const CANT_EXEC: u8 = 127;
const EXIT_CLAMP: i32 = 255;
const REAL_CARGO: &str = "CARGO_COMPACT_REAL_CARGO";
const SHIM_DEPTH: &str = "CARGO_COMPACT_SHIM_DEPTH";
const MAX_SHIM_DEPTH: u32 = 3;

fn shim_depth() -> u32 {
    parse_depth(std::env::var(SHIM_DEPTH).ok().as_deref())
}

fn parse_depth(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.parse().ok()).unwrap_or(0)
}

fn recursion_exceeded(depth: u32) -> bool {
    depth >= MAX_SHIM_DEPTH
}

pub fn shim(rest: impl Iterator<Item = String>) -> ExitCode {
    let rest: Vec<String> = rest.collect();
    let depth = shim_depth();
    if recursion_exceeded(depth) {
        eprintln!(
            "cargo-compact: shim recursion ({depth} levels); is a cargo-compact copy installed as `cargo`?"
        );
        return ExitCode::from(CANT_EXEC);
    }
    let cargo = match real_cargo() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let sub = rest
        .iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('+') && !a.starts_with('-'))
        .unwrap_or("");
    if !matches!(
        sub,
        "b" | "build"
            | "c"
            | "check"
            | "r"
            | "run"
            | "t"
            | "test"
            | "bench"
            | "d"
            | "doc"
            | "clippy"
            | "nextest"
            | "fix"
            | "rustc"
            | "miri"
    ) {
        return exec(&cargo, &rest, None, false, None);
    }
    let requested = rest
        .iter()
        .take_while(|a| !a.starts_with('-'))
        .find_map(|a| a.strip_prefix('+'))
        .filter(|t| {
            !t.is_empty()
                && t.len() <= 64
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
        });
    let target = target_dir_for(&cargo, &rest);
    let active = target.as_deref().and_then(|t| acquire_active_guard(t).ok());
    if let Some(t) = target.as_deref() {
        restore_if_needed(t, requested, &rest);
    }
    exec(&cargo, &rest, target.as_deref(), true, active)
}

fn real_cargo() -> std::io::Result<PathBuf> {
    if let Some(real) = std::env::var_os(REAL_CARGO) {
        let real = PathBuf::from(real);
        if !is_compactor(&real) {
            return Ok(real);
        }
    }
    let me = std::env::current_exe().ok();
    let me_id = me.as_deref().and_then(same_file_id);
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in ["cargo", "cargo.exe"] {
                let cand = dir.join(name);
                if !cand.is_file() {
                    continue;
                }
                let same = match (me_id, same_file_id(&cand)) {
                    (Some(a), Some(b)) => a == b,
                    _ => me.as_deref() == Some(cand.as_path()),
                };
                if same || is_compactor(&cand) {
                    continue;
                }
                return Ok(cand);
            }
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "no cargo on PATH",
    ))
}

fn is_compactor(p: &Path) -> bool {
    if let Ok(real) = std::fs::canonicalize(p)
        && real
            .file_stem()
            .is_some_and(|s| s == "cargo-compact" || s == "cargo_compact")
    {
        return true;
    }
    match Command::new(p)
        .arg("--version")
        .env("CARGO_COMPACT_PROBE", "1")
        .output()
    {
        Ok(o) => String::from_utf8_lossy(&o.stdout).contains("cargo-compact"),
        Err(_) => false,
    }
}

fn same_file_id(p: &Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        use std::time::UNIX_EPOCH;
        let t = m
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos() as u64;
        Some((m.len(), t))
    }
}

fn target_dir_for(cargo: &Path, rest: &[String]) -> Option<PathBuf> {
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if a == "--target-dir" {
            return it.next().map(PathBuf::from);
        }
        if let Some(v) = a.strip_prefix("--target-dir=") {
            return Some(PathBuf::from(v));
        }
    }
    if let Some(v) = std::env::var_os("CARGO_TARGET_DIR") {
        return Some(PathBuf::from(v));
    }
    if let Some(root) = workspace_root(cargo) {
        return Some(root.join("target"));
    }
    let cwd = std::env::current_dir().ok()?;
    let mut cur = Some(cwd.as_path());
    while let Some(d) = cur {
        if d.join("Cargo.toml").is_file() {
            return Some(d.join("target"));
        }
        cur = d.parent();
    }
    None
}

fn workspace_root(cargo: &Path) -> Option<PathBuf> {
    let out = Command::new(cargo)
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let manifest = text.lines().next()?.trim();
    Path::new(manifest).parent().map(Path::to_path_buf)
}

fn disabled() -> bool {
    std::env::var_os("CARGO_COMPACT_DISABLE").is_some()
}

fn rest_has_quiet(rest: &[String]) -> bool {
    rest.iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "-q" || a == "--quiet")
}

fn restore_if_needed(t: &Path, requested: Option<&str>, rest: &[String]) {
    if disabled() || std::env::var_os("CARGO_COMPACT_NO_RESTORE").is_some() {
        return;
    }
    if !has_archive(t) {
        return;
    }
    if !toolchain_matches(t, requested) {
        eprintln!("cargo-compact: archive built by a different rustc; not restoring (cold build)");
        return;
    }
    let quiet = std::env::var_os("CARGO_COMPACT_QUIET").is_some() || rest_has_quiet(rest);
    let t0 = std::time::Instant::now();
    let res = unpack_with_hints(
        t,
        || {
            if !quiet {
                eprintln!(
                    "cargo-compact: waiting for background pack on {}...",
                    t.display()
                );
            }
        },
        |plan| {
            if !quiet {
                eprintln!(
                    "cargo-compact: unpacking {} ({} files) into {}...",
                    format_bytes(plan.bytes),
                    plan.files,
                    t.display()
                );
            }
        },
    );
    match res {
        Ok(plan) => {
            if plan.files > 0 && !quiet {
                eprintln!(
                    "cargo-compact: unpacked {} ({} files) in {}",
                    format_bytes(plan.bytes),
                    plan.files,
                    format_duration(t0.elapsed())
                );
            }
        }
        Err(e) => eprintln!("cargo-compact: restore skipped ({e})"),
    }
}

fn dir_has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

fn exec(
    cargo: &Path,
    rest: &[String],
    target: Option<&Path>,
    reclaim: bool,
    active: Option<ActiveGuard>,
) -> ExitCode {
    let mut cmd = Command::new(cargo);
    cmd.args(rest);
    cmd.env(REAL_CARGO, cargo);
    cmd.env(SHIM_DEPTH, (shim_depth() + 1).to_string());
    let status = match cmd.status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cargo-compact: cannot run {}: {e}", cargo.display());
            return ExitCode::from(CANT_EXEC);
        }
    };
    drop(active);
    if reclaim
        && let Some(t) = target
        && t.is_dir()
        && dir_has_entries(t)
    {
        spawn_reclaim(t);
    }
    ExitCode::from(status.code().unwrap_or(1).clamp(0, EXIT_CLAMP) as u8)
}

/// Wait this long after the last build activity before deleting `target/`.
/// Reclaiming immediately makes the next build pay a full restore, which costs
/// seconds per GiB and was measured at 7.4x slower builds (BLOCKERS.md #1).
const DEFAULT_RECLAIM_IDLE_SECS: u64 = 1800;

fn spawn_idle_secs() -> u64 {
    std::env::var("CARGO_COMPACT_IDLE")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_RECLAIM_IDLE_SECS)
}

fn spawn_reclaim(t: &Path) {
    if disabled() || std::env::var_os("CARGO_COMPACT_NO_RECLAIM").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let idle = spawn_idle_secs().to_string();
    let mut cmd = Command::new(exe);
    cmd.args(["daemon", "--detach", "--idle", &idle, "--swap"]);
    if store::shared_enabled() {
        cmd.arg("--shared");
    }
    let spawned = cmd
        .arg("--target-dir")
        .arg(t)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(e) = spawned {
        eprintln!("cargo-compact: could not start reclaim: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recursion_is_refused_only_at_the_cap() {
        assert!(!recursion_exceeded(0));
        assert!(!recursion_exceeded(MAX_SHIM_DEPTH - 1));
        assert!(recursion_exceeded(MAX_SHIM_DEPTH));
        assert!(recursion_exceeded(MAX_SHIM_DEPTH + 1));
    }

    #[test]
    fn an_unreadable_depth_counts_as_the_first_hop() {
        assert_eq!(parse_depth(None), 0);
        assert_eq!(parse_depth(Some("")), 0);
        assert_eq!(parse_depth(Some("not a number")), 0);
        assert_eq!(parse_depth(Some("-1")), 0);
        assert_eq!(parse_depth(Some("2")), 2);
    }
}
