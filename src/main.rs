//! cargo-compact CLI entry point. Parsing lives in `cli::args`, commands in
//! `cli::commands`; this file only resolves the target dir and dispatches.

mod cli;

use cargo_compact::find_target_dir;
use cli::args::{Parsed, parse};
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
    // Two ways to be the shim, so restoring is automatic either way:
    //   1. invoked as `cargo` (a symlink to this binary on PATH) — every cargo
    //      command routes through us with cargo's own argv;
    //   2. invoked as `cargo-compact run ...` — the explicit form.
    // In both cases argv belongs to cargo, so it never reaches the flag parser.
    let raw: Vec<String> = std::env::args().collect();
    // `real_cargo` asks a candidate what it is by running it with `--version`.
    // A shim sees argv[0] == "cargo" for that call and would route straight
    // back into itself; this flag makes the probe answer as a plain CLI instead
    // of recursing, which is the difference between identifying the shim and
    // hanging on it.
    let probing = std::env::var_os("CARGO_COMPACT_PROBE").is_some();
    let as_cargo = !probing
        && std::env::args_os().next().is_some_and(|a| {
            std::path::Path::new(&a)
                .file_stem()
                .is_some_and(|s| s == "cargo" || s == "cargo.exe")
        });
    let first = raw.get(1).map(String::as_str);
    let second = raw.get(2).map(String::as_str);
    let skip = match (first, second) {
        _ if as_cargo => 1,
        (Some("run"), _) => 2,
        (Some("compact"), Some("run")) => 3,
        _ => 0,
    };
    if skip > 0 {
        return cli::commands::shim(raw.into_iter().skip(skip));
    }

    let (args, flags) = match parse(std::env::args()) {
        Ok(Parsed::Run { args, flags }) => (args, flags),
        Ok(Parsed::Help) => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("cargo-compact {}", env!("CARGO_PKG_VERSION"));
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
    let target_dir = match args
        .target_dir
        .clone()
        .or_else(|| find_target_dir(&std::env::current_dir().unwrap_or_default()))
    {
        Some(d) => d,
        None => {
            eprintln!("cargo-compact: no target dir (not in a cargo project?)");
            return ExitCode::from(2);
        }
    };
    // `unpack` exists precisely to recreate a missing target dir, so it is exempt.
    if !target_dir.is_dir() && args.cmd != "unpack" {
        eprintln!(
            "cargo-compact: target dir does not exist: {}",
            target_dir.display()
        );
        return ExitCode::from(2);
    }
    let profile = args.profile.clone().unwrap_or_else(|| "dev".into());
    let profile = cli::commands::resolve_profile(&target_dir, &profile);
    cli::commands::run(&args.cmd, &target_dir, &profile, &args, &flags)
}
