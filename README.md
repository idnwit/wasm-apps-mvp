# wasm-apps-mvp

MVP of a wasm app-extension model: apps are wasm packages (`server.wasm`
guest logic + `ui/ui.wasm` + `manifest.json` with sha256 hashes), loaded
by URL, run on multiple wasm runtimes (wasmtime / wasmi), rendered
through a scene contract, and synced over WebSocket. Pattern RFCs live
in [docs/rfcs/](docs/rfcs/).

## Layout

| Path | Role |
| --- | --- |
| `crates/kits/` | `proto`, `app-abi`, `app-host`, `room-core`, `app-client` — wire types, guest ABI, `WasmRuntime` port, committed room state, multi-domain client (all sans-I/O) |
| `crates/adapters/` | `host-wasmtime`, `host-wasmi`, `ui-gpui` — wasmtime native, wasmi interpreter, Scene→GPUI renderer |
| `crates/guests/` | `counter-server`, `counter-ui`, `poll-*` — demo wasm apps (build to wasm32) |
| `crates/apps/` | `pack` (CLI packager), `room` (CF Worker + Durable Object), `shell` (GPUI desktop), `web-demo` (native axum room + package host) |
| `mobile/` | `ios-demo`, `android-demo` — standalone GPUI proofs; `realtime.rs` ws transport |
| `web/ui-demo/` | browser client — served same-origin by the room worker at `/demo` |
| `web/cloudflare-durableobject/` | local CF-path demo: `demo.sh` + [README](web/cloudflare-durableobject/README.md) |
| `scripts/` | `e2e-room.sh`, `e2e-ws.mjs`, mobile packaging/evidence scripts |
| `.github/workflows/` | `ci`, `ios`, `android`, `deploy-pages` (registry → gh-pages), `deploy-room` (docker → wrangler deploy) |

`brickie.toml` enforces the onion architecture (kits → adapters →
guests → apps → bins); `brickie check` reports 0 errors.

## API

The `room` worker and `web-demo` mirror the same HTTP API plus the room
WebSocket (`GET /rooms/{room}/ws`):

- `GET  /health`
- `GET  /apps` (web-demo only) → package catalog (`"local"` or `"registry"` source)
- `GET  /rooms/{room}/state` → managed room domain `{rev, trees}` (PT-0008)
- `POST /rooms/{room}/apps` body `{"app","pkg"?}` / `DELETE .../apps/{app}` → install/uninstall
- `GET  /rooms/{room}/apps/{app}/state` → `{rev, trees}`
- `POST /rooms/{room}/apps/{app}/action` (RunRequest JSON) → output + `rev`
- `GET  /rooms/{room}/apps/{app}/frame?user=&now=` → Scene JSON

The ws endpoint sends `hello` (server-issued `client_id`, `room_rev`,
catalog), `presence_state`/`presence` frames, `action_result`, and
broadcasts `changes` (domain-tagged) on every commit. Clients send
`{"type":"action","app","req"}` and `{"type":"identify","name"}`; `ctx`
is stamped server-side (PT-0009). See `scripts/e2e-ws.mjs`.

## Run

```bash
# Package the demo apps -> dist/<app>/
cargo run -p pack -- --app counter --out dist
cargo run -p pack -- --app poll --out dist

# Native room server + static package host (wasmtime guests,
# in-memory state) on http://127.0.0.1:8080
cargo run -p web-demo -- --packages-dir dist

# Or consume the live gh-pages registry instead:
cargo run -p web-demo -- --registry-url https://idnwit.github.io/wasm-apps-mvp

# Smoke: HTTP loop and the two-client ws broadcast
scripts/e2e-room.sh http://localhost:8080
node scripts/e2e-ws.mjs http://localhost:8080 demo counter

# Headless shell (HTTP or ws), or drop the flag for the GPUI window
cargo run -p shell -- --headless-ws \
  --room http://localhost:8080 --room-name main \
  --app counter --pkg http://localhost:8080/counter --user ann
```

Full local Cloudflare path (needs `worker-build` + `npx wrangler@4`):
`web/cloudflare-durableobject/demo.sh`

## Live

The room worker runs at `https://wasm-apps-room.8xff-dev.workers.dev`:
`/` is a landing page (room picker, registry catalog, API cheat sheet)
and `/demo` is the ui-demo client — open `/demo?room=<name>` in two tabs
to see realtime sync (wasmi guests, DO storage persistence). It reads
packages from the gh-pages registry at
`https://idnwit.github.io/wasm-apps-mvp` (`index.json` + `apps/<id>/`,
published by `deploy-pages.yml`).

Deploys go through `.github/workflows/deploy-room.yml`: docker-builds
`docker/room-worker.Dockerfile` (rust + node + `worker-build`), mounts
the checkout, `worker-build && wrangler deploy` with `PACKAGE_BASE`
pointed at the registry. Requires secrets `CLOUDFLARE_API_TOKEN` and
`CLOUDFLARE_ACCOUNT_ID`.

## Status

**Done**: full native and Cloudflare loops; ws realtime sync across
web, shell and mobile clients; static registry; iOS/Android CI green.

**MVP gaps**: `wss://` for shell/mobile (ws:// only — no TLS stack on
NDK targets); ws auto-reconnect; `gpui_platform_web` browser client not
wired; wasm guests don't run on mobile yet; GPUI `input` nodes are
read-only; fuel/memory limits untuned; `web-demo` state is in-memory.

**Blocked**: runtime `WebAssembly.instantiate` is forbidden in workerd
(compat flags closed unmerged) — the DO interprets guests with wasmi.
The Android backend depends on unmerged draft PR
zed-industries/gpui#330, with GL forced (Vulkan untested on real
devices). iOS needs macOS (`xcrun metal`).
