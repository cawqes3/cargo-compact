//! cargo-compact CLI entry point. Parsing lives in `cli::args`, commands in
//! `cli::commands`; this file only resolves the target dir and dispatches.

mod cli;

use cargo_compact::find_target_dir;
use cli::args::{parse, Parsed};
use std::process::ExitCode;

const HELP: &str = "\
cargo-compact: keep target/ dirs small

USAGE:
  cargo compact <cmd> [flags]      (also usable as `cargo-compact`)

COMMANDS:
  sweep      remove artifacts whose crate is no longer in Cargo.lock
  pack       tar+zstd the profile dir into target/<profile>.tar.zst
  unpack     restore target/<profile> from that archive
  daemon     idle watcher: sweep + pack after N idle seconds
  doctor     print resolved paths and tool availability
  config     interactive: set debug info / incremental / shared target dir

FLAGS:
  --profile <p>      default dev
  --target-dir <d>   default: found from CARGO_TARGET_DIR or nearest Cargo.toml
  --level <1..22>    zstd level for pack, default 6
  --threads <n>      zstd threads, default half of cores
  --idle <secs>      daemon idle threshold, default 900
  --dry-run          report only, change nothing
  --swap             (pack) delete the profile dir after a successful pack
  --json             machine-readable single line on stdout
  --detach           (daemon) fork off, quiet
  --watch            (daemon) keep watching instead of one-shot
  --quiet            suppress human output
  -h, --help
";

fn main() -> ExitCode {
    let (args, flags) = match parse(std::env::args()) {
        Ok(Parsed::Run { args, flags }) => (args, flags),
        Ok(Parsed::Help) => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(msg) => {
            eprintln!("cargo-compact: {msg}");
            return ExitCode::from(2);
        }
    };

    if args.cmd.is_empty() {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let target_dir = match args.target_dir.clone().or_else(|| find_target_dir(&std::env::current_dir().unwrap_or_default())) {
        Some(d) => d,
        None => {
            eprintln!("cargo-compact: no target dir (not in a cargo project?)");
            return ExitCode::from(2);
        }
    };
    // `unpack` exists precisely to recreate a missing target dir, so it is exempt.
    if !target_dir.is_dir() && args.cmd != "unpack" {
        eprintln!("cargo-compact: target dir does not exist: {}", target_dir.display());
        return ExitCode::from(2);
    }
    let profile = args.profile.clone().unwrap_or_else(|| "dev".into());
    let profile = cli::commands::resolve_profile(&target_dir, &profile);
    cli::commands::run(&args.cmd, &target_dir, &profile, &args, &flags)
}
