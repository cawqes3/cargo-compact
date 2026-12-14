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

Turn on cross-worktree deduplication across all agents:

```sh
export CARGO_COMPACT_SHARED=1
# Optional custom cache path (default: $XDG_CACHE_HOME/cargo-compact or ~/.cache/cargo-compact)
# export CARGO_COMPACT_STORE=/fast/nvme/cargo-compact-store
```

Verify everything is wired up:

```sh
cargo compact doctor
```

### 2. Lightweight `build.rs` hook (0 bytes in your release binary)

Want compaction triggered automatically when someone builds your repo, without shipping anything in your compiled app or library? Add `cargo-compact` as a **build dependency** and call `autostart()` in `build.rs`:

```toml
[build-dependencies]
cargo-compact = "0.2"
```

```rust
// build.rs
fn main() {
    cargo_compact::autostart();
}
```

Or add it under `[dependencies]` (`cargo-compact = "0.2"`) and skip writing a `build.rs` altogether. Either way:
- **Zero-impact:** skips automatically on `CI=1`, `CARGO_COMPACT_DISABLE=1`, or when the `cargo` shim is already wrapping the build (`CARGO_COMPACT_SHIM_DEPTH`).
- **Helpful, never fatal:** emits one `cargo:warning` if `cargo-compact` isn't installed yet (`cargo install cargo-compact`), and never breaks a build.

### 3. Direct CLI & scripted pipelines

```sh
cargo compact sweep                         # drop artifacts absent from Cargo.lock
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
Core pack/unpack/sweep/CAS behavior is covered by 63 unit and integration tests, while the background daemon and `build.rs` hook still have known rough edges:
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

## Verifiable benchmarks (v0.2.0)

Every number below is produced directly by the checked-in script—run it yourself on a fresh clone (or pass `/path/to/your/project` to measure a copy of your own `target/` without modifying it):

```sh
git clone https://github.com/cawqes3/cargo-compact && cd cargo-compact
./scripts/bench.sh
```

Measured on **13th Gen Intel Core i5-13400F (16 CPU threads), `rustc 1.94.0-nightly (c61a3a44d 2025-12-09)`, NVMe, Linux**, clean debug build of `cargo-compact` (**539 files, 45 dirs, 105.3 MiB / 110,385,538 bytes** uncompressed), default `--level 3 --threads 4`:

| Operation | Wall time | Peak RSS | Disk footprint |
|---|---:|---:|---:|
| Cold pack (`.ccar`, 4 threads) | **0.21 s** | 64.5 MiB | 37.8 MiB |
| Idle repack (no changes) | **0.00 s** | 2.9 MiB | 37.8 MiB (unchanged) |
| Incremental repack (1 file changed) | **0.00 s** | 7.3 MiB | 38.0 MiB (appended) |
| Cold unpack (4 threads, full restore) | **0.05 s** | 13.2 MiB | 105.3 MiB restored |
| Warm unpack (already current) | **0.00 s** | 2.7 MiB | — |
| Shared CAS pack (worktree 1, `--shared --swap`) | **0.18 s** | 17.3 MiB | 28.0 MiB store |
| Shared CAS pack (worktree 2, identical, `--shared --swap`) | **0.05 s** | 14.0 MiB | +127 KiB delta |
| Shared CAS unpack (4 threads) | **0.05 s** | 13.7 MiB | 105.3 MiB restored |

`gc` after deleting worktree 2: pruned 1 stale ref and 1 blob (`129,633` bytes), keeping `495` live blobs intact.

---

## Safety guarantees

`target/` is **never deleted** on `--swap` unless all checks pass:
1. **No unrepresentable entries:** symlinks and special files refuse `--swap` while still writing the archive.
2. **Full decode & hash verification:** every frame/blob is decompressed and 64/128-bit hash-checked after `sync_all()`.
3. **Post-pack drift check:** the tree is re-walked after verification; any file created or modified mid-pack keeps `target/` intact.
4. **Toolchain guard:** `.toolchain` is matched against `rustc -vV` before auto-restoring so switching toolchains triggers a clean cold build instead of `E0514`.

Escape hatches: `CARGO_COMPACT_DISABLE=1` (off for one run), `CARGO_COMPACT_NO_RECLAIM=1` (keep `target/`), `CARGO_COMPACT_NO_RESTORE=1` (skip auto-restore), `CARGO_COMPACT_QUIET=1` (silence hints).

## License

MPL-2.0. See [LICENSE](LICENSE).
