# What

A Rust crate plus binary that keeps `target/` small.

## Surface

- `cargo_compact::sweep(target, profile, dry_run) -> Report` — remove artifact
  files in `<target>/<profile>/deps` whose crate stem is not in `Cargo.lock`.
  Non-artifact files are untouched. Build scripts are never removed.
- `cargo_compact::pack(target, level, threads, swap)` — `tar` the whole
  `target/` dir and pipe it through `zstd`. The archive is written to
  `<project>/.cargo-compact/target.tar.zst`, outside `target/`, so `--swap` can
  delete `target/` entirely. Both tar and zstd exit codes are checked before
  anything is deleted.
- `cargo_compact::unpack(target)` — restore `target/` from that archive. Works
  when `target/` does not exist.
- `cargo_compact::acquire_lock(target)` — single-instance pid lock.
- `cargo_compact::idle_for` / `deps_mtime` — cheap idle probe.
- `cargo_compact::find_target_dir` — `CARGO_TARGET_DIR`, else nearest ancestor
  with a `Cargo.toml`.
- `cargo_compact::Level` — a validated zstd level, clamped to 1..=22.

## CLI

`sweep`, `pack`, `unpack`, `daemon`, `doctor`, `config`. Every command accepts
`--json`, `--dry-run`, `--quiet`, `--target-dir`, `--profile`. Exit codes: `0`
ok, `2` usage, `75` busy.

## Auto-start

`build.rs` spawns `cargo compact daemon --detach` for any project that depends
on this crate. The daemon is one-shot: it waits for the deps dir to be idle, then
sweeps and packs once, then exits. `CI=1` or `CARGO_COMPACT_DISABLE=1` disables.
