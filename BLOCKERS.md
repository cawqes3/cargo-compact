# Blockers

Open defects and unfinished work, with the evidence behind each. Every entry
names what breaks, why, and what the fix has to preserve. Items are removed
from this file only when a test covers the failure.

Last measured on a 293 MB tree, 2100 files, 10-core machine.

## 1. The daemon never frees the uncompacted bytes — CLOSED

The daemon archived `target/` and left every uncompacted byte on disk. It was
"fixed" by making autostart pass `--swap`, then reverted after measurement.

Deleting the tree makes every later build a cold build. Over 12 real ripgrep
commits:

| config | avg build | avg target | avg archive |
|---|---|---|---|
| stock cargo | 1.35 s | 418 MB | - |
| archive after each build | 1.34 s | 418 MB | 191 MB |
| archive + delete each build | **9.94 s** | 374 MB | 162 MB |

7.4x slower to save 44 MB. Archiving in place costs nothing in build time, so
autostart only archives. Reclaiming the tree stays an explicit `--swap`.

This is where the tool differs from a stale-unit sweeper: sweeping removes
artifacts cargo will never reuse, so the next build is unaffected. Deleting the
whole tree removes artifacts cargo very much does reuse.

**Fix must preserve:** autostart must never delete. `detach()` still forwards
`--swap` when a user asks for it, and the manual path is unaffected.

## 2. Sibling target directories share one archive

`src/packer.rs`:

```rust
pub fn archive_path(target_dir: &Path) -> PathBuf {
    let project = target_dir.parent().unwrap_or(target_dir);
    project.join(ARCHIVE_DIR).join(ARCHIVE_NAME)
}
```

Every target directory under one project maps to the same
`.cargo-compact/target.ccar`, but `src/lockfile.rs` takes the lock inside the
target directory. `target/` and `target2/` therefore take *different* locks and
write the *same* file. Two daemons can clobber each other, and the loser's tree
is deleted against a recovery index that belongs to its sibling.

**Fix must preserve:** single-target projects must keep finding their existing
`target.ccar`. A legacy archive must not be silently claimed by a sibling.

**Fixed.** The archive name now follows the target directory name
(`target.ccar`, `target2.ccar`, …), so a sibling build can neither clobber nor
claim the other's index, and `target/` keeps the established name. Verified:
two packs in one project produced `target.ccar` and `target2.ccar` with one
entry each and distinct paths.

## 3. Compression threads reach only ~64% utilization

A profile of a 0.53 s pack shows 1.36 CPU-seconds of work, i.e. 2.6 of 4 threads
busy. Work is split into batches of at most `BATCH_BYTES` and each batch is a
barrier: the writer cannot start until every frame in the batch is done.

Measured directly, batch wall time is set by the slowest file, not by total
work:

```
batch n=708 took 41 ms
batch n=11  took 43 ms
```

64x the work in the same time. Batching bounds memory (a hard requirement) but
throws away parallelism to do it.

**Fix must preserve:** peak RSS stays under the 100 MB hard cap. Measured today
at 63-73 MB. The in-flight byte budget is what enforces this and must keep
working when batches are replaced by continuous draining.

## 3a. Repeated rebuilds grew the archive without bound -- CLOSED

Appending never reclaims superseded frames, so six rebuilds of one 4 MB
artifact produced a 24 MB archive: linear growth, unbounded. Repack now
measures dead bytes and rebuilds when more than a quarter of the body is
unreachable. Verified: growth now oscillates between 4 and 8 MB instead of
climbing. Covered by `repeated_rebuilds_do_not_grow_the_archive`, which
fails with the threshold disabled.

## 4. Long-distance matching cannot help this format

Recorded because the measurements are easy to misread, and an earlier draft of
this file misread them.

Against a single solid `tar` stream, a wider window looks like a large win:

| window | stream RSS | size |
|---|---|---|
| none | 92 MB | 100.8 MB |
| 8 MB | 34 MB | 87.8 MB (-12.9%) |
| 32 MB | 60 MB | 81.2 MB (-19.4%) |
| 128 MB | 163 MB | 77.9 MB (-22.7%) |

That gain belongs to *solid framing*, not to the window. LDM finds matches
across a frame; this format writes one frame per file, so within any one frame
the window has nothing extra to reach. Measured on the real two-thousand-file
tree with the actual per-file framing:

| config | time | archive |
|---|---|---|
| per-file, no LDM | 899 ms | 128.0 MB |
| per-file, LDM 8 MiB | 1192 ms | 126.7 MB |

**1.0% smaller for 33% more time.** Configuring a window would make the tool
measurably worse, so it is not done. Solid framing of small files is the only
route to that -15.6%, and it costs incremental reuse: one changed file
recompresses its whole block.

**Fix must preserve:** if blocking is ever implemented, reuse for large
artifacts. Only small files may be grouped.

**Not measured:** the decompression side. Unpack peaks at 25 MB today, and any
future window work has to hold that low, because many agents unpacking cold at
once is the scenario the memory cap exists to protect.

