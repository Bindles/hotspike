#!/usr/bin/env bash
# One-command acceptance for the hot-reload core.
#
#   bash scripts/verify.sh                 # unit tests, build, 20-reload harness
#   HOTSPIKE_RELOADS=100 bash scripts/verify.sh   # 100-reload soak
#   HOTSPIKE_WATCH=poll HOTSPIKE_RELOADS=100 bash scripts/verify.sh
#
# Extra arguments are passed to the harness.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo test -p host
cargo build -p host -p measure

measure=./target/debug/measure
if [ -f "${measure}.exe" ]; then
  measure="${measure}.exe"
fi
exec "$measure" "$@"
