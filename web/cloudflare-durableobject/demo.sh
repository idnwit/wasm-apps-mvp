#!/usr/bin/env bash
# Cloudflare-path demo: client -> CF Worker -> RoomDO -> wasmi guests,
# with packages fetched by URL from a static host.
#
#   web/cloudflare-durableobject/demo.sh
#
# Runs entirely locally (wrangler dev = workerd, no deploy, no auth).
# See README.md next to this script for the manual equivalent.
set -euo pipefail

cd "$(dirname "$0")/../.." # repo root

APP="${APP:-counter}"
ROOM_NAME="${ROOM_NAME:-main}"
USER_NAME="${USER_NAME:-ann}"
PKG_PORT="${PKG_PORT:-8124}"   # default matches PACKAGE_BASE in crates/apps/room/wrangler.toml
ROOM_PORT="${ROOM_PORT:-8787}"
PKG_BASE="http://localhost:$PKG_PORT"
ROOM_BASE="http://localhost:$ROOM_PORT"

pids=()
cleanup() {
    for pid in ${pids[@]+"${pids[@]}"}; do
        kill "$pid" 2>/dev/null || true
    done
    # wrangler/workerd can outlive their parent shell; sweep by port.
    pkill -f "web-demo.*$PKG_PORT" 2>/dev/null || true
    pkill -f "wrangler.*dev.*$ROOM_PORT" 2>/dev/null || true
}
trap cleanup EXIT

wait_http() { # <url> <what>
    for _ in $(seq 1 90); do
        if curl -sf -m 2 "$1" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    echo "demo.sh: timeout waiting for $2 ($1)" >&2
    return 1
}

echo "== [1/5] pack $APP -> dist/"
cargo run -p pack -- --app "$APP" --out dist

echo "== [2/5] package host on :$PKG_PORT (web-demo --static-only)"
cargo build -p web-demo -p shell
"./target/debug/web-demo" --static-only --packages-dir dist \
    --addr "127.0.0.1:$PKG_PORT" &
pids+=($!)
wait_http "$PKG_BASE/$APP/manifest.json" "package host"

echo "== [3/5] build room worker (worker-build -> crates/apps/room/build/)"
(cd crates/apps/room && worker-build)

echo "== [4/5] wrangler dev on :$ROOM_PORT (local workerd)"
(cd crates/apps/room && WRANGLER_SEND_METRICS=false \
    npx --yes wrangler@4 dev --port "$ROOM_PORT" \
    --var "PACKAGE_BASE:$PKG_BASE") &
pids+=($!)
wait_http "$ROOM_BASE/health" "room worker"

echo "== [5/5] smoke: room API e2e + headless shell"
scripts/e2e-room.sh "$ROOM_BASE"
"./target/debug/shell" --headless \
    --room "$ROOM_BASE" --room-name "$ROOM_NAME" \
    --app "$APP" --pkg "$PKG_BASE/$APP" --user "$USER_NAME"

echo "demo.sh: OK — Cloudflare path verified (worker :$ROOM_PORT, packages :$PKG_PORT)"
