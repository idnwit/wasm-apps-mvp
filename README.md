# wasm-apps-mvp

MVP of a wasm app-extension model: apps are wasm packages (`server.wasm`
guest logic + `ui/ui.wasm` + `manifest.json` with sha256 hashes), loaded
by URL, run on multiple wasm runtimes (wasmtime / wasmi), and rendered
through a GPUI scene contract. HTTP request/response only — no sync
protocol yet.

## Layout

| Path | Role |
| --- | --- |
| `crates/kits/` | `proto`, `app-abi`, `app-host`, `room-core` — wire types, guest ABI, `WasmRuntime` port, committed room state (all sans-I/O) |
| `crates/adapters/` | `host-wasmtime`, `host-wasmi`, `ui-gpui` — wasmtime native, wasmi interpreter, Scene→GPUI renderer |
| `crates/guests/` | `counter-server`, `counter-ui` — the demo wasm apps (build to wasm32) |
| `crates/apps/` | `pack` (CLI packager), `room` (CF Worker + Durable Object), `shell` (GPUI desktop), `web-demo` (native axum room + package host) |
| `mobile/` | `ios-demo`, `android-demo` — standalone GPUI iOS/Android proofs |
| `web/cloudflare-durableobject/` | local CF-path demo: `demo.sh` + [README](web/cloudflare-durableobject/README.md) |
| `scripts/` | `e2e-room.sh`, `package-ios-app.sh`, `package-android-apk.sh`, `android-evidence.sh` |
| `.github/workflows/` | `ci.yml` (Linux), `ios.yml` (sim build+run+screenshot), `android.yml` (APK+emulator render), `deploy-pages.yml` (pack → `index.json` → gh-pages registry), `deploy-room.yml` (docker → worker-build → `wrangler deploy`) |

`brickie.toml` enforces the onion architecture (kits → adapters →
guests → apps → bins); `brickie check` reports 0 errors.

## HTTP API

The `room` worker and `web-demo` mirror the same API:

- `GET  /health`
- `GET  /apps` (web-demo only) → `{"apps":[{id,pkg,source}]}` package catalog
  (`source` is `"local"` for the `--packages-dir` scan, `"registry"` for
  the PT-0007 `index.json`)
- `GET  /rooms/{room}/state` → managed room domain `{rev, trees}` (PT-0008)
- `POST /rooms/{room}/apps` body `{"app","pkg"?}` → install into the managed domain;
  `pkg` defaults to `{public-base}/{app}` locally or the registry entry's
  `pkg_base` when `--registry-url` is set (it is the client-facing link —
  guests always resolve the package by app id via the active source)
- `DELETE /rooms/{room}/apps/{app}` → uninstall (drops app state)
- `GET  /rooms/{room}/apps/{app}/state` → `{rev, trees}`
- `POST /rooms/{room}/apps/{app}/action` (RunRequest JSON) → output + `rev`
- `GET  /rooms/{room}/apps/{app}/frame?user=&now=` → Scene JSON

## Status

**Done**

- Full native loop verified: `pack` → package → `web-demo`/`shell` →
  action → frame (curl e2e + `shell --headless`)
- Full Cloudflare loop verified locally: `web/cloudflare-durableobject/demo.sh`
  → wrangler dev + workerd + RoomDO + wasmi + package-by-URL + headless
  shell ("Count: 3" → "Count: 4")
- iOS: CI builds the .app, boots the simulator, installs, launches and
  screenshots — green (`ios.yml`)
- Android: `cargo ndk` → signed APK → emulator install/launch/render —
  green; real pixels verified (blue buttons + text) (`android.yml`)
