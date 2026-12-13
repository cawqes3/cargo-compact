//! Command implementations.

use super::args::{Args, Flags};
use super::config::config_cmd;
use cargo_compact::*;
use std::path::Path;
use std::process::Command;
use std::process::ExitCode;

const MIB: f64 = 1024.0 * 1024.0;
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
/// live dir or an archive. Post-`--swap` there is only an archive, so both count.
pub fn resolve_profile(t: &Path, requested: &str) -> String {
    let present = |name: &str| {
        let dir = profile_dir(name);
        t.join(dir).is_dir() || t.join(format!("{dir}.tar.zst")).is_file()
    };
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
        Ok(bytes) => {
            if !f.quiet() && !f.json() {
                println!("unpacked {} -> {} ({:.1} MiB)", archive.display(), t.display(), bytes as f64 / MIB);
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
    let stored = std::fs::metadata(&archive).ok().filter(|m| m.is_file()).map(|m| m.len());
    let stored_json = stored.map(|b| b.to_string()).unwrap_or_else(|| "null".into());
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
            Some(b) => println!("archive    : {} ({:.1} MiB)", archive.display(), b as f64 / MIB),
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
        eprintln!("cargo-compact: daemon on {} (idle {}s, {mode} mode)", t.display(), idle.as_secs());
    }
    if !wait_idle(t, profile, idle, f) {
        return ExitCode::SUCCESS;
    }
    let rep = sweep(t, profile, false);
    if rep.removed_files > 0 && !f.quiet() {
        eprintln!("cargo-compact: swept {} files ({:.1} MiB)", rep.removed_files, rep.removed_bytes as f64 / MIB);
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

/// Return true once the tree is idle, false if one-shot and it is busy.
fn wait_idle(t: &Path, profile: &str, idle: std::time::Duration, f: &Flags) -> bool {
    loop {
        if idle_for(t, profile, idle) {
            return true;
        }
        if !f.watch() {
            if !f.quiet() {
                eprintln!("cargo-compact: tree busy, skipping (not idle for {}s)", idle.as_secs());
            }
            return false;
        }
        std::thread::sleep(std::time::Duration::from_secs(idle.as_secs().max(5) / 2));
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
    p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\"")
}

fn fail(e: std::io::Error) -> ExitCode {
    eprintln!("cargo-compact: {e}");
    ExitCode::from(1)
}
