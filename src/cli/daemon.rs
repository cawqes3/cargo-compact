//! Background compactor daemon (`daemon` subcommand).

use super::args::{Args, Flags};
use super::commands::{MIB, fail};
use cargo_compact::*;
use std::fs::OpenOptions;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant, SystemTime};

/// Default seconds a tree must be untouched before the daemon acts.
const DEFAULT_IDLE_SECS: u64 = 900;
/// How long to wait for the spawning build to finish before giving up.
#[cfg(unix)]
const WAIT_BUDGET: Duration = Duration::from_secs(600);
/// How long a one-shot daemon waits for the tree to settle before giving up.
const SETTLE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(200);
/// Idle probing walks `deps/`, so it runs far less often than `POLL`.
const IDLE_POLL: Duration = Duration::from_secs(2);
const WATCH_POLL: Duration = Duration::from_secs(2);
/// Every Nth watch poll does a full per-file scan (~30s) to catch in-place rewrites.
const FULL_SCAN_EVERY: u32 = 15;
/// Packing threads for the background daemon; it must stay unobtrusive.
const DAEMON_THREADS: u32 = 2;
const ESRCH: i32 = 3;

/// Drop CPU and I/O priority so the daemon never competes with foreground work.
/// Threads spawned later inherit both, so this runs before any worker starts.
#[cfg(target_os = "linux")]
fn be_nice() {
    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
        fn syscall(num: i64, ...) -> i64;
    }
    #[cfg(target_arch = "x86_64")]
    const SYS_IOPRIO_SET: i64 = 251;
    #[cfg(target_arch = "aarch64")]
    const SYS_IOPRIO_SET: i64 = 30;
    // SAFETY: both calls only adjust this process's own scheduling hints.
    unsafe {
        setpriority(0, 0, 19);
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        syscall(SYS_IOPRIO_SET, 1i64, 0i64, 3i64 << 13); // IOPRIO_CLASS_IDLE
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
fn be_nice() {
    unsafe extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    }
    // SAFETY: only adjusts this process's own scheduling hints.
    unsafe {
        setpriority(0, 0, 19);
        // macOS: PRIO_DARWIN_PROCESS + PRIO_DARWIN_BG also throttles disk I/O.
        #[cfg(target_os = "macos")]
        setpriority(4, 0, 0x1000);
    }
}

#[cfg(windows)]
fn be_nice() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn SetPriorityClass(process: isize, class: u32) -> i32;
    }
    const PROCESS_MODE_BACKGROUND_BEGIN: u32 = 0x0010_0000; // CPU + I/O + memory
    const IDLE_PRIORITY_CLASS: u32 = 0x40;
    // SAFETY: only adjusts the current process's own priority class.
    unsafe {
        let me = GetCurrentProcess();
        if SetPriorityClass(me, PROCESS_MODE_BACKGROUND_BEGIN) == 0 {
            SetPriorityClass(me, IDLE_PRIORITY_CLASS);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn be_nice() {}

pub fn daemon_cmd(t: &Path, profile: &str, a: &Args, f: &Flags) -> ExitCode {
    if !f.detach() {
        be_nice();
    }
    let idle = Duration::from_secs(a.idle.unwrap_or(DEFAULT_IDLE_SECS));
    if f.detach() {
        return detach(t, profile, a, idle, f);
    }
    let _daemon_lock = match acquire_daemon_lock(t) {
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
    if f.dry_run() {
        if !f.quiet() {
            eprintln!(
                "cargo-compact: dry run; would pack{}{} for {}",
                if f.daemon_swap() { " and swap" } else { "" },
                a.wait_pid
                    .map(|p| format!(" after pid {p}"))
                    .unwrap_or_default(),
                t.display()
            );
        }
        return ExitCode::SUCCESS;
    }
    if let Some(pid) = a.wait_pid
        && !wait_for_exit(pid)
    {
        if !f.quiet() {
            eprintln!("cargo-compact: build {pid} did not finish; leaving the tree alone");
        }
        return ExitCode::SUCCESS;
    }

    run_loop(t, profile, a, f, idle);
    ExitCode::SUCCESS
}

fn run_loop(t: &Path, profile: &str, a: &Args, f: &Flags, idle: Duration) {
    loop {
        if wait_idle(t, profile, idle, f) {
            run_once(t, profile, a, f);
        }
        if !f.watch() {
            break;
        }
        let stamp = activity_stamp(t, profile);
        wait_for_change(t, profile, stamp);
    }
}

fn run_once(t: &Path, profile: &str, a: &Args, f: &Flags) {
    let _io_lock = match acquire_lock(t) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            if !f.quiet() {
                eprintln!("cargo-compact: tree locked; skipping cycle");
            }
            return;
        }
        Err(e) => {
            eprintln!("cargo-compact: lock failed: {e}");
            return;
        }
    };
    if !t.is_dir() {
        return;
    }
    let rep = sweep(t, profile, false);
    if rep.removed_files > 0 && !f.quiet() {
        eprintln!(
            "cargo-compact: swept {} files ({:.1} MiB)",
            rep.removed_files,
            rep.removed_bytes as f64 / MIB
        );
    }
    let threads = a.threads.unwrap_or(DAEMON_THREADS);
    let level = a.level.unwrap_or_default();
    let res = if f.shared() || store::shared_enabled() {
        if let Some(store_dir) = store::default_store_dir() {
            store::pack_shared(t, &store_dir, level, threads, f.daemon_swap()).map(|_| ())
        } else {
            pack(t, level, threads, f.daemon_swap()).map(|_| ())
        }
    } else {
        pack(t, level, threads, f.daemon_swap()).map(|_| ())
    };
    match res {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
            if !f.quiet() {
                eprintln!("cargo-compact: pack yielded to active build");
            }
        }
        Err(e) => eprintln!("cargo-compact: pack failed: {e}"),
    }
}

