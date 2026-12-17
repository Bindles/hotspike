#!/usr/bin/env bash
# Supervise target/debug/host on Unix-like systems.
#
# Restarts after an unexpected exit or a restart request (exit 75: the drain
# bound or HOTSPIKE_MAX_GENERATIONS was reached), with 250 ms -> 5 s backoff.
# As with the PowerShell supervisor, a restart loses in-memory state and
# rebinds the listener; it is not a replacement for hot reload.
set -u

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(dirname -- "$script_dir")
cd "$repo_root" || exit 1

host="target/debug/host"
if [ -x "${host}.exe" ]; then
    host="${host}.exe"
fi
if [ ! -f "$host" ]; then
    echo "host binary is missing; building it with cargo"
    cargo build -p host || exit 1
fi

once=0
if [ "${1:-}" = "--once" ]; then
    once=1
fi

backoff_ms=250
stop=0
child=0

stop_supervisor() {
    stop=1
    if [ "$child" -ne 0 ]; then
        kill -TERM "$child" 2>/dev/null || true
    fi
}
trap stop_supervisor INT TERM

while [ "$stop" -eq 0 ]; do
    started=$(date +%s)
    "$host" &
    child=$!
    wait "$child"
    status=$?
    child=0
    elapsed=$(( $(date +%s) - started ))
    stamp=$(date -u '+%Y-%m-%d %H:%M:%S')
    printf '%s host exited with code %s after %ss\n' "$stamp" "$status" "$elapsed"
    if [ "$status" -eq 75 ]; then
        printf '%s host requested a restart (drain or generation bound reached)\n' "$stamp"
    fi
    if [ "$once" -eq 1 ]; then
        exit "$status"
    fi
    if [ "$stop" -ne 0 ]; then
        break
    fi
    if [ "$elapsed" -ge 10 ]; then
        backoff_ms=250
    fi
    printf '%s restarting in %sms\n' "$stamp" "$backoff_ms"
    sleep "$(printf '%d.%03d' $((backoff_ms / 1000)) $((backoff_ms % 1000)))"
    backoff_ms=$((backoff_ms * 2))
    if [ "$backoff_ms" -gt 5000 ]; then
        backoff_ms=5000
    fi
done

exit 0
