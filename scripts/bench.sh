#!/usr/bin/env bash
# Reproducible benchmark for cargo-compact.
#
# Usage:
#   ./scripts/bench.sh                  # clean build of this repo -> full v0.2.0 benchmark
#   ./scripts/bench.sh /path/to/project # benchmark a copy of <project>/target without mutating it
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${COMPACT_BIN:-$ROOT/target/release/cargo-compact}"
LEVEL="${LEVEL:-3}"
THREADS="${THREADS:-4}"

if [ ! -x "$BIN" ]; then
  echo "building release binary..." >&2
  CARGO_COMPACT_DISABLE=1 cargo build --release --manifest-path "$ROOT/Cargo.toml" >&2
fi

B="/tmp/cc-bench-verify-$$"
rm -rf "$B"
trap 'rm -rf "$B"' EXIT
mkdir -p "$B/wt1" "$B/wt2" "$B/store"

if [ "${1:-}" != "" ]; then
  proj="$(cd "$1" && pwd)"
  src_target="${CARGO_TARGET_DIR:-$proj/target}"
  [ -d "$src_target" ] || { echo "no target dir at $src_target; run a build first" >&2; exit 2; }
  echo "copying $src_target to scratch..." >&2
  cp -a "$src_target" "$B/wt1/target"
else
  echo "running clean debug build of cargo-compact in scratch..." >&2
  CARGO_COMPACT_DISABLE=1 CARGO_TARGET_DIR="$B/wt1/target" cargo build --manifest-path "$ROOT/Cargo.toml" --quiet
fi

rm -f "$B/wt1/target/.cargo-compact.lock" "$B/wt1/target/.cargo-compact.stamp"
cp -a "$B/wt1/target" "$B/wt2/target"

FILES="$(find "$B/wt1/target" -type f | wc -l)"
DIRS="$(find "$B/wt1/target" -type d | wc -l)"
RAW_BYTES="$(du -sb "$B/wt1/target" | cut -f1)"
RUSTC_VER="$(rustc --version)"
CPUS="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo unknown)"

fmt_mib() {
  awk -v b="$1" 'BEGIN { printf "%.1f MiB", b / (1024 * 1024) }'
}

fmt_kib() {
  awk -v b="$1" 'BEGIN { printf "%.0f KiB", b / 1024 }'
}

TIME_BIN=""
if command -v /usr/bin/time >/dev/null 2>&1 && /usr/bin/time -f "%e" true >/dev/null 2>&1; then
  TIME_BIN="/usr/bin/time"
fi

LAST_TIME=""
LAST_RSS="n/a"

measure() {
  local tmp_err
  tmp_err="$B/time.err"
  if [ -n "$TIME_BIN" ]; then
    "$TIME_BIN" -f "%e %M" -o "$tmp_err" "$@" >/dev/null 2>&1
    local sec kb
    read -r sec kb < "$tmp_err"
    LAST_TIME="${sec} s"
    LAST_RSS="$(awk -v k="$kb" 'BEGIN { printf "%.1f MiB", k / 1024 }')"
  else
    local t0 t1 ms
    t0="$(date +%s%N)"
    "$@" >/dev/null 2>&1
    t1="$(date +%s%N)"
    ms="$(( (t1 - t0) / 1000000 ))"
    LAST_TIME="$(awk -v m="$ms" 'BEGIN { printf "%.2f s", m / 1000.0 }')"
    LAST_RSS="n/a"
  fi
}

# 1. Cold pack (.ccar)
measure "$BIN" pack --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt1/target"
t_cold_pack="$LAST_TIME"
r_cold_pack="$LAST_RSS"
ccar_bytes="$(du -sb "$B/wt1/.cargo-compact/target.ccar" | cut -f1)"

# 2. Idle repack
measure "$BIN" pack --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt1/target"
t_idle="$LAST_TIME"
r_idle="$LAST_RSS"

# 3. Incremental 1-file repack
one_file="$(find "$B/wt1/target" -type f -name '*.rmeta' -print -quit)"
[ -n "$one_file" ] || one_file="$(find "$B/wt1/target" -type f -print -quit)"
printf 'x' >> "$one_file"
measure "$BIN" pack --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt1/target"
t_inc="$LAST_TIME"
r_inc="$LAST_RSS"
inc_bytes="$(du -sb "$B/wt1/.cargo-compact/target.ccar" | cut -f1)"

# 4. Cold unpack
rm -rf "$B/wt1/target"
measure "$BIN" unpack --target-dir "$B/wt1/target"
t_cold_unpack="$LAST_TIME"
r_cold_unpack="$LAST_RSS"

# 5. Warm unpack
measure "$BIN" unpack --target-dir "$B/wt1/target"
t_warm_unpack="$LAST_TIME"
r_warm_unpack="$LAST_RSS"

# 6. Shared CAS pack (worktree 1)
rm -rf "$B/wt1/.cargo-compact"
measure env CARGO_COMPACT_STORE="$B/store" "$BIN" pack --shared --swap --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt1/target"
t_shared1="$LAST_TIME"
r_shared1="$LAST_RSS"
store_after1="$(du -sb "$B/store" | cut -f1)"

# 7. Shared CAS pack (worktree 2, identical)
measure env CARGO_COMPACT_STORE="$B/store" "$BIN" pack --shared --swap --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt2/target"
t_shared2="$LAST_TIME"
r_shared2="$LAST_RSS"
store_after2="$(du -sb "$B/store" | cut -f1)"
delta_bytes="$(( store_after2 - store_after1 ))"

# 8. Shared CAS unpack (worktree 2)
measure env CARGO_COMPACT_STORE="$B/store" "$BIN" unpack --target-dir "$B/wt2/target"
t_shared_unpack="$LAST_TIME"
r_shared_unpack="$LAST_RSS"

# 9. GC after deleting worktree 2
rm -rf "$B/wt2"
gc_json="$(CARGO_COMPACT_STORE="$B/store" "$BIN" gc --json)"

echo
echo "Environment : $RUSTC_VER | $CPUS CPU threads | level=$LEVEL threads=$THREADS"
echo "Tree        : $FILES files ($DIRS dirs), $(fmt_mib "$RAW_BYTES") ($RAW_BYTES bytes) uncompressed"
echo
echo "| Operation | Wall time | Peak RSS | Disk footprint |"
echo "|---|---:|---:|---:|"
echo "| Cold pack (\`.ccar\`, $THREADS threads) | **$t_cold_pack** | $r_cold_pack | $(fmt_mib "$ccar_bytes") |"
echo "| Idle repack (no changes) | **$t_idle** | $r_idle | $(fmt_mib "$ccar_bytes") (unchanged) |"
echo "| Incremental repack (1 file changed) | **$t_inc** | $r_inc | $(fmt_mib "$inc_bytes") (appended) |"
echo "| Cold unpack ($THREADS threads, full restore) | **$t_cold_unpack** | $r_cold_unpack | $(fmt_mib "$RAW_BYTES") restored |"
echo "| Warm unpack (already current) | **$t_warm_unpack** | $r_warm_unpack | — |"
echo "| Shared CAS pack (worktree 1, \`--shared --swap\`) | **$t_shared1** | $r_shared1 | $(fmt_mib "$store_after1") store |"
echo "| Shared CAS pack (worktree 2, identical, \`--shared --swap\`) | **$t_shared2** | $r_shared2 | +$(fmt_kib "$delta_bytes") delta |"
echo "| Shared CAS unpack ($THREADS threads) | **$t_shared_unpack** | $r_shared_unpack | $(fmt_mib "$RAW_BYTES") restored |"
echo
echo "GC after removing worktree 2: $gc_json"