## 5. Pack time is ~0.53 s, target is 0.3 s

Profiled contribution of a 0.53 s pack:

| phase | share |
|---|---|
| zstd compression | 61.5% |
| zstd entropy coders | 10.5% |
| profiler overhead | 10.5% |
| unresolved | 5.2% |
| std/alloc | 2.7% |
| our hash | 1.1% |

zstd is ~72% of the work, so parallelism alone bottoms out near 0.34 s. Reaching
0.3 s needs the concurrency fix (3) plus either level 1 (+6% archive) or a
reduction in zstd's own work.

`DEBUG=0` cuts the tree 45% and pack time 55%, but removes backtrace line
numbers, so it is a user decision and not a default.

## 6. Deletion cost is the rebuild, not the unlink — trash cannot help

Asked whether a move to trash makes reclaiming the tree cheaper. Measured on
ripgrep (`target/` = 375 MB, 1386 files, rustc 1.97), warm build after touching
one file:

| tree state | build | delta | freed | ms per MB |
|---|---|---|---|---|
| everything kept | 670 ms | - | - | - |
| `incremental/` removed | 2496 ms | +1.8 s | 133 MB | 13.7 |
| `deps/` removed | 5939 ms | +5.3 s | 198 MB | 26.6 |
| whole `target/` removed | 9844 ms | +9.2 s | 375 MB | 24.5 |

Deleting 1386 files / 375 MB costs **17-19 ms**. That is 0.2% of the 9.2 s
regression; the other 99.8% is cargo finding nothing to reuse. A trash bin
therefore reclaims no build time at all, and — because it only renames within
one filesystem — reclaims no space either. Renaming the tree into a sibling
trash directory measured 2 ms and left all 375 MB readable on disk.

Windows has no better option: `IFileOperation` to the Recycle Bin leaves the
bytes on disk too, and the Recycle Bin is size-capped per volume, so a 15 GB
`target/` would not fit.

No rustc or cargo flag avoids the delete. `cargo build` exposes only
`--target-dir` (relocates the tree) and `--out-dir`. `rustc --out-dir` /
`--emit` / `--save-temps` steer compiler output, not the artifact tree cargo
reuses, and cargo validates real files with real mtimes.

**The lever is scope, not mechanism.** `incremental/` is 35% of the tree and
costs 13.7 ms/MB to drop; `deps/` is 53% of the tree and costs 26.6 ms/MB. A
partial reclaim that removes only `incremental/` buys back 133 MB for 2.5 s,
against 9.8 s for the whole tree. Full `--swap` stays correct but is the
expensive end of the curve, and autostart must still never delete.

## Closed

- **A manual `sweep` deleted from the tree an in-flight `pack` was reading.**
  `sweep_cmd` took no lock; only the daemon coordinated the two, and only
  because it holds the lock around both calls. A standalone `cargo-compact
  sweep` against a tree being packed could remove an artifact mid-read and fail
  the pack after most of it had been compressed. `sweep_cmd` now takes the same
  exclusive lock as `pack_cmd`. Verified against an externally held `flock(2)`:
  `sweep` and `pack` both exit 75 while it is held, 0 once released.
- **Restore ran with no lock at all, against both the packer and itself.**
  `pack_cmd` and the daemon take an exclusive lock, but `unpack` — and the
  shim's automatic restore, which is the path every user hits — took nothing.
  Fixed with split locks under `.cargo-compact/<stem>.lock` (I/O) and
  `.cargo-compact/<stem>.daemon.lock` (single-instance daemon), plus
  `daemon_lock_does_not_block_unpack_while_idle` in `tests/daemon.rs`.
- **`already_current` buffered whole files into `Vec` and lacked an mtime fast-path.**
  Replaced with `(len, mtime)` fast-path + 128 KiB streaming hash, cutting warm
  restore check peak RSS to ~4.1 MiB. Covered by
  `unpack_already_current_uses_mtime_fast_path_and_streaming_hash` in `tests/store.rs`.
- **Windows compilation broke on `DEFAULT_FILE_MODE` and `build.rs`/`--watch` gaps.**
  Moved `DEFAULT_FILE_MODE` into `archive.rs`, switched `build.rs` `parent_pid()`
  to POSIX `getppid(2)` + `CI` + `CARGO_COMPACT_SHIM_DEPTH` skip, implemented
  real `--watch` loop, and added GitHub Actions CI for Linux, macOS, and Windows.
  `pack_cmd` and the daemon take an exclusive lock, but `unpack` — and the
  shim's automatic restore, which is the path every user hits — took nothing.
  Two separate hazards:
  1. In-place appending. Between the first fresh frame and the new footer the
     end of the file is still the *old* index, so a reader landing in that
     window decodes a torn footer and silently skips the tree, turning the next
     build cold.
  2. Two restores at once. `extract_file` truncates before it writes, so an
     interleaved pair can leave a partially written artifact.

  A shared lock would have fixed (1) and left (2). `unpack` therefore takes the
  lock *exclusively*. Blocking forever would have been a regression, though: the
  daemon takes the lock and *then* waits up to 600 s for the build that spawned
  it to exit, so an unbounded restore would have stalled every build overlapping
  that window. Restore waits at most 20 s and then skips, which costs a cold
  build instead of a stall. Measured against an externally held `flock(2)`:
  exits after 20013 ms with "archive busy; skipping restore", and a later build
  restores normally once the lock is free. Covered by
  `a_reader_waits_for_a_writer_holding_the_lock` (ablation: fails when the
  reader uses `try_lock` instead of `lock`). The lock is `flock`-based, so the
  test uses two threads rather than two processes; intra-process exclusion is
  exactly what it exercises.
