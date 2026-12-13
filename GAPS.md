# Gaps

## [ ] FUSE mount is not implemented
`pack --swap` deletes the tree, so the next build needs an explicit `unpack`.
True zero-extraction access would need squashfuse, which is not a dependency
and is not installed in this environment. Tracked as future work.

## [ ] sweep can drop patched path overrides
A crate removed from `Cargo.lock` but still referenced by `[patch]` or a path
override may be swept. The cost is a rebuild, never data loss, but it should be
detected by cross-checking the manifest.

## [ ] incremental caches are never pruned
`target/debug/incremental` is reported by `doctor` but never swept. Generation-
based pruning would handle it; we deliberately do not, because incremental state
is live and hard to classify safely.

## [ ] config writes a file rustc does not read
`cargo compact config` writes `.cargo/compact.toml`, which rustc ignores. The
useful artifact is the printed `.cargo/config.toml` snippet. Writing it directly
would overwrite user configuration, so it stays manual.

## [ ] no pure-Rust tar/zstd decoder
`pack` and `unpack` pipe between the system `tar` and `zstd` binaries, so both
must be on `PATH` and installed by the user. They are present on every Linux and
macOS box and on Windows via Git for Windows, but a bundled decoder would remove
that requirement.

## [ ] compaction is eager, not lazy
`pack` reads the whole tree and `unpack` writes it all back; restoring one rlib
restores everything. Lazy access needs an indexed container with per-file zstd
frames. This is the main remaining piece of real work.

## [ ] no reproducible benchmark harness
Measurements were taken ad hoc and are not in this tree. A checked-in harness
that builds a fixed project with and without compaction is missing.

## [ ] no Windows lock liveness check
`pid_alive` returns `true` on non-Linux, so a stale lock blocks one run after a
crash. Harmless but inelegant.
