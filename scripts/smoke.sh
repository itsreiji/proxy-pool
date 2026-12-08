#!/usr/bin/env sh
# Smoke the packaged binary: init, check, serve, proxy auth, graceful drain.
#
# Usage: scripts/smoke.sh <archive.tar.gz>
set -eu

ARCHIVE=${1:?usage: scripts/smoke.sh <archive.tar.gz>}
ARCHIVE=$(cd "$(dirname "$ARCHIVE")" && pwd)/$(basename "$ARCHIVE")

WORK=$(mktemp -d)
SERVER_PID=""
cleanup() {
    if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
        kill -KILL "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

tar -xzf "$ARCHIVE" -C "$WORK"
BIN="$WORK/proxy-pool"
[ -x "$BIN" ] || { echo "smoke: no proxy-pool in $ARCHIVE" >&2; exit 1; }

export HOME="$WORK/home"
export XDG_CONFIG_HOME="$WORK/xdg"
mkdir -p "$HOME" "$XDG_CONFIG_HOME"

fail() {
    echo "smoke: $1" >&2
    if [ -f "$WORK/run.log" ]; then
        echo "--- run.log ---" >&2
        cat "$WORK/run.log" >&2
    fi
    exit 1
}

"$BIN" init >/dev/null
CONFIG="$XDG_CONFIG_HOME/proxy-pool/config.toml"
[ -f "$CONFIG" ] || fail "init wrote no config"

# Ephemeral console port so parallel runs never collide.
sed -i.bak 's/^bind = "127.0.0.1:8787"/bind = "127.0.0.1:0"/' "$CONFIG"
rm -f "$CONFIG.bak"

"$BIN" check --config "$CONFIG" > "$WORK/check.log" 2>&1 || {
    cat "$WORK/check.log" >&2
    fail "check failed"
}
grep -q "config OK" "$WORK/check.log" || {
    cat "$WORK/check.log" >&2
    fail "check did not report config OK"
}
echo "smoke: init and check OK"

"$BIN" run --bind 127.0.0.1:0 > "$WORK/run.log" 2>&1 &
SERVER_PID=$!

address() {
    # The log lines carry ANSI styling; strip it and take the address field.
    awk -v pattern="$1" '{ gsub(/\033\[[0-9;]*m/, "") }
         index($0, pattern) > 0 {
             for (i = 1; i <= NF; i++) if ($i ~ /^address=/) {
                 sub(/^address=/, "", $i); print $i; exit
             }
         }' "$WORK/run.log"
}

PROXY=""
WEB=""
i=0
while [ "$i" -lt 150 ]; do
    PROXY=$(address "proxy listening")
    WEB=$(address "web console listening")
    [ -n "$PROXY" ] && [ -n "$WEB" ] && break
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.1
    i=$((i + 1))
done
[ -n "$PROXY" ] && [ -n "$WEB" ] || fail "the server did not report both listeners"
echo "smoke: proxy $PROXY, web $WEB"

CODE=$(curl -s -o /dev/null -w '%{http_code}' "http://$WEB/healthz") || fail "healthz request failed"
[ "$CODE" = "200" ] || fail "healthz returned $CODE"
echo "smoke: /healthz 200"

PAGE=$(curl -s "http://$WEB/")
printf '%s' "$PAGE" | grep -qi "<html" || fail "the console did not serve the UI"
# The built-in notice is also an HTML page, so its text is the real signal.
printf '%s' "$PAGE" | grep -qi "UI not built" && fail "the binary has no embedded UI bundle"
echo "smoke: UI served"

CODE=$(curl -s -o /dev/null -w '%{http_code}' -x "http://$PROXY" http://example.com) || true
[ "$CODE" = "407" ] || fail "the proxy without credentials returned $CODE, expected 407"
echo "smoke: proxy auth 407"

kill -TERM "$SERVER_PID"
set +e
wait "$SERVER_PID"
STATUS=$?
set -e
SERVER_PID=""
[ "$STATUS" = "0" ] || fail "the server exited $STATUS on SIGTERM"
grep -q "shutdown complete" "$WORK/run.log" || fail "no shutdown complete line"
echo "smoke: graceful shutdown"
echo "smoke: PASS"
