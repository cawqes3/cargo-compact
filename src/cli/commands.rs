//! Command implementations.

use super::args::{Args, Flags};
use super::config::config_cmd;
use cargo_compact::*;
use std::path::Path;
use std::process::Command;
use std::process::ExitCode;

const MIB: f64 = 1024.0 * 1024.0;

/// Shell convention for "the command could not be executed". Reported when the
/// real `cargo` cannot be spawned, so a wrapper never looks like a build error.
const CANT_EXEC: u8 = 127;

/// Exit statuses are bytes; anything a process reports above this is clipped.
const EXIT_CLAMP: i32 = 255;
/// Default seconds a tree must be untouched before the daemon acts.
const DEFAULT_IDLE_SECS: u64 = 900;

pub fn run(cmd: &str, t: &Path, profile: &str, a: &Args, f: &Flags) -> ExitCode {
    match cmd {
        "sweep" => sweep_cmd(t, profile, f),
        "pack" => pack_cmd(t, profile, a, f),
        "unpack" => unpack_cmd(t, profile, f),
        "daemon" => daemon_cmd(t, profile, a, f),
        "doctor" => doctor_cmd(t, profile, f),
        "config" => config_cmd(t, f),
        other => {
            eprintln!("cargo-compact: unknown command {other} (try --help)");
            ExitCode::from(2)
        }
    }
}

/// If the requested profile is absent, fall back to another that has either a
/// live dir or an archive. Post-`--swap` there is only an archive, so both
/// count. One archive covers every profile inside a target dir, so the archive
/// alone does not tell which profile it holds; it keeps the requested name from
/// falling back to a profile that is not present at all.
pub fn resolve_profile(t: &Path, requested: &str) -> String {
    let present = |name: &str| t.join(profile_dir(name)).is_dir() || archive_path(t).is_file();
    if present(requested) {
        return requested.to_string();
    }
    for cand in ["release", "debug"] {
        if present(cand) {
            let name = if cand == "debug" { "dev" } else { cand };
            eprintln!("cargo-compact: profile '{requested}' absent; using '{name}'");
            return name.to_string();
        }
    }
    requested.to_string()
}

fn report(rep: &Report, f: &Flags) {
    if f.json() {
        println!("{}", rep.json());
    } else if !f.quiet() {
        match &rep.skipped_reason {
            Some(r) => eprintln!("cargo-compact: skipped ({r})"),
            None => println!(
                "swept {} files, removed {} ({:.1} MiB), kept {}",
                rep.scanned,
                rep.removed_files,
                rep.removed_bytes as f64 / MIB,
                rep.kept_files
            ),
        }
    }
}

fn sweep_cmd(t: &Path, profile: &str, f: &Flags) -> ExitCode {
    // Sweep deletes from the same tree the packer archives. Without the lock a
    // standalone sweep can remove an artifact while a pack is reading it, which
    // fails the pack after it has already compressed most of the tree. The
    // daemon calls both under one lock already; this is the manual path.
    let _lock = match acquire_lock(t) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cargo-compact: busy ({e})");
            return ExitCode::from(75);
        }
    };
    report(&sweep(t, profile, f.dry_run()), f);
    ExitCode::SUCCESS
}

