//! `cargo compact config`: one prompt, then a merged `.cargo/config.toml`.

use super::args::Flags;
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

fn fail(e: std::io::Error) -> ExitCode {
    eprintln!("cargo-compact: {e}");
    ExitCode::from(1)
}

/// Debug-info choice as the value Cargo expects for `profile.dev.debug`.
fn ask_debug_level() -> std::io::Result<&'static str> {
    println!("debug info for dev builds?");
    println!("  1) full (default rustc, biggest artifacts)");
    println!("  2) line-tables-only (stack traces + stepping by line; ~15-20% smaller packed)");
    println!("  3) none (no debugger info; ~50% smaller packed, measured)");
    print!("choose [2]: ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(match line.trim() {
        "1" => "2",
        "3" => "0",
        _ => "line-tables-only",
    })
}

/// Append our settings to `.cargo/config.toml` between markers, leaving any
/// existing content untouched. Re-running replaces the marked block.
fn merge_config(path: &Path, debug: &str) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let kept = cargo_compact::cargo_config::strip_marked_block(&existing);
    let block = cargo_compact::cargo_config::managed_block(debug);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{kept}{block}"))
}

pub fn config_cmd(t: &Path, f: &Flags) -> ExitCode {
    let project = t.parent().unwrap_or(t);
    let cfg = project.join(".cargo").join("config.toml");
    if f.dry_run() {
        println!("would merge cargo settings into {}", cfg.display());
        return ExitCode::SUCCESS;
    }
    if f.json() {
        println!(
            "{{\"config\":\"{}\"}}",
            cfg.display().to_string().replace('"', "\\\"")
        );
        return ExitCode::SUCCESS;
    }
    let debug = match ask_debug_level() {
        Ok(d) => d,
        Err(e) => return fail(e),
    };
    match merge_config(&cfg, debug) {
        Ok(()) => {
            println!("updated {}", cfg.display());
            println!("  profile.dev.debug = {debug}");
            println!("  CARGO_INCREMENTAL = 0");
            ExitCode::SUCCESS
        }
        Err(e) => fail(e),
    }
}
