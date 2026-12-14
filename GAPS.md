# Gaps

## [ ] FUSE / virtual filesystem layer is not implemented
`rustc` and `cargo` still write real files into `target/` during a compile; `pack --swap` reclaims `target/` at rest between builds and `unpack` restores it beforehand. True zero-extraction access would need FUSE/squashfuse. Tracked as future work.

## [ ] Daemon & `build.rs` hook are lightly tested / experimental
- **Windows `wait_for_exit` / `parent_pid` are no-ops:** on non-Unix targets the daemon relies on `wait_idle` + `drift_after_pack` instead of `OpenProcess`/`WaitForSingleObject`, and `tests/shim.rs` only runs the fake-`cargo` stub on Unix.
- **`--watch` is not soak-tested:** verified by a short 2-write integration test, not multi-hour concurrent runs across 10+ agents, and only monitors `deps_mtime` for one `--profile`.
- **External `build.rs` `autostart()` not soak-tested:** unit-tested under `CARGO_COMPACT_DISABLE=1`; not yet exercised end-to-end in an external consumer crate.
- **IDE `rust-analyzer` contention:** background `cargo check` / `flycheck` loops recreate `target/` and fight `--idle 0 --swap`.

## [ ] sweep can drop patched path overrides
A crate removed from `Cargo.lock` but still referenced by `[patch]` or a path override may be swept. The cost is a rebuild, never data loss, but it should be detected by cross-checking the manifest.

## [ ] incremental caches are never pruned
`target/debug/incremental` is reported by `doctor` but never swept. Generation-based pruning would handle it; we deliberately do not, because incremental state is live and hard to classify safely.

## [ ] cargo config writes `[env]` settings only on explicit `cargo compact config`
Leaving user configuration untouched unless requested is intentional, though an optional non-interactive flag would help scripted setup.

## [x] pure-Rust in-process zstd pack & parallel unpack
Implemented via `zstd` (`CCARLOG1` `.ccar` and `CCARCAS1` `.ccidx` + shared blob store). No external `tar` or `zstd` binaries required.

## [x] cross-worktree content-addressed store + GC
Implemented in v0.2.0 (`--shared`, `CARGO_COMPACT_SHARED=1`, `CARGO_COMPACT_STORE`, `cargo compact gc`).

## [x] reproducible benchmark harness
Implemented in `scripts/bench.sh` (`./scripts/bench.sh` builds cleanly in scratch and verifies all numbers).
