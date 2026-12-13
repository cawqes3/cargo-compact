//! Argument model and parser. Two flat structs rather than one god struct.

use cargo_compact::Level;
use std::path::PathBuf;

/// Options carrying a value.
#[derive(Default)]
pub struct Args {
    pub cmd: String,
    pub profile: Option<String>,
    pub target_dir: Option<PathBuf>,
    pub level: Option<Level>,
    pub threads: Option<u32>,
    pub idle: Option<u64>,
    /// Wait for this pid to exit before acting. A build script runs *inside* a
    /// build, so deleting then removes artifacts cargo is still using. Waiting
    /// for the parent cargo to exit is the only safe moment to reclaim.
    pub wait_pid: Option<u32>,
}

/// Boolean switches packed into a bitmask: one byte, trivially extensible.
#[derive(Default, Clone, Copy)]
pub struct Flags(pub u8);

impl Flags {
    pub const DRY_RUN: u8 = 1 << 0;
    pub const SWAP: u8 = 1 << 1;
    pub const JSON: u8 = 1 << 2;
    pub const DETACH: u8 = 1 << 3;
    pub const WATCH: u8 = 1 << 4;
    pub const QUIET: u8 = 1 << 5;

    #[inline]
    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    #[inline]
    fn set(&mut self, bit: u8) {
        self.0 |= bit;
    }

    #[inline]
    pub fn dry_run(self) -> bool {
        self.has(Self::DRY_RUN)
    }
    #[inline]
    pub fn swap(self) -> bool {
        self.has(Self::SWAP)
    }
    #[inline]
    pub fn json(self) -> bool {
        self.has(Self::JSON)
    }
    #[inline]
    pub fn detach(self) -> bool {
        self.has(Self::DETACH)
    }
    #[inline]
    pub fn watch(self) -> bool {
        self.has(Self::WATCH)
    }
    #[inline]
    pub fn quiet(self) -> bool {
        self.has(Self::QUIET)
    }
}

pub enum Parsed {
    Run { args: Args, flags: Flags },
    Help,
}

/// Walk argv. Returns `Err(message)` for a usage error.
pub fn parse(argv: impl Iterator<Item = String>) -> Result<Parsed, String> {
    let mut argv = argv.skip(1).peekable();
    // `cargo compact ...` hands us a literal "compact" in argv[1].
    if argv.peek().map(|a| a.as_str()) == Some("compact") {
        argv.next();
    }

    let mut args = Args::default();
    let mut flags = Flags::default();
    let mut positional: Vec<String> = Vec::new();

    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "-h" | "--help" | "help" => return Ok(Parsed::Help),
            "--dry-run" => flags.set(Flags::DRY_RUN),
            "--swap" => flags.set(Flags::SWAP),
            "--json" => flags.set(Flags::JSON),
            "--detach" => flags.set(Flags::DETACH),
            "--watch" => flags.set(Flags::WATCH),
            "--quiet" | "-q" => flags.set(Flags::QUIET),
            "--profile" => args.profile = argv.next(),
            "--target-dir" => args.target_dir = argv.next().map(PathBuf::from),
            "--level" => {
                args.level = argv
                    .next()
                    .and_then(|v| v.parse::<u8>().ok())
                    .map(Level::new)
            }
            "--threads" => args.threads = argv.next().and_then(|v| v.parse().ok()),
            "--idle" => args.idle = argv.next().and_then(|v| v.parse().ok()),
            "--wait-pid" => {
                // A typo must not silently mean "no wait": that turns a
                // guarded delete into an unguarded one while cargo is running.
                let raw = argv.next().unwrap_or_default();
                match raw.parse::<u32>() {
                    Ok(pid) if pid > 0 => args.wait_pid = Some(pid),
                    _ => return Err(format!("invalid --wait-pid {raw}")),
                }
            }
            other if other.starts_with('-') => return Err(format!("unknown flag {other}")),
            other => positional.push(other.to_string()),
        }
    }

    args.cmd = positional.first().cloned().unwrap_or_default();
    Ok(Parsed::Run { args, flags })
}
