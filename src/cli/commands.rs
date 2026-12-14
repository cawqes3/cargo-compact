//! Command implementations for the direct CLI.

use super::args::{Args, Flags};
use super::config::config_cmd;
use super::daemon::daemon_cmd;
use cargo_compact::*;
use std::path::Path;
use std::process::ExitCode;

pub(crate) const MIB: f64 = 1024.0 * 1024.0;

pub fn run(cmd: &str, t: &Path, profile: &str, a: &Args, f: &Flags) -> ExitCode {
    match cmd {
        "sweep" => sweep_cmd(t, profile, f),
        "pack" => pack_cmd(t, a, f),
        "unpack" => unpack_cmd(t, f),
        "daemon" => daemon_cmd(t, profile, a, f),
        "doctor" => doctor_cmd(t, profile, f),
        "config" => config_cmd(t, f),
        other => {
            eprintln!("cargo-compact: unknown command {other} (try --help)");
            ExitCode::from(2)
        }
    }
}

pub fn gc_cmd(f: &Flags) -> ExitCode {
    let Some(store_dir) = store::default_store_dir() else {
        eprintln!("cargo-compact: no shared store directory found (set CARGO_COMPACT_STORE)");
        return ExitCode::from(2);
    };
    match store::gc_store(&store_dir, f.dry_run()) {
        Ok(stats) => {
            if f.json() {
                println!("{}", stats.json());
            } else if !f.quiet() {
                let verb = if f.dry_run() { "would prune" } else { "pruned" };
                println!(
                    "{verb} {} blobs ({:.1} MiB) and {} stale refs from {} ({} live blobs, {} live refs)",
                    stats.removed_blobs,
                    stats.removed_bytes as f64 / MIB,
                    stats.pruned_refs,
                    store_dir.display(),
                    stats.live_blobs,
                    stats.live_refs,
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

/// If the requested profile is absent, fall back to another that has either a
/// live dir or an archive.
pub fn resolve_profile(t: &Path, requested: &str) -> String {
    let present = |name: &str| t.join(profile_dir(name)).is_dir() || has_archive(t);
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

fn pack_cmd(t: &Path, a: &Args, f: &Flags) -> ExitCode {
    let _lock = match acquire_lock(t) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cargo-compact: busy ({e})");
            return ExitCode::from(75);
        }
    };
    let use_shared = f.shared() || store::shared_enabled();
    let out = if use_shared {
        index_path(t)
    } else {
        archive_path(t)
    };
    if f.dry_run() {
        println!("would pack {} -> {}", t.display(), out.display());
        return ExitCode::SUCCESS;
    }
    let threads = a.threads.unwrap_or_else(default_threads);
    let level = a.level.unwrap_or_default();
    let res = if use_shared {
        let Some(store_dir) = store::default_store_dir() else {
            eprintln!("cargo-compact: no shared store directory found (set CARGO_COMPACT_STORE)");
            return ExitCode::from(2);
        };
        store::pack_shared(t, &store_dir, level, threads, f.swap())
    } else {
        pack(t, level, threads, f.swap())
    };
    match res {
        Ok(s) => {
            print_pack_stats(t, &out, &s, f);
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}

fn print_pack_stats(t: &Path, out: &Path, s: &archive::PackStats, f: &Flags) {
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
}

fn unpack_cmd(t: &Path, f: &Flags) -> ExitCode {
    let archive = if index_path(t).is_file() {
        index_path(t)
    } else {
        archive_path(t)
    };
    if f.dry_run() {
        println!("would unpack {} into {}", archive.display(), t.display());
        return ExitCode::SUCCESS;
    }
    let silent = f.quiet() || f.json();
    let t0 = std::time::Instant::now();
    let res = unpack_with_hints(
        t,
        || {
            if !silent {
                eprintln!(
                    "cargo-compact: waiting for background pack on {}...",
                    t.display()
                );
            }
        },
        |plan| {
            if !silent {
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
            if !silent {
                if plan.files == 0 {
                    println!(
                        "unpacked {} -> {} (already current)",
                        archive.display(),
                        t.display()
                    );
                } else {
                    println!(
                        "unpacked {} -> {} ({}, {} files in {})",
                        archive.display(),
                        t.display(),
                        format_bytes(plan.bytes),
                        plan.files,
                        format_duration(t0.elapsed())
                    );
                }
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
    let idx = index_path(t);
    let stored = std::fs::metadata(&archive)
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len());
    let stored_json = stored
        .map(|b| b.to_string())
        .unwrap_or_else(|| "null".into());
    if f.json() {
        println!(
            "{{\"target_dir\":\"{}\",\"profile\":\"{}\",\"deps_files\":{},\"archive\":\"{}\",\"archive_bytes\":{},\"shared_index\":{},\"threads\":{}}}",
            escape_path(t),
            profile,
            n,
            escape_path(&archive),
            stored_json,
            idx.is_file(),
            default_threads()
        );
        return ExitCode::SUCCESS;
    }
    println!("target dir  : {}", t.display());
    println!("profile     : {profile}");
    println!("deps files  : {n}");
    match stored {
        Some(b) => println!(
            "archive     : {} ({:.1} MiB)",
            archive.display(),
            b as f64 / MIB
        ),
        None => println!("archive     : none yet at {}", archive.display()),
    }
    if idx.is_file() {
        println!("shared index: {}", idx.display());
    }
    if let Some(store_dir) = store::default_store_dir() {
        let mode = if store::shared_enabled() {
            "enabled"
        } else {
            "opt-in (--shared)"
        };
        println!("shared store: {} ({mode})", store_dir.display());
    }
    println!("pack threads: {}", default_threads());
    println!("cargo shim  : {}", shim_status());
    if let Ok(log) = std::fs::read_to_string(log_path(t))
        && let Some(last) = log.lines().rfind(|l| !l.trim().is_empty())
    {
        println!("last daemon : {last}");
    }
    ExitCode::SUCCESS
}

fn shim_status() -> String {
    let Some(path) = std::env::var_os("PATH") else {
        return "not found (empty PATH)".into();
    };
    for dir in std::env::split_paths(&path) {
        for name in ["cargo", "cargo.exe"] {
            let cand = dir.join(name);
            if !cand.is_file() {
                continue;
            }
            if let Ok(real) = std::fs::canonicalize(&cand)
                && real
                    .file_stem()
                    .is_some_and(|s| s == "cargo-compact" || s == "cargo_compact")
            {
                return format!("active ({})", cand.display());
            }
            return format!("inactive (first cargo is {})", cand.display());
        }
    }
    "no cargo on PATH".into()
}

fn escape_path(p: &Path) -> String {
    p.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

pub(crate) fn fail(e: std::io::Error) -> ExitCode {
    eprintln!("cargo-compact: {e}");
    ExitCode::from(1)
}
