#!/usr/bin/env bash
# Multi-worktree stress benchmark simulating 10 parallel agents on a large Rust workspace.
#
# Measures:
#   1. Cold shared pack (wt0, --shared --swap)
#   2. Warm 1-file incremental pack (wt0, --shared --swap)
#   3. 10-way parallel --shared --swap thundering herd (wt0..wt9)
#   4. Shim interrupt latency mid-pack
#   5. Concurrent gc + 4-way pack_shared safety
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${COMPACT_BIN:-$ROOT/target/release/cargo-compact}"
LEVEL="${LEVEL:-3}"
THREADS="${THREADS:-4}"

if [ ! -x "$BIN" ]; then
  echo "building release binary..." >&2
  CARGO_COMPACT_DISABLE=1 cargo build --release --manifest-path "$ROOT/Cargo.toml" >&2
fi

CACHE_ROOT="${STRESS_BASE:-${XDG_CACHE_HOME:-$HOME/.cache}}"
if mkdir -p "$CACHE_ROOT" 2>/dev/null; then
  B="$CACHE_ROOT/cc-stress-bench-$$"
else
  B="/tmp/cc-stress-bench-$$"
fi
rm -rf "$B"
trap 'rm -rf "$B"' EXIT
mkdir -p "$B/store"
FS_TYPE="$(df -T "$B" | awk 'NR==2 {print $2}')"

echo "generating 10-worktree stress tree (~1.8 GiB across ~13,210 files)..." >&2
RUSTC_RELEASE="$(rustc -vV | awk -F': ' '/^release: /{print $2}')"
python3 - "$B" "$RUSTC_RELEASE" <<'PY'
import os, sys, shutil, hashlib

base = sys.argv[1]
rustc_rel = sys.argv[2]
wt0_deps = os.path.join(base, "wt0", "target", "debug", "deps")
os.makedirs(wt0_deps, exist_ok=True)

# Build a 320 KiB block with realistic ~2.5:1 compressibility (mixed code/data + strings)
noise = bytearray()
h = b"ruil-seed-0"
while len(noise) < 160 * 1024:
    h = hashlib.sha256(h).digest()
    noise.extend(h)
syms = (b"_ZN4ruil7compiler4ast12ExprKindE\x00\x01\x02\x03" * 5120)[: 160 * 1024]
# Interleave 4 KiB pages: ~50% pseudorandom object code, ~50% symbol/metadata tables
pool = bytearray()
for off in range(0, 160 * 1024, 4096):
    pool.extend(noise[off : off + 4096])
    pool.extend(syms[off : off + 4096])
pool = bytes(pool) * 2  # 640 KiB sliceable template

# 1,200 shared dependency files (~150 MiB total, mix of 8 KiB - 256 KiB)
for i in range(1200):
    size = 8192 + ((i * 37) % 248) * 1024  # 8 KiB to 255 KiB
    header = f"SHARED_DEP_{i:04d}_".encode()
    off = (i * 1031) % (300 * 1024)
    chunk = (header + pool[off : off + size])[:size]
    with open(os.path.join(wt0_deps, f"libdep_{i:04d}-deadbeef{i:04x}.rlib"), "wb") as f:
        f.write(chunk)

for w in range(1, 10):
    shutil.copytree(wt0_deps, os.path.join(base, f"wt{w}", "target", "debug", "deps"))

def add_unique(wt_idx):
    tdir = os.path.join(base, f"wt{wt_idx}", "target", "debug")
    deps = os.path.join(tdir, "deps")
    # 120 unique per-worktree crate artifacts (~18 MiB)
    for j in range(120):
        size = 16384 + ((j * 53 + wt_idx * 17) % 240) * 1024
        tag = f"WT{wt_idx}_CRATE_{j:04d}_".encode()
        off = ((wt_idx * 97 + j * 53) * 1009) % (300 * 1024)
        data = (tag + pool[off : off + size])[:size]
        with open(os.path.join(deps, f"libruil_{j:04d}-cafe{wt_idx:02x}{j:02x}.rlib"), "wb") as f:
            f.write(data)
    # 12 MiB main compiler binary (with unique chunks per 256 KiB)
    bin_path = os.path.join(tdir, "ruil")
    with open(bin_path, "wb") as f:
        for k in range(48):
            chunk_tag = f"RUIL_BIN_WT{wt_idx}_SEG{k:02d}_".encode()
            off = ((wt_idx * 13 + k * 7) * 4099) % (64 * 1024)
            f.write(chunk_tag)
            f.write(pool[off : off + (256 * 1024) - len(chunk_tag)])
    # Cargo .rustc_info.json marker matching current host rustc
    with open(os.path.join(base, f"wt{wt_idx}", "target", ".rustc_info.json"), "w") as f:
        f.write('{"rustc_fingerprint":1,"outputs":{"rustc_version":{"stdout":"rustc ' + rustc_rel + '\\nrelease: ' + rustc_rel + '\\n"}}}')