- **Every repack rewrote the whole archive, so the append path was dead code.**
  `pack()` wrote into `target.ccar.tmp` while passing the real `target.ccar` as
  the previous archive. `append_start` refuses unless the path being written
  *is* the previous archive, so the two never matched and every repack copied
  every unchanged frame. The README's "a repack appends; it never rewrites" was
  false, and the tests did not notice because they called `pack_dir` directly
  with matching paths. In-place writing is now the default and staging is used
  only when there is no previous archive to extend. Measured on a live project:
  a two-file change wrote 5342 bytes of a 26743-byte archive. Covered by
  `a_repack_extends_the_archive_instead_of_rebuilding_it` (ablation: fails
  against the staging path).
- **The fix above exposed a deletion bug on the error path.** `pack_staged`
  removed its output path on failure. That was right for a staging file and
  catastrophic when the path was the archive itself, which is where the
  previous archive lives. It now removes only a path that is not the previous
  archive. Covered by `empty_pack_keeps_the_previous_archive_intact`.
- **A directory-only pack could still clobber a full archive.** The in-place
  path had no protection against publishing an index with no files in it over a
  good archive. `pack_dir` now refuses before the sink opens. Covered by the
  same test.
- **Help text described a format the code no longer used.** It advertised
  `tar+zstd ... target/<profile>.tar.zst` and `--swap` as deleting "the profile
  dir". It now names `.cargo-compact/target.ccar` and `target/`.
- **`resolve_profile` probed for `<profile>.tar.zst`**, which nothing has
  written since the archive format changed.
- **Failed pack stranded a full-size `target.tmp`.** Fixed with a `Drop` guard
  on `Sink`. Covered by `failed_pack_leaves_no_temp_archive`.
- **No fsync before deleting the tree.** `flush()` on a raw `File` is a no-op,
  so the archive looked durable and was not. Now `sync_all` on the archive and
  its parent directory.
- **Tree deleted without re-reading the archive.** The index is now decoded and
  every frame span bounds-checked before any delete.
- **TOCTOU: files written during the pack were deleted.** Now the tree is
  re-walked and the swap refuses if anything appeared or changed. Covered by
  `drift_after_pack_reports_a_file_that_appeared_late`.
- **Dropped compression errors shifted frames onto the wrong files.** Failures
  now propagate with the path that caused them.
- **Shrinking repack left a stale footer.** The file is now truncated to the new
  footer. Covered by `shrinking_repack_commits_the_new_footer`.
- **Symlink could pass the idle check** via its target's metadata and then be
  deleted. Covered by `symlink_cannot_pass_the_idle_check`.
- **Byte-at-a-time hash** cost ~40% of pack time. Replaced; pack 0.65 -> 0.53 s.

## Fixed: the shim could exec itself

`real_cargo()` identified the installed shim by comparing inodes against the
running binary. That holds when the shim symlinks to you and fails when it is a
*different build* — the normal case, since `~/.local/bin/cargo` pointed at an
older install. The shim was then taken for real cargo and `run` handed the call
back to it forever.

Measured: `cc-bin run` in a directory with no `Cargo.toml` spun
`~/.local/bin/cargo locate-project` in a self-feeding chain and hung until
`timeout 20` killed it. `cc-bin restore` in the same directory exited instantly,
because it never reaches `real_cargo()`.

Two probes were tried and both failed for the same reason: the installed shim
predates `--version` *and* the `CARGO_COMPACT_PROBE` flag, so every question
asked of it came back as either "unknown flag" or as real cargo's own answer.

**What works:** resolve the candidate and inspect the symlink's *target* name
(`cargo-compact`/`cargo_compact`). That needs no cooperation from the other
binary and holds across versions. `--version` and a `CARGO_COMPACT_SHIM_DEPTH`
counter were added as defence in depth for shims new enough to honour them.
Reproduced as a 20.4 s hang; now 0.059 s in the same directory, and a real
`cargo-compact run build` goes through to a finished build in 194 ms.

**Still true:** a shim invoked as `cargo` must find the real toolchain. The
target-name check is a heuristic — a user who renames the installed binary to
something else defeats it, and the depth counter is then the only backstop.
