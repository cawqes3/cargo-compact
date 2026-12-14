# What

A Rust crate plus binary that keeps `target/` small across single-repo and 10+ parallel agent workflows.

## Surface

- `cargo_compact::sweep(target, profile, dry_run) -> Report` — remove artifact files in `<target>/<profile>/deps` whose crate stem is not in `Cargo.lock`. Build scripts are never removed.
- `cargo_compact::pack(target, level, threads, swap) -> Result<PackStats>` — incremental per-file zstd container at `<project>/.cargo-compact/<stem>.ccar`. With `swap`, verifies every frame + post-pack drift before deleting `target/`.
- `cargo_compact::store::pack_shared(target, store, level, threads, swap) -> Result<PackStats>` — cross-worktree content-addressed blob store (`<store>/blobs/...` + `.cargo-compact/<stem>.ccidx`).
- `cargo_compact::store::gc_store(store, dry_run) -> Result<GcStats>` — prune stale `.ref` files and unreferenced blobs from the shared store.
- `cargo_compact::unpack(target)` / `unpack_with_hints(target, on_wait, on_start)` — parallel streaming restore for both `.ccar` and `.ccidx` with `(len, mtime)` fast-path and chunked hash fallback.
- `cargo_compact::acquire_lock(target)` / `acquire_daemon_lock(target)` — split `File::try_lock` locks stored under `.cargo-compact/`.
- `cargo_compact::idle_for` / `deps_mtime` — cheap idle probe.
- `cargo_compact::find_target_dir` — `CARGO_TARGET_DIR`, else nearest ancestor with a `Cargo.toml`.
- `cargo_compact::Level` — validated zstd level, clamped to `1..=22` (default `3`).

## CLI

`sweep`, `pack`, `unpack`, `daemon`, `gc`, `doctor`, `config`, plus `cargo` shim (`cargo` symlink or `cargo-compact run ...`). Every command accepts `--json`, `--dry-run`, `--quiet`. Exit codes: `0` ok, `2` usage, `75` busy.

## Auto-start

`build.rs` spawns `cargo compact daemon --detach` for projects depending on this crate, skipping automatically when `CI`, `CARGO_COMPACT_DISABLE`, or the `cargo` shim (`CARGO_COMPACT_SHIM_DEPTH`) is active.
