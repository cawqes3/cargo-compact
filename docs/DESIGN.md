# cargo-compact design

## What it is

A zero-bloat Rust crate and `cargo` shim (`std` + `zstd`) designed so 10+ parallel coding agents and local developers do not exhaust disk or RAM with duplicate `target/` directories.

## Non-goals

- No clap, no toml, no serde in the shipped crate.
- No `/tmp` staging in library or runtime paths (all staging stays on the destination filesystem).
- No whole-file `Vec` buffering for large artifacts or warm restore checks.

## Architecture

1. **Sweep (`sweep.rs`)** — prunes artifacts in `<target>/<profile>/deps` whose crate stem is absent from `Cargo.lock`. Build scripts are never removed.
2. **Per-project container (`archive.rs`, `format.rs`, `compress.rs`)** — `.cargo-compact/<stem>.ccar` (`CCARLOG1`): header + per-file zstd frames + index + footer. Incremental repacks reuse unchanged frames in place via append, compacting once dead bytes exceed 1/8 of the body.
3. **Shared CAS store (`store/`)** — `.cargo-compact/<stem>.ccidx` (`CCARCAS1`) + `<store>/blobs/<2hex>/<128bit_hash>-<raw_len>.zst` + `<store>/refs/*.ref`. Deduplicates identical artifacts across 10+ agent worktrees; `gc` removes unreferenced blobs after worktrees are deleted.
4. **Parallel streaming unpack (`extract.rs`)** — `(len, mtime)` fast-path + 128 KiB chunked hash fallback, followed by parallel streaming decompression across up to 4 workers.
5. **Split locking (`lockfile.rs`)** — `.cargo-compact/<stem>.daemon.lock` enforces single-instance daemons while `.cargo-compact/<stem>.lock` protects archive/tree I/O without stalling builds behind an idle wait.
6. **Shim & daemon (`cli/shim.rs`, `cli/daemon.rs`)** — auto-restores with stderr progress hints before build-shaped commands and spawns detached `--swap` reclaim afterwards (logging errors to `.cargo-compact/<stem>.log`).