for w in range(10):
    add_unique(w)
PY

FILES_WT0="$(find "$B/wt0/target" -type f | wc -l)"
BYTES_WT0="$(du -sb "$B/wt0/target" | cut -f1)"
TOTAL_BYTES_10="$(du -sb "$B"/wt*/target | awk '{s+=$1} END {printf "%.0f", s}')"

fmt_mib() {
  awk -v b="$1" 'BEGIN { printf "%.1f MiB", b / (1024 * 1024) }'
}

TIME_BIN=""
if command -v /usr/bin/time >/dev/null 2>&1 && /usr/bin/time -f "%e" true >/dev/null 2>&1; then
  TIME_BIN="/usr/bin/time"
fi

LAST_TIME=""
LAST_RSS="n/a"

measure() {
  local tmp_err="$B/time.err"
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

# Preserve clean copies of wt0..wt9 so we can restore fresh trees cleanly
mkdir -p "$B/golden"
cp -a "$B/wt0/target" "$B/golden/wt0-target"

# 1. Cold shared pack (wt0)
measure env CARGO_COMPACT_STORE="$B/store" "$BIN" pack --shared --swap --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt0/target"
t_cold="$LAST_TIME"
r_cold="$LAST_RSS"

# 2. Warm 1-file incremental pack (wt0)
CARGO_COMPACT_STORE="$B/store" "$BIN" unpack --target-dir "$B/wt0/target" >/dev/null 2>&1
printf 'INCREMENTAL_CHANGE' >> "$B/wt0/target/debug/ruil"
cp -a "$B/wt0/target/debug/ruil" "$B/golden/wt0-ruil-inc"
measure env CARGO_COMPACT_STORE="$B/store" "$BIN" pack --shared --swap --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt0/target"
t_inc="$LAST_TIME"
r_inc="$LAST_RSS"

# 3. 10-way parallel --shared --swap thundering herd
rm -rf "$B/wt0/target"
cp -a "$B/golden/wt0-target" "$B/wt0/target"
rm -rf "$B/store"
mkdir -p "$B/store" "$B/herd-logs"
for w in $(seq 0 9); do
  rm -rf "$B/wt${w}/.cargo-compact"
done

herd_t0="$(date +%s%N)"
pids=()
for w in $(seq 0 9); do
  if [ -n "$TIME_BIN" ]; then
    CARGO_COMPACT_STORE="$B/store" "$TIME_BIN" -f "%e %M" -o "$B/herd-logs/w${w}.time" \
      "$BIN" pack --shared --swap --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt${w}/target" >/dev/null 2>&1 &
  else
    CARGO_COMPACT_STORE="$B/store" "$BIN" pack --shared --swap --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt${w}/target" >/dev/null 2>&1 &
  fi
  pids+=($!)
done
herd_fail=0
for pid in "${pids[@]}"; do
  if ! wait "$pid"; then
    herd_fail=1
  fi
done
herd_t1="$(date +%s%N)"
herd_ms="$(( (herd_t1 - herd_t0) / 1000000 ))"
t_herd="$(awk -v m="$herd_ms" 'BEGIN { printf "%.2f s", m / 1000.0 }')"
if [ -n "$TIME_BIN" ]; then
  max_kb=0
  for f in "$B/herd-logs"/*.time; do
    read -r _sec kb < "$f" || kb=0
    if [ "${kb:-0}" -gt "$max_kb" ]; then
      max_kb="$kb"
    fi
  done
  r_herd="$(awk -v k="$max_kb" 'BEGIN { printf "%.1f MiB", k / 1024 }')"
else
  r_herd="n/a"
fi
[ "$herd_fail" -eq 0 ] || t_herd="${t_herd} (FAIL)"
store_bytes="$(du -sb "$B/store" | cut -f1)"

# 4. Shim interrupt latency mid-pack (wt0 with existing .ccidx so shim waits/cancels pack)
rm -rf "$B/wt0/target" "$B/wt0/.cargo-compact" "$B/store-shim"
mkdir -p "$B/store-shim"
cp -a "$B/golden/wt0-target" "$B/wt0/target"
CARGO_COMPACT_STORE="$B/store-shim" "$BIN" pack --shared --level 1 --threads "$THREADS" --target-dir "$B/wt0/target" >/dev/null 2>&1
for f in "$B/wt0/target/debug/deps"/libruil_*.rlib; do
  printf 'M' >> "$f"
done

cat > "$B/wt0/Cargo.toml" <<'EOF'
[package]
name = "ruil"
version = "0.1.0"
EOF
cat > "$B/fake-cargo" <<EOF
#!/bin/sh
if [ "\$1" = "--version" ]; then echo "cargo 1.89.0"; exit 0; fi
if [ "\$1" = "locate-project" ]; then echo "$B/wt0/Cargo.toml"; exit 0; fi
test -f "$B/wt0/target/debug/ruil" || { echo "MISSING ruil binary!"; exit 42; }
sleep 0.05
exit 0
EOF
chmod +x "$B/fake-cargo"

CARGO_COMPACT_STORE="$B/store-shim" "$BIN" daemon --idle 0 --swap --shared --level 14 --threads 2 --target-dir "$B/wt0/target" >/dev/null 2>&1 &
daemon_pid=$!
# wait_idle(0) polls at 2 * 200ms = 400ms; wake while level-14 cold pack is active
sleep 0.55

shim_t0="$(date +%s%N)"
shim_status="PASS"
if ! (cd "$B/wt0" && CARGO_COMPACT_REAL_CARGO="$B/fake-cargo" CARGO_COMPACT_STORE="$B/store-shim" \
    CARGO_COMPACT_NO_RECLAIM=1 "$BIN" run build --quiet >/dev/null 2>&1); then
  shim_status="FAIL"
fi
shim_t1="$(date +%s%N)"
wait "$daemon_pid" >/dev/null 2>&1 || true
shim_ms="$(( (shim_t1 - shim_t0) / 1000000 ))"
t_shim="$(awk -v m="$shim_ms" 'BEGIN { printf "%.2f s", m / 1000.0 }')"
if [ -f "$B/wt0/target/debug/ruil" ]; then
  shim_tree="intact ($shim_status)"
else
  shim_tree="WIPED ($shim_status)"
fi

# 5. Concurrent gc + 4-way pack_shared safety
rm -rf "$B/wt1/target" "$B/wt2/target" "$B/wt3/target" "$B/wt4/target"
for w in 1 2 3 4; do
  CARGO_COMPACT_STORE="$B/store" "$BIN" unpack --target-dir "$B/wt${w}/target" >/dev/null 2>&1
  cp -a "$B/wt${w}/target/debug/ruil" "$B/golden/wt${w}-ruil"
  printf "CONC_%d" "$w" >> "$B/wt${w}/target/debug/ruil"
  cp -a "$B/wt${w}/target/debug/ruil" "$B/golden/wt${w}-ruil-after"
done

pack_pids=()
for w in 1 2 3 4; do
  CARGO_COMPACT_STORE="$B/store" "$BIN" pack --shared --swap --level "$LEVEL" --threads "$THREADS" --target-dir "$B/wt${w}/target" >/dev/null 2>&1 &
  pack_pids+=($!)
done

gc_runs=0
while :; do
  still=0
  for pid in "${pack_pids[@]}"; do
    if kill -0 "$pid" 2>/dev/null; then
      still=1
      break
    fi
  done
  [ "$still" -eq 0 ] && break
  CARGO_COMPACT_STORE="$B/store" "$BIN" gc --quiet >/dev/null 2>&1 || true
  gc_runs=$((gc_runs + 1))
done
for pid in "${pack_pids[@]}"; do
  wait "$pid" || true
done

gc_safety="PASS"
for w in 1 2 3 4; do
  if ! CARGO_COMPACT_STORE="$B/store" "$BIN" unpack --target-dir "$B/wt${w}/target" >/dev/null 2>&1; then
    gc_safety="FAIL(unpack wt${w})"
    break
  fi
  if ! cmp -s "$B/wt${w}/target/debug/ruil" "$B/golden/wt${w}-ruil-after"; then
    gc_safety="FAIL(cmp wt${w})"
    break
  fi
done

echo
echo "Stress workload : 10 worktrees x $FILES_WT0 files ($(fmt_mib "$BYTES_WT0") each, $(fmt_mib "$TOTAL_BYTES_10") total)"
echo "Filesystem      : $FS_TYPE ($B)"
echo "Settings        : level=$LEVEL threads=$THREADS CARGO_COMPACT_MAX_PACKERS=${CARGO_COMPACT_MAX_PACKERS:-default}"
echo
echo "| Stress Metric | Wall time | Peak RSS | Outcome / Footprint |"
echo "|---|---:|---:|---|"
echo "| 1. Cold shared pack (wt0, \`--shared --swap\`) | **$t_cold** | $r_cold | ok |"
echo "| 2. Warm 1-file incremental pack (wt0, \`--shared --swap\`) | **$t_inc** | $r_inc | ok |"
echo "| 3. 10-way parallel herd (\`--shared --swap\`) | **$t_herd** | $r_herd | store $(fmt_mib "$store_bytes") |"
echo "| 4. Shim interrupt mid-pack | **$t_shim** | — | target $shim_tree |"
echo "| 5. Concurrent gc ($gc_runs runs) + 4-way pack_shared | — | — | $gc_safety |"
