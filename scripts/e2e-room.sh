#!/usr/bin/env bash
# End-to-end check against a running room worker + static package server:
# action (loads package, verifies sha256, runs wasmi, commits) -> state ->
# denied action -> frame.
#
# Usage: scripts/e2e-room.sh [room-base-url]   (default http://localhost:8787)
# Expects: dist/counter packed, python http.server serving dist/ on :8124,
#          wrangler dev running on :8787.
set -euo pipefail

base="${1:-http://localhost:8787}"
room="e2e-$(date +%s)"
app=counter

echo "== action: increment (first call loads package + registers app)"
curl -sf -X POST "$base/rooms/$room/apps/$app/action" \
  -H 'content-type: application/json' \
  -d '{"ctx":{"actor":"user","id":"ci","role":"user","now":1},"action":{"op":"increment"}}' \
  | tee /tmp/e2e-action.json
echo

echo "== state"
curl -sf "$base/rooms/$room/apps/$app/state" | tee /tmp/e2e-state.json
echo

echo "== action: viewer denied"
curl -sf -X POST "$base/rooms/$room/apps/$app/action" \
  -H 'content-type: application/json' \
  -d '{"ctx":{"actor":"user","id":"v","role":"viewer","now":2},"action":{"op":"increment"}}' \
  | tee /tmp/e2e-denied.json
echo

echo "== frame"
frame="$(curl -sf "$base/rooms/$room/apps/$app/frame?user=ci&now=3")"
echo "$frame" | head -c 400; echo

echo "$frame" | grep -q 'Count: 1' || { echo "FAIL: expected 'Count: 1' in frame" >&2; exit 1; }
grep -q 'role_not_allowed' /tmp/e2e-denied.json || { echo "FAIL: viewer action was not denied" >&2; exit 1; }
echo "e2e-room: OK (room=$room)"
