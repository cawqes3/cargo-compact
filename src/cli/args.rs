//! Argument model and parser. Two flat structs rather than one god struct.

use cargo_compact::Level;
use std::path::Path;

/// Options carrying a value (boxed strings/paths keep the struct compact).
#[derive(Default)]
pub struct Args {
    pub cmd: Box<str>,
    pub profile: Option<Box<str>>,
    pub target_dir: Option<Box<Path>>,
    pub level: Option<Level>,
    pub threads: Option<u32>,
    pub idle: Option<u64>,
    /// Block until this pid exits; safe moment after a build script.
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
    pub const SHARED: u8 = 1 << 6;
    pub const KEEP: u8 = 1 << 7;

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
    /// The daemon frees `target/` after packing unless `--keep` is given:
    /// holding the archive and the raw tree together costs more disk than stock cargo.
    #[inline]
    pub fn daemon_swap(self) -> bool {
        !self.has(Self::KEEP)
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
    #[inline]
    pub fn shared(self) -> bool {
        self.has(Self::SHARED)
    }
}

pub enum Parsed {
    Run { args: Args, flags: Flags },
    Help,
    Version,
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
            // Identity, not decoration: `real_cargo` asks a candidate what it is
            // before trusting it as cargo, and this is the answer it looks for.
            "-V" | "--version" => return Ok(Parsed::Version),
            "--dry-run" => flags.set(Flags::DRY_RUN),
            "--swap" => flags.set(Flags::SWAP),
            "--keep" => flags.set(Flags::KEEP),
            "--json" => flags.set(Flags::JSON),
            "--detach" => flags.set(Flags::DETACH),
            "--watch" => flags.set(Flags::WATCH),
            "--quiet" | "-q" => flags.set(Flags::QUIET),
            "--shared" => flags.set(Flags::SHARED),
            "--profile" => args.profile = argv.next().map(String::into_boxed_str),
            "--target-dir" => {
                args.target_dir = argv
                    .next()
                    .map(|s| std::path::PathBuf::from(s).into_boxed_path())
            }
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

    args.cmd = positional
        .into_iter()
        .next()
        .unwrap_or_default()
        .into_boxed_str();
    Ok(Parsed::Run { args, flags })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags_for(argv: &[&str]) -> Result<Args, String> {
        let mut full = vec!["cargo-compact"];
        full.extend_from_slice(argv);
        match parse(full.into_iter().map(String::from))? {
            Parsed::Run { args, .. } => Ok(args),
            Parsed::Help | Parsed::Version => Err("not a run".into()),
        }
    }

    /// A mistyped pid must be a usage error. Silently falling back to "no wait"
    /// turns a guarded delete into an unguarded one while cargo still runs.
    #[test]
    fn wait_pid_rejects_garbage_and_zero() {
        assert!(flags_for(&["daemon", "--wait-pid", "typo"]).is_err());
        assert!(flags_for(&["daemon", "--wait-pid", "0"]).is_err());
        assert!(flags_for(&["daemon", "--wait-pid", "-5"]).is_err());
        assert!(flags_for(&["daemon", "--wait-pid"]).is_err());
    }

    #[test]
    fn wait_pid_accepts_a_real_pid() {
        let a = flags_for(&["daemon", "--wait-pid", "4242"]).unwrap();
        assert_eq!(a.wait_pid, Some(4242));
    }

    #[test]
    fn dry_run_and_swap_are_independent_flags() {
        let mut full = vec!["cargo-compact", "daemon", "--dry-run", "--swap"];
        match parse(full.drain(..).map(String::from)).unwrap() {
            Parsed::Run { flags, .. } => {
                assert!(flags.dry_run());
                assert!(flags.swap());
            }
            Parsed::Help | Parsed::Version => panic!("expected a run"),
        }
    }
}
