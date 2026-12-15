# Size experiments (v0.4 cycle)

Every candidate was measured **before** being implemented; only what moved the
numbers was kept. Host: Fedora, NVMe btrfs, zstd level 3 unless noted.
Re-run commands are listed per experiment.

## Kept

### 1. Cargo-aware generation sweep (`cargo compact sweep`, daemon, shim reclaim)
`sweep` used to drop only crates missing from `Cargo.lock`. It now also removes
stale *generations* (one generation = one metadata hash) in `deps/`, `build/`
(both the flat `pkg-<hash>` and the newer `pkg/<hash>/` layouts) and
`incremental/` (`crate-<13 base36>`): newest 2 per crate always stay, anything
within 1 h of the newest stays (`CARGO_COMPACT_GEN_WINDOW_SECS`). Removal can
only cost a rebuild, never correctness. Requires a `Cargo.lock`.

Real project (`std-valuelist/backend`, 6 old test-binary generations, months of
history), unpack → `sweep` dev+release → repack in place:

| step | raw | archive |
|---|---|---|
| before (v0.3.0) | 15.31 GiB | **5.86 GB** |
| after generation sweep | 7.4 GiB on disk | **3.66 GB** (-37 %) |

Repack of the swept tree reused 26,074 frames.

Safety guard (from CodeRabbit review): only stems naming exactly **one**
package in `Cargo.lock` are generation-swept. Test binaries shared by many
workspace members, multi-version crates and custom build scripts are never
touched, and no lockfile means no generation sweep. This guard cost ~0.2 GB
(3.43 -> 3.66 GB) versus the unguarded first version.

### 2. Dead-frame accounting bug fix (archive repack)
Frames of files that vanished from the tree (e.g. swept) counted as *live* when
deciding whether to compact the append-only archive, so sweeping then repacking
left the archive at full size (measured 5584 MiB after deleting 9 GiB).
Now only files still present count; the archive is rebuilt once ⅛ is dead.
Test: `repack_after_deletion_reclaims_removed_files`.

## Rejected after measurement

### 3. Zstd long-distance matching — rejected
`zstd -3` vs `zstd -3 --long=27` on real release artifacts:

| file | L3 | L3 + LDM | L9 + LDM |
|---|---|---|---|
| `ruilc` (51.0 MB ELF) | 18.30 MB | 18.25 MB (-0.3 %) | 16.53 MB |
| `libwasmtime.rlib` (22.3 MB) | 6.10 MB | 6.05 MB (-0.8 %) | 5.66 MB |
| `libwasmparser.rlib` (23.9 MB) | 4.47 MB | 4.35 MB (-2.7 %) | 4.09 MB |

≤3 % while forcing every decoder to allocate a 128 MiB window. Not worth it.
Higher *level* is the lever (≈ -10 % at L9): `--level 9` already exists.

### 4. x86-64 BCJ pre-filter — rejected
`scripts/experiments/bcj.py` (E8/E9 relative→absolute) then `zstd -3`:

| file | plain L3 | BCJ + L3 |
|---|---|---|
| `ruilc` | 18.30 MB | 17.71 MB (-3.2 %) |
| `libwasmtime.rlib` | 6.10 MB | 6.15 MB (**+0.8 %**) |
| `libwasmparser.rlib` | 4.47 MB | 4.54 MB (**+1.5 %**) |

`.rlib`s are relocatable objects (call targets are relocations, not rel32), so
the filter only helps linked executables and hurts the rest. (An `xz --x86`
run looked 14 % better, but that was LZMA, not the filter.)

### 5. FastCDC content-defined chunking in the CAS — rejected
`scripts/experiments/cdc_sim.rs` (gear-hash CDC, exact-chunk dedup + zstd 3 per
unique chunk) over 8 debug test binaries of this crate (113.1 MB raw):

| scheme | size |
|---|---|
| whole-file zstd (today) | 26.9 MB |
| CDC 16 KiB avg + dedup | 31.4 MB (**+17 %**) |
| CDC 64 KiB avg + dedup | 29.7 MB (**+10 %**) |

Chunks that differ only in addresses never match exactly, and compressing small
chunks independently loses context. Chunking is a net loss on this data.

### 6. Delta against a sibling generation (`zstd --patch-from`) — rejected
Small same-crate test binaries shrink 42-44 % against a sibling (3.55 -> 2.05 MB).
But on the real swept `std-valuelist/backend` target, every file >= 1 MiB with a
same-name older generation (246 pairs, delta vs the newest generation): plain
zstd-3 **265 MiB** -> delta **189 MiB**. That is **76 MiB of a 3,270 MiB
archive (2.3 %)** for an archive-format change and an unpack dependency order.
Generation sweeping already removed most of what delta would have saved.

### 7. More unpack threads — kept (filesystem-dependent)
Warm unpack of the same 7.4 GiB / 26k-file tree, 16 cores:

| target fs | 1 thread | 4 threads (old cap) | 16 threads |
|---|---|---|---|
| tmpfs | 8.18 s | 2.20 s | **1.11 s** |
| btrfs `compress=zstd:1` NVMe | - | 7.19 s | 6.71 s (8 threads: 6.59 s) |

On btrfs the write path is the limit: `cp -r` of the files 7.27 s, four parallel
raw 1.8 GB writers 12.7 s. RSS grows 23 -> 56 MB. The old cap of 4 was inherited
from the pack path (where it bounds compression memory) and never measured for
unpack. Default is now `min(cores, 16)`.

## Compile-time debuginfo (`cargo compact config`)
This crate's own `cargo test --all-targets` target dir, tar + zstd 3:

| `profile.dev.debug` | on disk | packed |
|---|---|---|
| full | 253 MiB | 66 MiB |
| line-tables-only | 203 MiB | 55 MiB (**-17 %**) (what option 2 now writes) |
| none | 111 MiB | 34 MiB (**-48 %**) |

The "3-4×" estimate did not hold; the config prompt now states the measured
numbers instead of "~40 %".