fn pack_cmd(t: &Path, _profile: &str, a: &Args, f: &Flags) -> ExitCode {
    let _lock = match acquire_lock(t) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cargo-compact: busy ({e})");
            return ExitCode::from(75);
        }
    };
    let out = archive_path(t);
    if f.dry_run() {
        println!("would pack {} -> {}", t.display(), out.display());
        return ExitCode::SUCCESS;
    }
    let threads = a.threads.unwrap_or_else(default_threads);
    match pack(t, a.level.unwrap_or_default(), threads, f.swap()) {
        Ok(s) => {
            if f.json() {
                println!(
                    "{{\"files\":{},\"dirs\":{},\"reused\":{},\"recompressed\":{},\"unsupported\":{},\"packed_bytes\":{}}}",
                    s.files, s.dirs, s.reused, s.recompressed, s.unsupported, s.archive_bytes
                );
            } else if !f.quiet() {
                let removed = if f.swap() { "; target/ removed" } else { "" };
                println!(
                    "packed {} -> {} ({:.1} MiB): {} files, {} reused, {} recompressed{removed}",
                    t.display(),
                    out.display(),
                    s.archive_bytes as f64 / MIB,
                    s.files,
                    s.reused,
                    s.recompressed
                );
                if s.unsupported > 0 {
                    println!(
                        "warning: {} entries (symlinks or special files) were not archived",
                        s.unsupported
                    );
                }
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn unpack_cmd(t: &Path, _profile: &str, f: &Flags) -> ExitCode {
    let archive = archive_path(t);
    if f.dry_run() {
        println!("would unpack {} into {}", archive.display(), t.display());
        return ExitCode::SUCCESS;
    }
    match unpack(t) {
        // `unpack` returns the number of files written, not a byte count.
        // Formatting it as MiB reported "0.0 MiB" after a full restore and made
        // a successful unpack look like it did nothing.
        Ok(files) => {
            if !f.quiet() && !f.json() {
                // `unpack` skips files that are already current, so a tree that
                // was never deleted reports zero. Saying "0 files" reads as a
                // failure; what is true is that every file was already there.
                let what = if files == 0 {
                    "already current".to_string()
                } else {
                    format!("{files} files")
                };
                println!("unpacked {} -> {} ({what})", archive.display(), t.display());
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn doctor_cmd(t: &Path, profile: &str, f: &Flags) -> ExitCode {
    let deps = t.join(profile_dir(profile)).join("deps");
    let n = std::fs::read_dir(&deps).map(|d| d.count()).unwrap_or(0);
    let archive = archive_path(t);
    // Compression is in-process and always available, so the useful questions
    // are "is there an archive" and "how big is it", not "is tar installed".
    // Only a regular file counts: a directory at that path is not an archive
    // the packer will ever read, so reporting its size would be a lie.
    let stored = std::fs::metadata(&archive)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len());
    let stored_json = stored
        .map(|b| b.to_string())
        .unwrap_or_else(|| "null".into());
    if f.json() {
        println!(
            "{{\"target_dir\":\"{}\",\"profile\":\"{}\",\"deps_files\":{},\"archive\":\"{}\",\"archive_bytes\":{},\"threads\":{}}}",
            escape_path(t),
            profile,
            n,
            escape_path(&archive),
            stored_json,
            default_threads()
        );
    } else {
        println!("target dir : {}", t.display());
        println!("profile    : {profile}");
        println!("deps files : {n}");
        match stored {
            Some(b) => println!(
                "archive    : {} ({:.1} MiB)",
                archive.display(),
                b as f64 / MIB
            ),
            None => println!("archive    : none yet at {}", archive.display()),
        }
        println!("pack threads: {}", default_threads());
    }
    ExitCode::SUCCESS
}

fn daemon_cmd(t: &Path, profile: &str, a: &Args, f: &Flags) -> ExitCode {
    let idle = std::time::Duration::from_secs(a.idle.unwrap_or(DEFAULT_IDLE_SECS));
    if f.detach() {
        return detach(t, profile, a, idle, f);
    }
    // Refuse a second daemon for the same tree. This lock is held for the
    // daemon's whole life, including the waits below, so it also keeps two
    // daemons from queueing up behind one another.
    let _lock = match acquire_lock(t) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            if !f.quiet() {
                eprintln!("cargo-compact: daemon already running for {}", t.display());
            }
            return ExitCode::SUCCESS;
        }
        Err(e) => return fail(e),
    };
    if !f.quiet() {
        let mode = if f.watch() { "watch" } else { "one-shot" };
        eprintln!(
            "cargo-compact: daemon on {} (idle {}s, {mode} mode)",
            t.display(),
            idle.as_secs()
        );
    }
    // `--dry-run` means nothing may be changed. The daemon is the one command
    // that can delete the tree, so it is the one command that must honour this
    // before waiting, sweeping, or packing.
    if f.dry_run() {
        if !f.quiet() {
            eprintln!(
                "cargo-compact: dry run; would pack{}{} for {}",
                if f.swap() { " and swap" } else { "" },
                a.wait_pid
                    .map(|p| format!(" after pid {p}"))
                    .unwrap_or_default(),
                t.display()
            );
        }
        return ExitCode::SUCCESS;
    }
    // The build that spawned us is still running. Waiting for it to exit is
    // what makes plain `cargo build` able to reclaim safely: deleting while the
    // parent links removes artifacts it is still waiting on (measured as
    // `extern location for zstd does not exist`).
    if let Some(pid) = a.wait_pid
        && !wait_for_exit(pid)
    {
        if !f.quiet() {
            eprintln!("cargo-compact: build {pid} did not finish; leaving the tree alone");
        }
        return ExitCode::SUCCESS;
    }
    if !wait_idle(t, profile, idle, f) {
        return ExitCode::SUCCESS;
    }
    let rep = sweep(t, profile, false);
    if rep.removed_files > 0 && !f.quiet() {
        eprintln!(
            "cargo-compact: swept {} files ({:.1} MiB)",
            rep.removed_files,
            rep.removed_bytes as f64 / MIB
        );
    }
    // Compression is in-process, so no external tools are needed. Repacking is
    // allowed on an existing archive: that is the incremental path, and gating
    // on `!exists()` meant an automatically started daemon compacted once ever.
    //
    // `swap` is the caller's choice, not ours. Passing `false` here archived
    // the tree and then left every uncompacted byte on disk, which is the one
    // thing this tool is supposed to prevent. Deleting is safe at this point
    // because `wait_idle` above has already established that no build is
    // touching the tree, and `pack` re-verifies the archive before deleting.
    let threads = a.threads.unwrap_or_else(default_threads);
    if let Err(e) = pack(t, a.level.unwrap_or_default(), threads, f.swap()) {
        eprintln!("cargo-compact: pack failed: {e}");
    }
    ExitCode::SUCCESS
}

/// `ESRCH` from POSIX: the only errno that proves a pid is gone.
const ESRCH: i32 = 3;

/// Block until `pid` is gone. Returns false if it outlives the wait budget.
///
/// `kill(pid, 0)` is the only portable-enough existence probe without pulling
/// in a process crate: signal 0 performs the permission and existence checks
/// and delivers nothing.
///
/// Only `ESRCH` proves the process is gone. `EPERM` means it exists but belongs
/// to another user, and any other errno is inconclusive. Treating those as
/// "finished" would delete the tree while cargo is still linking it, which is
/// the failure this wait exists to prevent.
#[cfg(unix)]
fn wait_for_exit(pid: u32) -> bool {
    let deadline = std::time::Instant::now() + WAIT_BUDGET;
    loop {
        // SAFETY: signal 0 is a pure existence probe; it has no side effects.
        if unsafe { libc_kill(pid as i32, 0) } != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if errno == Some(ESRCH) {
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(unix)]
unsafe extern "C" {
    /// `kill(2)`. Declared here rather than adding a dependency for one call.
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[cfg(not(unix))]
fn wait_for_exit(_pid: u32) -> bool {
    // Without a cheap existence probe, do not wait: the settle check still
    // prevents acting on a busy tree.
    true
}

/// How long to wait for the spawning build to finish before giving up. A build
/// that outlives this is left alone; the next build reclaims.
const WAIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(600);

/// How long a one-shot daemon waits for the tree to settle before giving up.
/// A build script runs at the very end of a build, so the tree is guaranteed to
/// look busy at spawn time; without a settle window every autostart aborts.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(30);
const POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Return true once the tree is idle, false if one-shot and it never settles.
///
/// `idle` is the quiet period required after the last write. `idle = 0` means
/// "as soon as it is genuinely quiet", which still requires observing the same
/// mtime twice in a row: a build can be between two writes right now.
fn wait_idle(t: &Path, profile: &str, idle: std::time::Duration, f: &Flags) -> bool {
    let deadline = std::time::Instant::now() + if f.watch() { SETTLE * 40 } else { SETTLE };
    let quiet_for = idle.max(POLL * 2);
    loop {
        if idle_for(t, profile, quiet_for) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            if !f.quiet() {
                eprintln!(
                    "cargo-compact: tree still busy after {}s, skipping",
                    SETTLE.as_secs()
                );
            }
            return false;
        }
        std::thread::sleep(POLL);
    }
}

fn detach(t: &Path, profile: &str, a: &Args, idle: std::time::Duration, f: &Flags) -> ExitCode {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    let mut cmd = Command::new(exe);
    cmd.arg("daemon")
        .arg("--target-dir")
        .arg(t)
        .arg("--profile")
        .arg(profile)
        .arg("--idle")
        .arg(idle.as_secs().to_string());
    // The child does the packing, so the caller's caps have to travel with it.
    // Dropping them here silently turns `--threads 1` into the default.
    if let Some(threads) = a.threads {
        cmd.arg("--threads").arg(threads.to_string());
    }
    if let Some(level) = a.level {
        cmd.arg("--level").arg(level.get().to_string());
    }
    // The child is the one that waits and deletes, so it needs the pid too.
    if let Some(pid) = a.wait_pid {
        cmd.arg("--wait-pid").arg(pid.to_string());
    }
    if f.watch() {
        cmd.arg("--watch");
    }
    if f.quiet() {
        cmd.arg("--quiet");
    }
    // Same reason as threads and level: the child is the one that acts, so a
    // flag left behind here changes what the daemon does, not what was asked.
    if f.swap() {
        cmd.arg("--swap");
    }
    let spawned = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match spawned {
        Ok(_child) => {
            if !f.quiet() {
                eprintln!("cargo-compact: daemon detached for {}", t.display());
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn escape_path(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn fail(e: std::io::Error) -> ExitCode {
    eprintln!("cargo-compact: {e}");
    ExitCode::from(1)
}

// ---------------------------------------------------------------------------
// `run`: the cargo shim that makes deletion survivable.
//
// Deleting `target/` after a build is only acceptable if the next build gets it
// back without anyone typing anything. Restoring has to happen *before* cargo
// starts: cargo decides what is stale when it plans the graph, so a build
// script that restores mid-build is already too late to be reused (measured:
// 3 rustc invocations with and without a restore inside build.rs).
//
// The shim does the minimum: find the archive, put back what is missing, exec
// the real cargo. Restore is skipped entirely when the tree is already complete,
// so the common warm path costs one directory walk.
// ---------------------------------------------------------------------------

/// Env var naming the real cargo, set by the shim for its child processes so a
/// shim on PATH cannot recurse into itself.
const REAL_CARGO: &str = "CARGO_COMPACT_REAL_CARGO";

/// How many times this process has been re-entered as the shim.
///
/// Identity checks cannot be trusted across versions: an installed shim built
/// before `--version` existed reports "unknown flag" and is then mistaken for
/// cargo, which is how `run` used to exec itself until a timeout killed it.
/// The depth counter is inherited through the environment and requires no
/// cooperation from the other binary, so a stale shim still gets caught.
const SHIM_DEPTH: &str = "CARGO_COMPACT_SHIM_DEPTH";

/// Deeper than any legitimate stack: cargo never wraps itself more than once.
const MAX_SHIM_DEPTH: u32 = 3;

/// The current nesting depth of shim hand-offs.
///
/// A missing or unparsable value means "first hop": a child that cannot state
/// its depth is no reason to refuse a build, and the alternative — treating
/// garbage as a violation — would brick every wrapped invocation.
fn shim_depth() -> u32 {
    parse_depth(std::env::var(SHIM_DEPTH).ok().as_deref())
}

/// The parsing half of [`shim_depth`], separated so it can be tested without
/// touching the process environment.
fn parse_depth(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.parse().ok()).unwrap_or(0)
}

/// True when the call has been handed back too many times to be legitimate.
fn recursion_exceeded(depth: u32) -> bool {
    depth >= MAX_SHIM_DEPTH
}

pub fn shim(rest: impl Iterator<Item = String>) -> ExitCode {
    let rest: Vec<String> = rest.collect();
    let depth = shim_depth();
    if recursion_exceeded(depth) {
        // Something on PATH claims to be cargo and keeps handing the call back.
        // Failing loudly beats recursing: the user gets a name, not a hang.
        eprintln!(
            "cargo-compact: shim recursion ({} levels); is a cargo-compact copy installed as `cargo`?",
            depth
        );
        return ExitCode::from(CANT_EXEC);
    }
    let cargo = match real_cargo() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    // The subcommand is not necessarily first: `cargo +1.97 build` puts the
    // toolchain override in argv[0], and `cargo --verbose build` puts a global
    // flag there. Skip both, otherwise every `+toolchain` build silently
    // skipped the restore.
    let sub = rest
        .iter()
        .map(String::as_str)
        .find(|a| !a.starts_with('+') && !a.starts_with('-'))
        .unwrap_or("");
    if !matches!(
        sub,
        "" | "b" | "build" | "c" | "check" | "r" | "run" | "t" | "test" | "bench" | "d" | "doc"
    ) {
        // Not a build-shaped command: `cargo install`, `cargo publish`, etc.
        // Neither restore nor reclaim applies. Reclaim especially: `cargo
        // publish` must not leave the user without a target/ just because a
        // daemon fired behind it.
        return exec(&cargo, &rest, false);
    }
    // A `+toolchain` override selects a different rustc, and artifacts from
    // another rustc cannot be linked (E0514). The name comes from argv, so it
    // is validated before being passed to rustup.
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
    if let Some(t) = target_dir_for(&rest) {
        restore_if_needed(&t, requested);
    }
    exec(&cargo, &rest, true)
}

/// Resolve the real cargo. When this binary *is* the shim (invoked as `cargo`),
/// the wrapper that started us recorded the real one in the environment.
fn real_cargo() -> std::io::Result<std::path::PathBuf> {
    if let Some(real) = std::env::var_os(REAL_CARGO) {
        let real = std::path::PathBuf::from(real);
        // The recorded real cargo is only trustworthy if it is not another copy
        // of this program. `exec` records whatever it launched, so one bad hop
        // that picked a shim would otherwise be inherited by every child and
        // recurse until something times out.
        if !is_compactor(&real) {
            return Ok(real);
        }
    }
    // Fall back to the first `cargo` on PATH that is not this executable.
    //
    // Identity cannot be a path comparison: when we are reached through a
    // `cargo` symlink, `current_exe()` resolves to the real binary while the
    // PATH entry is the symlink, so the same process has two names. Comparing
    // the inode catches that and prevents exec'ing ourselves forever.
    let me = std::env::current_exe().ok();
    let me_id = me.as_deref().and_then(same_file_id);
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in ["cargo", "cargo.exe"] {
                let cand = dir.join(name);
                if !cand.is_file() {
                    continue;
                }
                // Symlinks are followed, which is the case that matters: the
                // PATH entry may be a link to us.
                let same = match (me_id, same_file_id(&cand)) {
                    (Some(a), Some(b)) => a == b,
                    // Cannot prove identity by inode: fall back to path equality.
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

/// Ask `p` what it is, rather than trusting where it lives.
///
/// The name on disk proves nothing: the shim is installed *as* `cargo`, and a
/// copy of this binary can be called anything at all. Two checks, cheapest
/// first — the symlink target, then one `--version` spawn — because an
/// installed shim may predate both `--version` and the probe flag and answer
/// neither.
fn is_compactor(p: &Path) -> bool {
    // Resolve the candidate first. The shim is installed as a symlink named
    // `cargo`, so the name on PATH says nothing, but the symlink's *target* is
    // this project's binary — and that works against builds old enough to
    // predate `--version` or the probe flag, which simply ignore both.
    if let Ok(real) = std::fs::canonicalize(p)
        && real
            .file_stem()
            .is_some_and(|s| s == "cargo-compact" || s == "cargo_compact")
    {
        return true;
    }
    let out = Command::new(p)
        .arg("--version")
        // Without this the shim's argv[0] is "cargo", so the probe re-enters
        // the shim and recurses instead of answering.
        .env("CARGO_COMPACT_PROBE", "1")
        .output();
    match out {
        Ok(o) => {
            let text = String::from_utf8_lossy(&o.stdout);
            text.contains("cargo-compact")
        }
        Err(_) => false,
    }
}

/// A filesystem identity for `p`, following symlinks. `None` when the metadata
/// cannot be read, which callers treat as "cannot prove it is us".
fn same_file_id(p: &Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        // No portable device/inode pair: fall back to size plus mtime, which is
        // enough to distinguish the cargo toolchain from this binary.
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

/// The target dir this invocation will use, or `None` when it cannot be known
/// without running cargo. Only the explicit flag and the env var are trusted;
/// guessing the manifest directory is cargo's job and getting it wrong would
/// restore into the wrong tree.
fn target_dir_for(rest: &[String]) -> Option<std::path::PathBuf> {
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        // Everything after `--` belongs to the program being run, not to cargo.
        // `cargo run -- --target-dir reports` passes a literal argument to the
        // user's binary; restoring into `reports/` because of it would touch a
        // directory cargo never uses.
        if a == "--" {
            break;
        }
        if a == "--target-dir" {
            return it.next().map(std::path::PathBuf::from);
        }
        if let Some(v) = a.strip_prefix("--target-dir=") {
            return Some(std::path::PathBuf::from(v));
        }
    }
    if let Some(v) = std::env::var_os("CARGO_TARGET_DIR") {
        return Some(std::path::PathBuf::from(v));
    }
    // From a workspace member, cargo uses the *workspace root* target dir, not
    // the nearest manifest's. Guessing "nearest Cargo.toml" restored into
    // `<member>/target` while cargo built into `<root>/target`, so ask cargo
    // itself and fall back to the walk only if it cannot answer.
    if let Some(root) = workspace_root() {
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

/// Ask cargo for the workspace root that owns this directory.
///
/// `locate-project --workspace` resolves membership from cargo's own rules,
/// including `workspace.exclude` and `[package] workspace`, which a directory
/// walk cannot. Returns `None` outside a project or when cargo is unavailable,
/// in which case the caller falls back to the walk.
fn workspace_root() -> Option<std::path::PathBuf> {
    let cargo = real_cargo().ok()?;
    let out = std::process::Command::new(cargo)
        .args(["locate-project", "--workspace", "--message-format", "plain"])
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let manifest = text.lines().next()?.trim();
    let manifest = std::path::Path::new(manifest);
    manifest.parent().map(std::path::Path::to_path_buf)
}

/// Is the whole loop switched off for this invocation?
///
/// `build.rs` has always honoured `CARGO_COMPACT_DISABLE`, and the README tells
/// users it works; the shim path ignored it, so a build documented as off kept
/// reclaiming underneath the user. One predicate, used by both halves.
fn disabled() -> bool {
    std::env::var_os("CARGO_COMPACT_DISABLE").is_some()
}

/// Restore `target/` from its archive if the tree is missing or incomplete.
/// Never fails the build: any problem is reported and cargo runs anyway.
///
/// `CARGO_COMPACT_DISABLE` turns autostart off and *not* restore: they are the
/// two halves of one loop, and disabling the half that saves you from a cold
/// build while the other half keeps deleting the tree would be a trap.
/// `CARGO_COMPACT_NO_RESTORE` exists to turn restore off on its own.
fn restore_if_needed(t: &Path, requested: Option<&str>) {
    if disabled() || std::env::var_os("CARGO_COMPACT_NO_RESTORE").is_some() {
        return;
    }
    let archive = archive_path(t);
    if !archive.is_file() {
        return;
    }
    // Cargo embeds the compiler version in every artifact and refuses to link
    // output from another one (E0514), so a tree built by a different rustc
    // must not be restored. Skipping is safe: cargo simply builds cold.
    if !cargo_compact::toolchain_matches(t, requested) {
        eprintln!("cargo-compact: archive built by a different rustc; not restoring (cold build)");
        return;
    }
    let t0 = std::time::Instant::now();
    match unpack(t) {
        Ok(files) => {
            if files > 0 && std::env::var_os("CARGO_COMPACT_NOISY").is_some() {
                eprintln!(
                    "cargo-compact: restored {} files in {:.0} ms",
                    files,
                    t0.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
        Err(e) => eprintln!("cargo-compact: restore skipped ({e})"),
    }
}

/// Run `cargo`, wait for it, then start the pack+swap that reclaims the tree.
///
/// Waiting (rather than `exec`) costs one extra process and buys the only safe
/// point to reclaim: cargo has exited, so nothing under `target/` is still open
/// or still needed. Deleting from a build script runs *inside* the build and
/// removes artifacts cargo waits on — measured as `extern location for zstd
/// does not exist` on the very next build.
///
/// Cargo's exit status is propagated unchanged. The pack is detached so the
/// reclaim never delays the shell prompt, and it is skipped when cargo failed
/// so a broken build is not immortalised into the archive.
fn exec(cargo: &Path, rest: &[String], reclaim: bool) -> ExitCode {
    let mut cmd = Command::new(cargo);
    cmd.args(rest);
    cmd.env(REAL_CARGO, cargo);
    // Every hand-off counts, so a child that turns out to be another shim is
    // caught by `shim` instead of wrapping forever.
    cmd.env(SHIM_DEPTH, (shim_depth() + 1).to_string());
    let status = match cmd.status() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cargo-compact: cannot run {}: {e}", cargo.display());
            return ExitCode::from(CANT_EXEC);
        }
    };
    // Only a successful build-shaped command may reclaim. A failed build is not
    // worth archiving, and a non-build command (`cargo publish`, `cargo install`)
    // must never leave the user without a target/.
    if reclaim
        && status.success()
        && let Some(t) = target_dir_for(rest)
        && t.is_dir()
    {
        spawn_reclaim(&t);
    }
    ExitCode::from(status.code().unwrap_or(1).clamp(0, EXIT_CLAMP) as u8)
}

/// Start `cargo-compact daemon --detach --idle 0 --swap` for `t`, detached and
/// silent. Failure here is never fatal: the build already succeeded.
fn spawn_reclaim(t: &Path) {
    if disabled() || std::env::var_os("CARGO_COMPACT_NO_RECLAIM").is_some() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let spawned = Command::new(exe)
        .args([
            "daemon",
            "--detach",
            "--idle",
            "0",
            "--swap",
            "--target-dir",
        ])
        .arg(t)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Err(e) = spawned {
        // Not fatal: the build already succeeded and the tree is still intact.
        // Reporting it is what keeps a silent no-reclaim from looking normal.
        eprintln!("cargo-compact: could not start reclaim: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The guard is what catches a shim old enough to ignore every probe, so
    /// its boundary matters: one hop under the cap must still run a build.
    #[test]
    fn recursion_is_refused_only_at_the_cap() {
        assert!(!recursion_exceeded(0));
        assert!(!recursion_exceeded(MAX_SHIM_DEPTH - 1));
        assert!(recursion_exceeded(MAX_SHIM_DEPTH));
        assert!(recursion_exceeded(MAX_SHIM_DEPTH + 1));
    }

    /// A child that cannot state its depth is a first hop, not a violation.
    /// Treating garbage as a violation would brick every wrapped build.
    #[test]
    fn an_unreadable_depth_counts_as_the_first_hop() {
        assert_eq!(parse_depth(None), 0);
        assert_eq!(parse_depth(Some("")), 0);
        assert_eq!(parse_depth(Some("not a number")), 0);
        assert_eq!(parse_depth(Some("-1")), 0);
        assert_eq!(parse_depth(Some("2")), 2);
    }
}
