# cargo-compact

Keep Rust `target/` dirs small. Add the dependency and forget it: a one-shot
daemon waits for your build to go idle, then compresses the whole tree into a
single archive outside `target/`. `cargo compact` works the same from a shell or
an agent.

Rust standard library plus `zstd`. No clap, no serde, no toml.

> **Status: v1.** The archive format and CLI are stable enough to use, and the
> incremental path is where the work went. Cold pack is still single-threaded,
> and the numbers below reflect that honestly.

## What it does

1. **Sweep** — removes artifacts in `target/*/deps` whose crate is absent from
   `Cargo.lock`. Build scripts are never touched.
2. **Pack** — writes every file into `.cargo-compact/target.ccar`, one zstd
   frame per file, deliberately *outside* `target/`.
3. **Swap** — with `--swap`, `target/` is deleted outright. No raw binaries
   remain on disk; only the archive.
4. **Unpack** — recreates `target/` from the archive, including when the
   directory does not exist at all.

The container is a single file: header, concatenated per-file frames, an index,
and a footer. One frame per file is what makes packing incremental — an
unchanged file's compressed bytes are copied into the new archive rather than
recompressed. Empty directories are recorded too, so `build/*/out` still exists
after a restore.

## Measured

Machine: **Intel i5-13400F, 10 cores / 16 threads, NVMe, 31 GB RAM, Linux.**
Tree: 7091 files, 2.3 GB uncompressed, from a real project. Nothing else
running on the box during measurement.

| operation | result |
|---|---:|
| cold pack (no previous archive) | 11.7 s |
| cold pack, 1 thread | 10.1 s |
| cold pack, 14 threads | **4.4 s**, 1.6 GB peak RSS |
| repack, nothing changed | **0.02 s** |
| repack, one file changed | **0.08 s** |
| unpack | 2.35 s, 6.3 MB peak RSS |
| archive (the incremental cache) | 917 MB |

The cache is one file: `917 MB` covering the `2.3 GB` tree. That is what
incremental repacking reads instead of the tree.

Three things worth stating plainly:

- **A repack appends instead of rewriting.** Reused frames stay at their
  existing offset and are never copied, so a one-file change writes one frame
  plus the index. That is why it costs 0.08 s and not a full pass over 960 MB.
  Appending leaves superseded frames behind, so once an eighth of the body is
  unreachable the next repack compacts instead of extending; that bounds the
  archive instead of letting it grow with every rebuild.

The append path is exercised by `a_repack_extends_the_archive_instead_of_rebuilding_it`,
which asserts that an unchanged frame keeps its offset and that a one-file
change grows the archive by far less than its own size.
- **An idle repack does no I/O.** If every path has the same size and mtime, the
  archive is left alone entirely (0.02 s, no rewrite). This is measured, not
  inferred: the archive's inode is unchanged afterwards.

## Memory stays flat

Compression is capped regardless of how large the tree is, because the cost of
getting that wrong lands on a machine already running several builds:

| case | peak RSS |
|---|---:|
| 239 MB single artifact | **5.8 MB** |
| 86 MB tree, 30 artifacts | 60 MB |
| 10 packs concurrently, 16 MB each | ~38 MB each |

The large-artifact case is the one that matters: a file above the buffer
threshold streams through a spool file instead of being read into a `Vec`, so a
single artifact never costs its own size in memory. Before that change the same
144 MB file peaked at 299 MB.

Ten simultaneous packs therefore cost roughly 380 MB in total, not a gigabyte
each — which is the difference between running alongside other builds and
starving them.
- **Cold pack scales by file, not by byte.** Threads compress distinct files in
  parallel, so a tree dominated by one huge artifact gains less. Peak memory is
  about `threads x largest artifact`, not the tree size.

Not yet improved: the 917 MB is single-archive compression only. Identical
artifacts are stored per archive rather than deduplicated across projects; a
content-addressed store is the planned v2.

Repacking recompresses only what changed: unchanged files reuse their compressed
frames, so cost tracks churn rather than tree size. Restore is lossless and
verified by `diff -r` against the live tree (0 differences).

## Add to a project

```sh
cargo install cargo-compact   # needed once, so the build hook can find it
```

```toml
[dependencies]
cargo-compact = "0.1"
```

Adds a build-script hook that starts a one-shot daemon for the consuming
project: it waits for the tree to idle, sweeps, packs, exits. Nothing is
remembered and nothing is configured by hand.

**The hook runs the installed binary.** A library dependency never builds this
crate's binary, so the build script looks for `cargo-compact` in the local
`target/<profile>/` first and then on `PATH`. If it is not installed, the hook
prints one line and does nothing — the build still succeeds. This is why
`cargo install` comes first above.

The daemon is best-effort by design: a missing binary or a read-only target dir
never fails the build. To make one build skip it:

```sh
CARGO_COMPACT_DISABLE=1 cargo build
```

To turn it off permanently, depend on the crate without default features:

```toml
cargo-compact = { version = "0.1", default-features = false }
```

## What happens to `target/` during a normal session

With the shim in place (a `cargo` on `PATH` that points at this binary), the
tree does not stay on disk:

1. `cargo build` runs normally and writes an ordinary `target/`.
2. After cargo exits successfully, a detached daemon packs the tree and then
   deletes it. Only the archive remains.
3. The next `cargo build` restores the archive first, so rustc still sees every
   artifact at the path it expects.

That is why a build can appear to "lose" its `target/` mid-session: it was
reclaimed, and the next build puts it back. The tree is never deleted unless
the archive has been decoded and hash-checked against it, and every archive is
named after its target directory (`target.ccar`, `target2.ccar`), so two
target dirs in one project cannot clobber each other.

If a build is in progress when the daemon starts, the pack refuses to swap:
coverage is re-walked after archiving, and a file that appeared or changed in
the meantime keeps `target/` in place. A pack that fails any check leaves the
tree exactly as it was.


For command-line use, add an alias so the common case is one letter:

```toml
# .cargo/config.toml
[alias]
cx = "compact"
```

Then `cargo cx pack --swap`, `cargo cx unpack`.

## CLI

```sh
cargo compact sweep                # drop artifacts not in Cargo.lock
cargo compact pack  [--swap]       # target/ -> .cargo-compact/target.ccar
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
{"files":7091,"reused":7091,"recompressed":0,"packed_bytes":960807249}
```

`reused` and `recompressed` are per-file counts, so a repack that touched one
file reports exactly one recompression.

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
   concurrent builds never race on packing. A single-instance lock
   (`File::try_lock`) enforces this; the kernel drops it if a holder crashes, so
   a crash cannot leave a stale lock behind.
3. Lower `--level` and cap `--threads` if compaction competes with builds.

No external cache daemon is required. There is no safe way to share rustc's
heap, and none is needed: the page cache already does the sharing that matters.

## Known limits

- Cold pack is single-threaded (see above).
- `--threads` is accepted and reported by `doctor` but does not yet affect
  compression.
- One archive per project. A content-addressed store shared across projects is
  the planned v2, not present in v1.

## License

MPL-2.0. Forking and commercial use are allowed; changes to these files stay
under the same license. See `LICENSE`.