fn activity_stamp(t: &Path, profile: &str) -> (bool, Option<SystemTime>) {
    let exists = t.is_dir();
    let mtime = if exists {
        paths::deps_mtime(t, profile).or_else(|| newest_entry_mtime(t))
    } else {
        None
    };
    (exists, mtime)
}

/// One `stat` of `deps/`: its mtime moves whenever a build adds or renames
/// an artifact, so watch mode needn't stat every file each poll.
fn deps_dir_mtime(t: &Path, profile: &str) -> Option<SystemTime> {
    let deps = t.join(paths::profile_dir(profile)).join("deps");
    std::fs::metadata(deps).ok()?.modified().ok()
}

fn newest_entry_mtime(t: &Path) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    for e in std::fs::read_dir(t).ok()?.flatten() {
        if let Ok(m) = e.metadata()
            && let Ok(mt) = m.modified()
        {
            newest = Some(newest.map_or(mt, |n| n.max(mt)));
        }
    }
    newest.or_else(|| std::fs::metadata(t).ok()?.modified().ok())
}

fn wait_for_change(t: &Path, profile: &str, prev: (bool, Option<SystemTime>)) {
    // Cheap probe: one stat of `deps/`, catches added or renamed artifacts.
    // Full probe: stats every file, catches in-place overwrites; run rarely.
    let dir_prev = deps_dir_mtime(t, profile);
    let mut until_full = FULL_SCAN_EVERY;
    loop {
        std::thread::sleep(WATCH_POLL);
        if !t.is_dir() {
            continue;
        }
        until_full -= 1;
        if deps_dir_mtime(t, profile) != dir_prev {
            return;
        }
        if until_full == 0 {
            until_full = FULL_SCAN_EVERY;
            if activity_stamp(t, profile) != prev {
                return;
            }
        }
        if !has_archive(t) {
            return;
        }
    }
}

#[cfg(unix)]
fn wait_for_exit(pid: u32) -> bool {
    let deadline = Instant::now() + WAIT_BUDGET;
    loop {
        // SAFETY: signal 0 is a pure existence probe; it has no side effects.
        if unsafe { libc_kill(pid as i32, 0) } != 0 {
            let errno = std::io::Error::last_os_error().raw_os_error();
            if errno == Some(ESRCH) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

#[cfg(not(unix))]
fn wait_for_exit(_pid: u32) -> bool {
    let _ = ESRCH;
    true
}

fn wait_idle(t: &Path, profile: &str, idle: Duration, f: &Flags) -> bool {
    let settle = if f.watch() { SETTLE * 40 } else { SETTLE };
    let quiet_for = idle.max(POLL * 2);
    // Long idle windows need no fast polling; each probe walks `deps/`.
    let poll = (quiet_for / 30).clamp(IDLE_POLL, Duration::from_secs(30));
    let window = quiet_for + settle;
    let mut seen = paths::deps_mtime(t, profile);
    let mut deadline = Instant::now() + window;
    loop {
        if idle_for(t, profile, quiet_for) {
            return true;
        }
        // Activity slides the deadline, so a long idle wait survives builds.
        let now_seen = paths::deps_mtime(t, profile);
        if now_seen != seen {
            seen = now_seen;
            deadline = Instant::now() + window;
        }
        if Instant::now() >= deadline {
            if !f.quiet() {
                eprintln!(
                    "cargo-compact: tree still busy after {}s, skipping",
                    window.as_secs()
                );
            }
            return false;
        }
        std::thread::sleep(poll);
    }
}

fn open_daemon_log(t: &Path) -> Stdio {
    let Ok(abs) = paths::absolute(t) else {
        return Stdio::null();
    };
    let log = log_path(&abs);
    if let Some(parent) = log.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return Stdio::null();
    }
    match OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(log)
    {
        Ok(file) => Stdio::from(file),
        Err(_) => Stdio::null(),
    }
}

fn detach(t: &Path, profile: &str, a: &Args, idle: Duration, f: &Flags) -> ExitCode {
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
    if let Some(threads) = a.threads {
        cmd.arg("--threads").arg(threads.to_string());
    }
    if let Some(level) = a.level {
        cmd.arg("--level").arg(level.get().to_string());
    }
    if let Some(pid) = a.wait_pid {
        cmd.arg("--wait-pid").arg(pid.to_string());
    }
    if f.watch() {
        cmd.arg("--watch");
    }
    if f.quiet() {
        cmd.arg("--quiet");
    }
    if !f.daemon_swap() {
        cmd.arg("--keep");
    }
    if f.shared() {
        cmd.arg("--shared");
    }
    let spawned = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(open_daemon_log(t))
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