- Android runs without a git fork: deps on
  `theoparis/gpui@theoparis/android` (upstream main + unmerged PR
  zed-industries/gpui#330) + vendored `gpui_renderer_wgpu` carrying the
  GL-only patch
- `brickie check` clean; workspace fmt / clippy / test / wasm32 build all
  pass
- PT-0007 static package registry live at
  `https://idnwit.github.io/wasm-apps-mvp` (`index.json` + `apps/<id>/`),
  published by `.github/workflows/deploy-pages.yml`; `web-demo
  --registry-url` and the room DO's `PACKAGE_BASE` default consume it

**Not done (MVP gaps)**

- WebSocket/sync protocol — HTTP request/response only, sequential
- Browser client — `gpui_platform_web` exists upstream but no web shell
  is wired yet
- wasm guest execution on mobile — the mobile proofs render the scene UI
  only; guests do not run there yet
- GPUI `input` scene nodes are read-only (no text editing)
- Fuel/memory limits on guests not tuned
- `web-demo` state is in-memory only (no persistence, unlike DO storage)

**Cannot do / blocked**

- `WebAssembly.instantiate` at runtime inside workerd is forbidden; the
  compat flags `request_time_webassembly_compilation` /
  `webassembly_dynamic_compilation` were closed unmerged (verified). The
  DO path interprets guests with wasmi instead.
- The Android backend is not upstream — it depends on unmerged draft PR
  zed-industries/gpui#330; if it stalls, the options are vendoring
  `gpui_platform_android` too or writing a platform crate.
- Android Vulkan path is broken (surface conflict → black screen); GL is
  forced via the vendored patch — verified on the emulator, real-device
  Vulkan untested.
- iOS/Android builds need macOS runners / Android SDK — no pure-Linux
  cross path for iOS (`gpui_platform_apple` build.rs needs `xcrun metal`).

## Run

```bash
# 1. Build and verify the counter package -> dist/counter/
cargo run -p pack -- --app counter --out dist

# 2. Native room server + static package host (wasmtime guests,
#    in-memory state) on http://127.0.0.1:8080
cargo run -p web-demo -- --packages-dir dist

# 2b. Or consume the live PT-0007 registry instead of a local dist/:
#     catalog = {registry}/index.json (fetched per call), guests load
#     {pkg_base}/manifest.json + artifacts over HTTP, sha256-verified.
#     --packages-dir still serves dist/ statically either way.
cargo run -p web-demo -- --registry-url https://idnwit.github.io/wasm-apps-mvp

# 3. Smoke the room API
curl localhost:8080/health
scripts/e2e-room.sh http://localhost:8080   # action -> state -> denied action -> frame

# 4. Headless shell: load the package by URL, run one action/frame cycle
cargo run -p shell -- --headless \
  --room http://localhost:8080 --room-name main \
  --app counter --pkg http://localhost:8080/counter --user ann

#    Same, but over the room WebSocket (connect -> action -> changes)
cargo run -p shell -- --headless-ws \
  --room http://localhost:8080 --room-name main \
  --app counter --pkg http://localhost:8080/counter --user ann

# 5. Or open the GPUI window (same flags, drop --headless). The window
#    syncs live over the room WS: actions go out as `action` frames and
#    every client's commits arrive as `changes` frames; a worker without
#    WS falls back to HTTP POST automatically.
cargo run -p shell -- --room http://localhost:8080 --room-name main \
  --app counter --pkg http://localhost:8080/counter --user ann
```

Full Cloudflare path (needs `worker-build` + `npx wrangler@4`):

```bash
web/cloudflare-durableobject/demo.sh
```

### Deploy the room worker

`.github/workflows/deploy-room.yml` runs on pushes to `master` touching
the worker, its path deps, the lockfile or `docker/` (plus manual
dispatch). It builds `docker/room-worker.Dockerfile` — rust 1.100.0 +
node 22 + `worker-build` — mounts the checkout at `/repo`, runs
`worker-build`, then `npx wrangler@4 deploy` with
`PACKAGE_BASE=https://idnwit.github.io/wasm-apps-mvp/apps` so the
deployed DO reads packages from the PT-0007 registry (`wrangler.toml`'s
`localhost:8124` value is for `wrangler dev` only). Requires repo secrets
`CLOUDFLARE_API_TOKEN` and `CLOUDFLARE_ACCOUNT_ID`.

Manual equivalent:

```bash
docker build -f docker/room-worker.Dockerfile -t room-worker .
docker run --rm -v "$PWD:/repo" -w /repo \
  -e CLOUDFLARE_API_TOKEN -e CLOUDFLARE_ACCOUNT_ID room-worker \
  sh -c 'cd crates/apps/room && worker-build && npx --yes wrangler@4 deploy --var "PACKAGE_BASE:https://idnwit.github.io/wasm-apps-mvp/apps"'
```

The deployed worker also serves two same-origin pages: `/` is a landing
page (worker status, room picker, registry catalog, API cheat sheet) and
`/demo` is the `web/ui-demo` client — its `api` param defaults to
`location.origin` there, so `/demo?room=<name>` talks straight to the
worker's `/rooms/{room}/...` API (HTTP mode; the DO has no WS channel
yet). The ui-demo file is baked into the worker via `include_str!`, so
`deploy-room.yml` watches `web/ui-demo/**` too.

### Package sources (PT-0007)

Packages come from one of two sources, selected per server:

- **Local** (default): `web-demo --packages-dir dist` scans the directory
  for the catalog and reads guest files off disk. The room DO's
  `PACKAGE_BASE` var points at a `web-demo --static-only` host in local
  dev (`wrangler.toml`, `demo.sh`).
- **Registry**: `web-demo --registry-url <base>` (env
  `WEB_DEMO_REGISTRY_URL`) fetches `<base>/index.json` for the catalog
  on every `GET /apps` and WS `hello`, resolves each app's `pkg_base`,
  and fetches `manifest.json` + wasm artifacts over HTTP with the same
  sha256 verification as the room DO. The live registry is
  `https://idnwit.github.io/wasm-apps-mvp` (published by
  `deploy-pages.yml`); the room DO's `PACKAGE_BASE` default is already
  pointed at its `apps/` prefix, so a deployed worker without the var
  consumes the registry too.
