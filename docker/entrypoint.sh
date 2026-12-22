#!/bin/sh
set -eu

export DDG_STATE_DIR="${DDG_STATE_DIR:-/home/ddg/.local/state/ddg}"
export DDG_RUN_DIR="${DDG_RUN_DIR:-$DDG_STATE_DIR}"
export DDG_PLUGINS_DIR="${DDG_PLUGINS_DIR:-/etc/ddg/plugins}"

mkdir -p "$DDG_STATE_DIR" "$DDG_RUN_DIR"
chmod 700 "$DDG_STATE_DIR" "$DDG_RUN_DIR"

# Start ddg-terminal-server core in background and wait for terminal.sock
ddg-terminal-server core >>"$DDG_STATE_DIR/terminal-server.log" 2>&1 &
TERM_PID=$!

i=0
while [ ! -S "$DDG_RUN_DIR/terminal.sock" ]; do
    if ! kill -0 "$TERM_PID" 2>/dev/null; then
        echo "ERROR: ddg-terminal-server core exited unexpectedly" >&2
        cat "$DDG_STATE_DIR/terminal-server.log" >&2 || true
        exit 1
    fi
    i=$((i + 1))
    if [ "$i" -ge 100 ]; then
        echo "ERROR: timed out waiting for terminal.sock" >&2
        exit 1
    fi
    sleep 0.05
done

# Run ddg-host in foreground under tini (PID 1).
exec ddg-host serve
