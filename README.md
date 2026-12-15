# cargo-compact

[![Crates.io](https://img.shields.io/crates/v/cargo-compact.svg)](https://crates.io/crates/cargo-compact)
[![CI](https://github.com/cawqes3/cargo-compact/actions/workflows/ci.yml/badge.svg)](https://github.com/cawqes3/cargo-compact/actions/workflows/ci.yml)
[![License: MPL-2.0](https://img.shields.io/badge/license-MPL--2.0-blue.svg)](LICENSE)
[![MSRV: 1.89+](https://img.shields.io/badge/rustc-1.89%2B-orange.svg)](#)

**Stop losing 50–100 GB of disk and blowing up RAM across parallel Rust workspaces.**

If you run 10+ AI coding agents, git worktrees, or active Rust repos, every `target/` folder duplicates gigabytes of the exact same `.rlib`s, overflows `/tmp`, and stalls machines when tools buffer large artifacts into RAM. `cargo clean` destroys your build cache; `cargo-sweep` only deletes stale versions.

`cargo-compact` **sweeps dead crates**, **compresses and deduplicates what survives** outside `target/`, **deletes raw binaries at rest** (`--swap`), and **unpacks back in milliseconds at flat RAM** right before the next `cargo` command runs.

- **Zero dependency bloat:** `std` + `zstd` only. No `clap`, no `serde`, no `toml`.
- **Flat RSS by design:** 128 KiB streaming chunks, same-filesystem staging (never `/tmp`), **13.2 MiB** peak RSS on cold restore, **2.7 MiB** on warm check.
- **No cold rebuilds:** Incremental repacks append only changed frames, and `--shared` deduplicates identical artifacts across all agent worktrees.

```console
$ cargo test
cargo-compact: unpacking 105.3 MiB (539 files) into target/...
cargo-compact: unpacked 105.3 MiB (539 files) in 50 ms
   Compiling my-crate v0.1.0 (...)
    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.41s
```

---

## Why it matters for 10+ parallel workspaces

Extrapolated from the reproducible **105.3 MiB** clean-build benchmark below (`./scripts/bench.sh`) across 10 identical agent worktrees (larger multi-crate projects with 1 GiB+ `target/` directories scale proportionally):

| Setup across 10 worktrees | Disk used | Restore before build | Peak restore RSS |
|---|---:|---:|---:|
| Stock `cargo` (raw `target/` in each) | ~1.03 GiB | 0 s | — |
| `cargo-compact` (`.ccar` per repo) | ~378 MiB (-64%) | **0.05 s** | 13.2 MiB |
| `cargo-compact --shared` (CAS blob store) | **~29 MiB (-97%)** | **0.05 s** | 13.7 MiB |

---

## Pick your setup (3 ways to use it)

### 1. Zero-config `cargo` shim (Recommended for agents & multi-repo workflows)

Install once and shadow `cargo` on `PATH`. Every `cargo build`, `test`, `check`, `clippy`, `nextest`, `run`, or `doc` automatically restores `target/` beforehand and reclaims it in the background when `cargo` exits:

```sh
cargo install cargo-compact
ln -sf ~/.cargo/bin/cargo-compact ~/.local/bin/cargo
# Make sure ~/.local/bin precedes ~/.cargo/bin on PATH
```

Turn on cross-worktree deduplication and tune multi-agent reclaim concurrency:

```sh
export CARGO_COMPACT_SHARED=1
# Optional custom cache path (default: $XDG_CACHE_HOME/cargo-compact or ~/.cache/cargo-compact)
# export CARGO_COMPACT_STORE=/fast/nvme/cargo-compact-store
# Optional grace period (secs) before shim reclaims target/ after cargo exits (default: 1800)
# export CARGO_COMPACT_IDLE=600
# Optional cap on concurrent shared-store packers across agents (default: 2, range: 1..16)
# export CARGO_COMPACT_MAX_PACKERS=2
```

Verify everything is wired up:

```sh
cargo compact doctor
```

### 2. Lightweight `build.rs` hook (0 bytes in your release binary)

Want compaction triggered automatically when someone builds your repo, without shipping anything in your compiled app or library? Add `cargo-compact` as a **build dependency** and call `autostart()` in `build.rs`:

```toml
[build-dependencies]
cargo-compact = "0.3"
```

```rust
// build.rs
fn main() {
    cargo_compact::autostart();
}
```

Or add it under `[dependencies]` (`cargo-compact = "0.3"`) and skip writing a `build.rs` altogether. Either way:
- **Zero-impact:** skips automatically on `CI=1`, `CARGO_COMPACT_DISABLE=1`, or when the `cargo` shim is already wrapping the build (`CARGO_COMPACT_SHIM_DEPTH`).
- **Helpful, never fatal:** emits one `cargo:warning` if `cargo-compact` isn't installed yet (`cargo install cargo-compact`), and never breaks a build.

### 3. Direct CLI & scripted pipelines

```sh
cargo compact sweep                         # drop orphaned crates + stale build generations
cargo compact pack --swap                   # verify & compress target/ -> .cargo-compact/target.ccar, delete target/
cargo compact pack --swap --shared          # pack into shared CAS store + delete target/
cargo compact unpack                        # parallel streaming restore
cargo compact daemon --watch --shared       # continuous idle watcher (experimental; see limits below)
cargo compact gc [--dry-run]                # prune blobs from deleted agent worktrees
cargo compact doctor                        # inspect paths, shim status, store, and daemon log
cargo compact config                        # safely merge recommended [env] settings into .cargo/config.toml
```

All commands accept `--target-dir`, `--profile`, `--level` (default `3`), `--threads` (default up to `4`), `--idle` (default `900`), `--shared`, `--dry-run`, `--quiet` / `-q`, and `--json`. Exit codes: `0` ok, `2` usage, `75` busy.

---

## How `target/` behaves (and current daemon limits)

**Does `target/` still exist while compiling?**
Yes. `rustc` and `cargo` still require real files with real mtimes inside `target/` during a build (there is no FUSE/virtual filesystem layer in v0.2). `cargo-compact` shrinks what `cargo` emits at the source via `cargo compact config` (`CARGO_PROFILE_DEV_DEBUG=1`, `CARGO_INCREMENTAL=0`), then deletes `target/` **at rest** between builds (`--swap`) so idle workspaces only keep the compacted representation on disk.

**Daemon status: experimental / lightly tested**
Core pack/unpack/sweep/CAS behavior is covered by 72 unit and integration tests, while the background daemon and `build.rs` hook still have known rough edges:
- **Windows daemon/shim gaps:** `wait_for_exit` and `build.rs`'s `parent_pid()` are no-ops on non-Unix targets (relying on `wait_idle` + `drift_after_pack`), and the shim/daemon integration tests only run shell-scripted `cargo` stubs on Unix.
- **`--watch` is lightly tested:** covered by a short 2-write integration test rather than multi-hour soak tests across 10+ concurrent agents, and probes `deps_mtime` for a single `--profile`.
- **External `build.rs` soak testing:** `cargo_compact::autostart()` is unit-tested as a no-op under `CARGO_COMPACT_DISABLE=1`, not yet soak-tested inside external consumer crates.
- **`rust-analyzer` / IDE contention:** IDE background checks (`target/flycheck0`) touch `target/` continuously and will recreate it after `--idle 0 --swap`. Use `CARGO_COMPACT_NO_RECLAIM=1` in interactive editor sessions or raise `--idle`.

---

## How it compares

| Tool | Drops stale crates | Compresses kept tree | Cross-repo dedup | Automatic restore |
|---|:---:|:---:|:---:|:---:|
| `cargo clean` | deletes all | no | no | cold rebuild |
| `cargo-sweep` | yes | no | no | n/a |
| `sccache` | no | cache only | yes (object cache) | via compiler wrapper |
| `cargo-compact` | **yes** | **yes (-64% single / -97% shared)** | **yes (`--shared`)** | **yes (`0.05 s` shim)** |

---

## Smaller archives in v0.4.0 (real project, measured)

`sweep` now also prunes stale build generations (`deps/`, `build/`, `incremental/`) for crates that appear once in `Cargo.lock`, and repack reclaims frames of deleted files. On a real 16 GiB web-backend `target/` with months of history: **5.86 GB -> 3.66 GB archive (-37 %)**. Ideas we measured and rejected (LDM, BCJ, FastCDC, delta) are logged with numbers in [docs/EXPERIMENTS.md](docs/EXPERIMENTS.md).

## Disclosure

What to know before trusting the numbers:

- **The headline `-37 %` is one project.** 5.86 GB -> 3.66 GB was measured on a single 16 GiB web-backend `target/` with months of stale build history. A freshly built target has little to sweep; expect far less there. Compression gains (`-64 %` single, `-97 %` shared) come from the benchmarks below, which you can re-run (`scripts/bench.sh`, `scripts/stress_bench.sh`).
- **Generation sweep is deliberately conservative.** It only touches crates that appear exactly once in `Cargo.lock`, keeps the newest 2 generations plus anything within 1 h (`CARGO_COMPACT_GEN_WINDOW_SECS`), and does nothing without a lockfile. A wrong deletion costs a rebuild, never source data.
- **Unpack time scales with tree size and is bounded by your disk.** The `0.05-0.08 s` figures are for ~100 MiB trees. A real 8.8 GiB `target/` restore took ~7 s on btrfs (`compress=zstd:1`, NVMe), where four parallel raw writers of the same bytes took 12.7 s: the filesystem, not decompression, is the limit. On tmpfs the same restore takes 2.2 s with 4 workers and 1.1 s with 16 (~6.7 GiB/s), so v0.4.2 unpacks with up to 16 workers (`CARGO_COMPACT_UNPACK_THREADS`); on btrfs that gained only ~8 %. Restoring less (only the profile you build) is the real lever and is not implemented.
- **Several ideas did not work** (zstd LDM, BCJ, FastCDC, delta, "3-4x" from debuginfo) and were not shipped; numbers in [docs/EXPERIMENTS.md](docs/EXPERIMENTS.md).
- **Daemon and `build.rs` hook are experimental** (see above); not soak-tested over hours with 10+ agents.
- **Unexplained once:** during development Cargo reported a stale `target/` as fresh after source edits until the crate was cleaned. Cause unknown (possibly restored mtimes after unpack); if you see stale builds, run `CARGO_COMPACT_DISABLE=1 cargo clean -p <crate>` and open an issue.
- **Development process:** written with heavy AI-agent assistance, reviewed with CodeRabbit (which caught a real over-deletion risk, fixed in 0.4.0) and checked by the test suite and clippy. Benchmarks ran on one Linux/btrfs machine.

## Verifiable benchmarks (v0.3.0)

Every number below is produced directly by the checked-in script—run it yourself on a fresh clone (or pass `/path/to/your/project` to measure a copy of your own `target/` without modifying it):

```sh
git clone https://github.com/cawqes3/cargo-compact && cd cargo-compact
./scripts/bench.sh
```

Measured on **13th Gen Intel Core i5-13400F (16 CPU threads), `rustc 1.94.0-nightly (c61a3a44d 2025-12-09)`, NVMe, Linux**, clean debug build of `cargo-compact` (**542 files, 45 dirs, 106.7 MiB / 111,846,239 bytes** uncompressed), default `--level 3 --threads 4`:

| Operation | Wall time | Peak RSS | Disk footprint |
|---|---:|---:|---:|
| Cold pack (`.ccar`, 4 threads) | **0.21 s** | 69.0 MiB | 38.3 MiB |
| Idle repack (no changes) | **0.00 s** | 2.9 MiB | 38.3 MiB (unchanged) |
| Incremental repack (1 file changed) | **0.00 s** | 6.9 MiB | 38.5 MiB (appended) |
| Cold unpack (4 threads, full restore) | **0.08 s** | 13.6 MiB | 106.7 MiB restored |
| Warm unpack (already current) | **0.00 s** | 2.8 MiB | — |
| Shared CAS pack (worktree 1, `--shared --swap`) | **0.19 s** | 17.0 MiB | 28.4 MiB store |
| Shared CAS pack (worktree 2, identical, `--shared --swap`) | **0.03 s** | 5.2 MiB | +136 KiB delta |
| Shared CAS unpack (4 threads) | **0.05 s** | 13.4 MiB | 106.7 MiB restored |

`gc` after deleting worktree 2: pruned 1 stale ref and 1 blob (`138,800` bytes), keeping `498` live blobs intact.

### 10-worktree stress test (`./scripts/stress_bench.sh`)

To verify multi-agent contention on a real filesystem (**`btrfs` on NVMe**, `10` worktrees × `1,322` files / `182.0 MiB` each = `1,820.3 MiB` total, `level=3`, `threads=4`), run `./scripts/stress_bench.sh`:

| Stress Metric | v0.2.0 | v0.3.0 (`MAX_PACKERS=2`) |
|---|---:|---:|
| 1. Cold shared pack (`wt0`, `--shared --swap`) | 1.26 s (`12.2 MiB`) | **0.15 s** (`12.7 MiB`) |
| 2. Warm 1-file incremental pack (`wt0`) | 0.11 s (`7.8 MiB`) | **0.06 s** (`6.4 MiB`) |
| 3. 10-way parallel herd (`--shared --swap`) | 3.68 s (`12.3 MiB`) | **1.57 s** (`12.6 MiB`, `161.8 MiB` store) |
| 4. Shim interrupt mid-pack (`--level 14` warm tree) | 1.21 s (`intact`) | **0.12 s** (`target intact`) |
| 5. Concurrent `gc` + 4-way `pack_shared` | `FAIL(cmp wt2)` | **PASS** |

---

## Safety guarantees

`target/` is **never deleted** on `--swap` unless all checks pass:
1. **No unrepresentable entries:** symlinks and special files refuse `--swap` while still writing the archive.
2. **Full decode & hash verification:** newly compressed frames/blobs are decompressed and 64/128-bit hash-checked, while already-cached CAS blobs are metadata-verified before deleting `target/`.
3. **Cooperative build yield & post-pack drift check:** an active `cargo` shim or `unpack` holds a shared `.active` lock that interrupts background packs, and the tree is re-walked after verification so any mid-pack file modification keeps `target/` intact.
4. **Store RW lock:** `gc` takes an exclusive store lock while `pack_shared`/`unpack_shared` hold shared store locks.
5. **Toolchain guard:** `.toolchain` is matched against `rustc -vV` before auto-restoring so switching toolchains triggers a clean cold build instead of `E0514`.

Escape hatches: `CARGO_COMPACT_DISABLE=1` (off for one run), `CARGO_COMPACT_NO_RECLAIM=1` (keep `target/`), `CARGO_COMPACT_NO_RESTORE=1` (skip auto-restore), `CARGO_COMPACT_QUIET=1` (silence hints), `CARGO_COMPACT_IDLE=<secs>` (shim reclaim grace period), `CARGO_COMPACT_MAX_PACKERS=<n>` (concurrent CAS packers cap).

## License

MPL-2.0. See [LICENSE](LICENSE).
