# cargo-compact

Keep Rust `target/` dirs small. Add the dependency and forget it: a one-shot
daemon sweeps stale build artifacts after your build goes idle, then compresses
the whole tree into a single archive. `cargo compact` works the same from a
shell or an agent.

No clap. No serde. No toml. Zero crates.io dependencies. ~500 KiB release binary.

## What it does

1. **Sweep** — removes artifacts in `target/*/deps` whose crate is absent from
   `Cargo.lock`. Build scripts are never touched.
2. **Pack** — compresses the entire `target/` into
   `.cargo-compact/target.tar.zst`, deliberately *outside* `target/`.
3. **Swap** — with `--swap`, `target/` is deleted outright. No raw binaries
   remain on disk; only the archive.
4. **Unpack** — recreates `target/` from the archive, including when the
   directory does not exist at all.

Both halves of the archive pipeline are checked before anything is deleted: a
failed `tar` or `zstd` leaves `target/` untouched.

## Add to a project

The crate is usable two ways. Neither is required.

```toml
[dependencies]
cargo-compact = "0.1"
```

Enables the library API only. Nothing runs during your build.

```toml
[dependencies]
cargo-compact = { version = "0.1", features = ["autostart"] }
```

Adds a build-script hook that starts a one-shot daemon for the consuming
project: it waits for the tree to idle, sweeps, packs, exits. `autostart` is
**off by default** because a published crate must not spawn background processes
in someone else's build. Set `CARGO_COMPACT_DISABLE=1` to suppress it even when
the feature is on.

For command-line use, add an alias so the common case is one letter:

```toml
# .cargo/config.toml
[alias]
cx = "compact"
```

Then `cargo cx build`, `cargo cx pack --swap`, `cargo cx unpack`.

## CLI

```sh
cargo compact sweep                # drop artifacts not in Cargo.lock
cargo compact pack  [--swap]       # target/ -> .cargo-compact/target.tar.zst
cargo compact unpack               # restore target/
cargo compact daemon [--detach]    # one-shot; --watch to stay
cargo compact doctor               # paths, tool availability, threads
cargo compact config               # merge settings into .cargo/config.toml
```

Flags: `--target-dir`, `--profile`, `--level`, `--threads`, `--quiet`,
`--dry-run`, `--json`. Exit codes `0` ok, `2` usage, `75` busy.

Answers are machine-readable:

```console
$ cargo compact pack --json
{"scanned":0,"removed_files":0,"removed_bytes":0,"kept_files":0,"packed_bytes":803000000,"skipped":null}
```

## Measured

| operation | tree | time |
|---|---|---:|
| cold pack | 2.3 GB, 7092 files | 11.7 s |
| incremental repack | unchanged | **0.92 s** |
| incremental repack | one file touched | 0.92 s |
| unpack | 2.3 GB | 2.35 s, 6.3 MB peak RSS |

Repacking recompresses only what changed: unchanged files reuse their compressed
frames, so cost tracks churn rather than tree size. Restore is lossless and
verified against a real `cargo build`.

## Tuning build output at the source

`cargo compact config` merges into `.cargo/config.toml` without clobbering
existing settings:

```toml
# >>> cargo-compact >>>
[env]
CARGO_PROFILE_DEV_DEBUG = "1"   # line-tables-only
CARGO_INCREMENTAL = "0"
# <<< cargo-compact <<<
```

## For many parallel agents

1. One shared `CARGO_TARGET_DIR` — the kernel page cache then serves the same
   rlib/rmeta bytes to every rustc process without copying them.
2. `cargo compact daemon --watch` as a single serialized compactor, so
   concurrent builds never race on packing.
3. Lower `--level` and cap `--threads` if compaction competes with builds.

No external cache daemon is required. There is no safe way to share rustc's
heap, and none is needed: the page cache already does the sharing that matters.

## License

MPL-2.0. Forking and commercial use are allowed; changes to these files stay
under the same license. See `LICENSE`.
