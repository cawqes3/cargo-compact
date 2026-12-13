# cargo-compact design

## What it is

A dependency you add to a crate. Its `build.rs` starts a one-shot daemon that
sweeps stale artifacts and packs the profile dir. No reminder, no wrapper, no
change to how you build. A CLI exists for scripted/agent use.

## Non-goals

- No daemon process hanging around. `daemon` runs one-shot unless `--watch`.
- No clap, no toml, no serde in the shipped crate. Two formats are parsed by hand.
- Not a generation-based pruner. We prune by liveness, then compress what
  remains; both axes are supported, neither is exclusive.

## Pipeline

1. `sweep` — artifacts in `<target>/debug/deps` whose crate stem is absent from
   `Cargo.lock` are removed. Build scripts are never touched. 15 ms on a 1.4k-file tree.
2. `pack` — `tar -cf - target | zstd -T.. -6 -o .cargo-compact/target.tar.zst`.
   The archive is deliberately a sibling of `target/`, not inside it: `--swap`
   then removes `target/` completely and no raw binaries remain. Restore is
   `unpack`, which works with no `target/` present.
3. `daemon` — started by `build.rs`; waits for the deps dir to be idle `--idle`
   seconds, then sweep + pack once. `--watch` for a long-lived worker.

## Why not in-process compression

The shipped crate has zero dependencies. `zstd`/`tar` are system binaries; if
missing, `sweep` still runs and `doctor` reports it. A future `--bundled-zstd`
feature can pull in the `zstd` crate without changing the CLI.

## Agent contract

- Every command: `--json` (one line, stable keys), `--dry-run`, `--quiet`.
- Exit codes: `0` ok, `2` usage/path, `75` busy (lock held by another process).
- No TTY required. No prompts except `config`, which is interactive by design.
- `--threads` defaults to half the cores so N parallel agents do not saturate.

## Shared memory / compile server

Not implemented; it cannot be done safely. rlib/rmeta bytes are shared by the
kernel page cache already. The server-shaped win is `sccache` plus a shared
`CARGO_TARGET_DIR`, both configuration, not code. See README.
