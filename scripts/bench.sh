#!/usr/bin/env bash
# Benchmark cargo-compact on a project: plain build vs sweep+pack --swap.
#
# Usage: scripts/bench.sh <project-dir> [build-args...]
# Prints one JSON line per stage on stdout; human notes go to stderr.
set -euo pipefail

COMPACT="${COMPACT_BIN:-$(cd "$(dirname "$0")/.." && pwd)/target/release/cargo-compact}"
proj="${1:?project dir required}"
shift || true
build_args=("$@")

cd "$proj"
[ -f Cargo.toml ] || { echo "no Cargo.toml in $proj" >&2; exit 2; }

target="${CARGO_TARGET_DIR:-$proj/target}"
[ -d "$target" ] || { echo "no target dir yet; run a build first" >&2; exit 2; }

archive="$proj/.cargo-compact/target.tar.zst"
bytes() { [ -e "$1" ] && du -sb "$1" 2>/dev/null | cut -f1 || echo 0; }

before=$(bytes "$target")
echo "measured target: $(numfmt --to=iec "$before") ($before bytes)" >&2

t0=$(date +%s%N)
"$COMPACT" sweep --json --target-dir "$target" > /tmp/cc_bench_sweep.json
t1=$(date +%s%N)
after_sweep=$(bytes "$target")

t2=$(date +%s%N)
swap_flag=()
[ "${SWAP:-0}" = "1" ] && swap_flag=(--swap)
"$COMPACT" pack "${swap_flag[@]}" --level "${LEVEL:-6}" --json --target-dir "$target" > /tmp/cc_bench_pack.json
t3=$(date +%s%N)
after_pack=$(bytes "$target")
archive_bytes=$(bytes "$archive")
[ -n "$archive_bytes" ] || archive_bytes=0

printf '{"project":"%s","before":%d,"after_sweep":%d,"target_after":%d,"archive":%d,"sweep_ms":%d,"pack_ms":%d,"sweep":%s,"pack":%s}\n' \
  "$proj" "$before" "$after_sweep" "$after_pack" "$archive_bytes" \
  "$(( (t1 - t0) / 1000000 ))" "$(( (t3 - t2) / 1000000 ))" \
  "$(cat /tmp/cc_bench_sweep.json)" "$(cat /tmp/cc_bench_pack.json)"

echo "sweep freed: $(numfmt --to=iec "$(( before - after_sweep ))")" >&2
echo "archive: $(numfmt --to=iec "$archive_bytes") at $archive" >&2
echo "target left on disk: $(numfmt --to=iec "$after_pack")" >&2
echo "restore with: $COMPACT unpack --target-dir $target" >&2
