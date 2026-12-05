#!/usr/bin/env bash
# Performance benchmark for scrim (PRD §7.2).
#
# Compares sequential read throughput through the filtered FUSE mount
# against the raw source directory.
#
# Usage: sudo SCRIM_TEST_FUSE=1 ./scripts/benchmark.sh
set -euo pipefail

fail() { printf 'benchmark: %s\n' "$*" >&2; exit 1; }
[ "$(id -u)" -eq 0 ] || fail "run as root (FUSE mount requires root)"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
SRC="$TMP/src"
MNT="$TMP/mnt"
mkdir -p "$SRC" "$MNT"
dd if=/dev/zero of="$SRC/data.bin" bs=1M count=100 status=none

cat > "$TMP/config.yaml" <<EOF
filesystem:
  source: $SRC
  mountpoint: $MNT
  read_only: false
filter:
  patterns: []
case_sensitive: true
EOF

# FUSE read benchmark
"$REPO" 2>/dev/null || true
BIN="/workspace/scrim/target/release/scrim"
[ -x "$BIN" ] || fail "build release binary first: cargo build --release"

"$BIN" mount --source "$SRC" --mountpoint "$MNT" --config "$TMP/config.yaml" >/dev/null 2>&1 &
PID=$!
for _ in $(seq 1 50); do mountpoint -q "$MNT" && break; sleep 0.2; done
mountpoint -q "$MNT" || fail "mount not ready"

echo "FUSE read:"
time dd if="$MNT/data.bin" of=/dev/null bs=1M status=none

echo "FUSE write:"
dd if=/dev/zero of="$MNT/w.bin" bs=1M count=100 status=none

kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true
umount -l "$MNT" 2>/dev/null || true

echo "raw read:"
time dd if="$SRC/data.bin" of=/dev/null bs=1M status=none

echo "done"
