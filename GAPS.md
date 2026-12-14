# Gaps

## v0.3.0 Stress-Hardening TODOs (100k LOC × 10 worktrees)
- [x] Incremental CAS verification (verify newly written blobs only; stat-check cached blobs) & remove per-blob `sync_all()` stall
- [x] Cooperative build-active cancellation (OS shared-lock `.active` signal) + configurable shim reclaim delay (`CARGO_COMPACT_IDLE`)
- [x] Store-level pack concurrency semaphore (`CARGO_COMPACT_MAX_PACKERS`, default 2) to prevent 10-way thread storms
- [x] Store-level RW lock protecting `gc_store` against concurrent `pack_shared`/`unpack_shared`

Verified via `./scripts/stress_bench.sh` on real NVMe `btrfs` (`10` worktrees × `1,322` files / `182.0 MiB` each = `1,820.3 MiB`, `level=3`, `threads=4`, before `v0.2.0` -> after `v0.3.0`):
- Cold shared pack (`wt0`, `--shared --swap`): `1.26 s` (`12.2 MiB` RSS) -> `0.15 s` (`12.7 MiB` RSS) (**8.4× faster**)
- Warm 1-file incremental pack (`wt0`): `0.11 s` (`7.8 MiB` RSS) -> `0.06 s` (`6.4 MiB` RSS) (**1.8× faster**)
- 10-way parallel herd (`--shared --swap`): `3.68 s` (`12.3 MiB` max RSS) -> `1.57 s` (`12.6 MiB` max RSS, `161.8 MiB` store) (**2.3× faster**)
- Shim interrupt mid-pack (`--level 14` warm tree): `1.21 s` (`WIPED`/`stalled`) -> `0.12 s`, `target intact (PASS)` (**10× faster**)
- Concurrent `gc` + 4-way `pack_shared`: `FAIL(cmp wt2)` -> `PASS`

## [ ] FUSE / virtual filesystem layer is not implemented
`rustc` and `cargo` still write real files into `target/` during a compile; `pack --swap` reclaims `target/` at rest between builds and `unpack` restores it beforehand. True zero-extraction access would need FUSE/squashfuse. Tracked as future work.

## [ ] Daemon & `build.rs` hook are lightly tested / experimental
- **Windows `wait_for_exit` / `parent_pid` are no-ops:** on non-Unix targets the daemon relies on `wait_idle` + `drift_after_pack` instead of `OpenProcess`/`WaitForSingleObject`, and `tests/shim.rs` only runs the fake-`cargo` stub on Unix.
- **`--watch` is not soak-tested:** verified by a short 2-write integration test, not multi-hour concurrent runs across 10+ agents, and only monitors `deps_mtime` for one `--profile`.
- **External `build.rs` `autostart()` not soak-tested:** unit-tested under `CARGO_COMPACT_DISABLE=1`; not yet exercised end-to-end in an external consumer crate.
- **IDE `rust-analyzer` contention:** background `cargo check` / `flycheck` loops recreate `target/` and fight `--idle 0 --swap`.

## [ ] sweep can drop patched path overrides
A crate removed from `Cargo.lock` but still referenced by `[patch]` or a path override may be swept. The cost is a rebuild, never data loss, but it should be detected by cross-checking the manifest.

## [x] stale generations & incremental caches are pruned
`sweep` keeps the newest 2 generations per crate (plus anything within 1 h of the newest) in `deps/`, `build/` and `incremental/`. See [docs/EXPERIMENTS.md](docs/EXPERIMENTS.md).

## [x] delta compression against sibling binaries
Tried and rejected: -42 % on small test binaries, but only 2.3 % of a real swept target. See docs/EXPERIMENTS.md #6.

## [ ] cargo config writes `[env]` settings only on explicit `cargo compact config`
Leaving user configuration untouched unless requested is intentional, though an optional non-interactive flag would help scripted setup.

## [x] pure-Rust in-process zstd pack & parallel unpack
Implemented via `zstd` (`CCARLOG1` `.ccar` and `CCARCAS1` `.ccidx` + shared blob store). No external `tar` or `zstd` binaries required.

## [x] cross-worktree content-addressed store + GC
Implemented in v0.2.0 (`--shared`, `CARGO_COMPACT_SHARED=1`, `CARGO_COMPACT_STORE`, `cargo compact gc`).

## [x] reproducible benchmark harness
Implemented in `scripts/bench.sh` (`./scripts/bench.sh` builds cleanly in scratch and verifies all numbers).
