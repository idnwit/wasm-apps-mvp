# Cloudflare Durable Object demo

The real Cloudflare path for wasm apps: any HTTP client (the desktop
`shell`, a browser, `curl`) talks to a **CF Worker** that forwards
`/rooms/{room}/apps/{app}/...` to a **Durable Object** (`RoomDO`, one per
room name). The DO holds the committed [`Room`] state and live guest
instances; guests are the same wasm binaries `pack` produces, fetched
**by URL** from a static package host and run on the **wasmi**
interpreter (`host-wasmi`).

```
client ──HTTP──> Worker (crates/apps/room, fetch router)
                    │  /rooms/{room}/apps/{app}/{state,action,frame}
                    ▼
                RoomDO  ── room-core dispatch ──> guests on wasmi
                    │                                ▲
                    │   manifest.json + sha256        │ fetch by URL
                    ▼                                │
                package host (web-demo --static-only or any static server)
```

## Why wasmi and not `WebAssembly.instantiate`

workerd forbids compiling wasm at request time: `WebAssembly.instantiate`
on fetched bytes throws, and the compat flags that would allow it
(`request_time_webassembly_compilation`,
`webassembly_dynamic_compilation`) were requested and closed unmerged
(verified 2026-12; see `crates/apps/room/src/lib.rs` docs and the removed
`spikes/workerd-wasm` probe). wasmi interprets the exact same guest
binaries the desktop shell runs on wasmtime, behind the same
`WasmRuntime` port — slower, but it is the only interpreter workerd can
host today.

## Runbook

Prerequisites: the Rust toolchain from `rust-toolchain.toml`,
`worker-build` (`cargo install worker-build --locked`), Node.js + npx
(for `wrangler`).

```bash
# from the repo root — or just run the orchestrator:
web/cloudflare-durableobject/demo.sh
```

`demo.sh` does, in order:

1. `cargo run -p pack -- --app counter --out dist` — builds and verifies
   the counter package (`dist/counter/{manifest.json,server.wasm,ui/ui.wasm}`).
2. `cargo build -p web-demo` then `target/debug/web-demo --static-only
   --packages-dir dist --addr 127.0.0.1:8124` — static package host.
   Port 8124 matches `PACKAGE_BASE` in `crates/apps/room/wrangler.toml`;
   `demo.sh` also passes `--var PACKAGE_BASE:...` to `wrangler dev`, so
   `PKG_PORT`/`ROOM_PORT` env overrides work without editing the toml.
3. `cd crates/apps/room && worker-build` — wasm-bindgen build into
   `build/` (the `main` wrangler.toml points at `build/worker/shim.mjs`).
4. `cd crates/apps/room && npx wrangler@4 dev --port 8787` — local
   workerd, no deploy, no auth needed.
5. Waits for `/health` on both, then smoke-tests:
   `scripts/e2e-room.sh http://localhost:8787` (action → state → denied
   action → frame) and `shell --headless` (package by URL + room API +
   wasmtime UI guest).

Everything is killed on exit via a trap.

### Manual equivalent

```bash
cargo run -p pack -- --app counter --out dist
cargo run -p web-demo -- --static-only --packages-dir dist --addr 127.0.0.1:8124 &
(cd crates/apps/room && worker-build)
(cd crates/apps/room && npx wrangler@4 dev --port 8787) &
curl localhost:8787/health
scripts/e2e-room.sh http://localhost:8787
cargo run -p shell -- --headless --room http://localhost:8787 \
  --room-name main --app counter --pkg http://localhost:8124/counter --user ann
```

## MVP notes

- Room state persists in DO storage (survives hibernation); guest wasm
  and packages are fetched per activation and cached for the DO's
  lifetime.
- The native counterpart `web-demo` (`crates/apps/web-demo`) runs the
  same API on axum + wasmtime with in-memory state only — use it for
  fast local iteration; use this demo to exercise the real Cloudflare
  path.
