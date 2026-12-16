#!/usr/bin/env bash
# Live check: the plugin against a real Herdr server of its own.
# What it proves and how to read it: docs/README.md, "Live check"
#
#   e2e/live.sh [path/to/cmux-herdr]
#
# CMUX_HERDR_LIVE_REPORT names the result file (default: target/live-e2e.txt).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
for tool in herdr python3; do
  if ! command -v "${tool}" >/dev/null; then
    echo "SKIP: ${tool} is not installed, so nothing was checked."
    exit 0
  fi
done

PLUGIN="${1:-}"
if [ -z "${PLUGIN}" ]; then
  for candidate in target/release target/debug .cmux-herdr/bin; do
    if [ -x "${ROOT}/${candidate}/cmux-herdr" ]; then
      PLUGIN="${ROOT}/${candidate}/cmux-herdr"
      break
    fi
  done
fi
if [ ! -x "${PLUGIN}" ]; then
  echo "FAIL: no cmux-herdr binary. Build it (cargo build --release) or pass its path." >&2
  exit 1
fi
REPORT="${CMUX_HERDR_LIVE_REPORT:-${ROOT}/target/live-e2e.txt}"
exec python3 "${ROOT}/e2e/live.py" "${PLUGIN}" "${REPORT}"
