# PT-0007: Static package registry — static catalog on the URL space, no registry service

| Field   | Value      |
|---------|------------|
| RFC     | PT-0007    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | static package registry: a static catalog document serving versioned packages over a static host; consumers discover and verify on their own |

Abstract. Distribute versioned packages to many clients and many servers without operating a registry
service. The pattern puts everything on a static host — CDN, object storage or static site — serving the
whole URL space that [PT-0001](pt-0001-wasm-app-package.md) defines. A static catalog document `index.json`
at a well-known path lists entries `{id, version, pkg_base}`; CI builds the packages and generates the
catalog at deploy, and the catalog is itself a static artifact. A consumer discovers along one path: fetch
the index → pick an entry → fetch manifest + artifacts at `pkg_base` → verify sha256 against the manifest.
The registry is read-only, cacheable, has no runtime logic and no per-role API; the index is only a hint —
trust still comes from the manifest and the hashes of [PT-0001].

## Discovery flow

What it is: the path from "knows the registry base" to a verified package ready to instantiate.

```mermaid
sequenceDiagram
    participant N as Consumer (server or client)
    participant H as Static host
    N->>H: GET {registry-base}/{index-path}
    H-->>N: catalog {entries: [{id, version, pkg_base}]}
    N->>N: pick entry per own policy
    N->>H: GET {pkg_base}/manifest.json
    N->>H: GET {pkg_base}/{artifact}
    N->>N: sha256 verify against manifest
    N->>N: instantiate
```

- A consumer only needs the registry base URL; every other path goes through the index.
- Once it has `pkg_base`, load exactly per [PT-0001](pt-0001-wasm-app-package.md): manifest → artifacts → hash → instantiate.
- The index is a hint, not trust: a wrong entry only makes the fetch fail or point at another package; verify runs unchanged.
- Same discovery path for server-side and client-side consumers; the registry has no per-role API.

## URL space

What it is: the directory structure the static host serves; every request is a GET of a static file.

```
{registry-base}/
├── index.json                  # catalog document
└── apps/                       # prefix per system convention
    ├── counter/
    │   ├── manifest.json       # package entry point [PT-0001]
    │   ├── server.wasm
    │   └── ui/ui.wasm
    └── poll/
        └── ...
```

- `index.json` sits at a well-known path of the registry base; `{index-path}` and the `apps/` prefix are convention, not contract.
- An entry's `pkg_base` is a URL prefix where `{pkg_base}/manifest.json` resolves.
- The registry has no dynamic endpoint: adding, removing or changing a package means changing files on the host.

## Catalog document

What it is: a static document listing every package a consumer may pick; metadata is optional, consumers only need `entries`.

| Field | Meaning |
|---|---|
| `entries` | list of entries; consumers skip unknown fields |
| entry `id` | package id |
| entry `version` | version declared in the manifest |
| entry `pkg_base` | URL prefix; `{pkg_base}/manifest.json` must resolve |

## Addressing: latest-only vs versioned

What it is: whether `pkg_base` points at mutable or immutable bytes — it decides rollback and the consistency of one load.

| Variant | `pkg_base` | Property |
|---|---|---|
| Latest-only | `apps/<id>` | Deploy overwrites; one index entry per id; simplest |
| Versioned | `apps/<id>/<version>` | Each version immutable; index entry per `(id, version)`; rollback = point index back at an old version; costs storage, needs GC |

- Latest-only is the MVP default; versioned is a valid variant when rollback, version pinning or running several versions side by side is needed.
- Versioned `pkg_base` is immutable → a consumer fetches a whole version, no torn read; delete a version only when no published index still points at it.
- Latest-only does not make verify redundant: a torn read between two deploys gives a hash mismatch → the consumer rejects then retries.

## Catalog generation and deploy

What it is: the catalog is produced at build/deploy, never hand-written, never edited at runtime.

- The builder scans the output of every package just built, reads `id`/`version` from `manifest.json`, computes `pkg_base`, emits the catalog doc.
- The catalog is a static artifact like every other file: regenerate = a new deploy; one deploy is one consistent snapshot of index and bytes.
- Deploying to a static host should be atomic at the file-set level (object storage, Pages): a consumer sees the old or the new index, never half of it.

## Consumer contract

What it is: what a consumer may and may not infer from the registry.

- The consumer picks its own entry policy: latest, pinned version, `id` allow-list; the catalog does not force anything.
- Cache index and packages aggressively — both immutable per deploy (versioned) or per deploy snapshot (latest-only); invalidation = a new deploy.
- To make consumers see a change immediately, publish a new index; changing an entry's `pkg_base` is the only rollback.
- The registry does not push: consumers poll the index, or get a hint of which apps exist from another channel (session handshake, config) and then look the index up.

## Limits

| Not solved | Note |
|---|---|
| Who may publish | Push rights on the host/deploy pipeline belong to the host, not the pattern |
| Poisoned index | Index is not signed: pointing at a bad package whose manifest + hash are self-consistent still passes verify — "which package is valid" trusts the deploy pipeline |
| Push/update notification | None; consumers poll or get hints from another channel |
| Runtime query | No dynamic API; everything is static GET |
| Version GC | The pattern does not say when it is safe to delete old versions |

## Drawbacks

- Adding/removing a package = build + regenerate index + deploy; forget to regenerate and the index drifts from the packages on the host.
- Latest-only trades rollback and a torn-read window for simplicity; versioned trades storage + GC for immutability.
- Every consumer fetches the index first: one extra hop and one stale point; skipping it means hard-coding `pkg_base`.
- A client cannot find the registry on its own: without a configured registry base it discovers nothing.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Registry service (REST/DB, OCI-style) | Another service to operate, scale, authenticate; the MVP only needs static reads |
| Signed index / transparency log | Needs key management; hash verify is enough integrity for the MVP |
| Content-addressed fetch (hash in URL) | More complex URL space; the manifest already pins bytes |
| Catalog embedded in the handshake | Still needs a catalog source; a separate registry lets every consumer share one discovery |
| Directory listing scan | Directory listing is not a stable interface; an explicit index doc is better |

## Example: use in this system

- `crates/apps/pack` (`src/lib.rs`, `src/main.rs`) builds `<app>-server`/`<app>-ui` for `wasm32-unknown-unknown --release`,
  copies them to `dist/<app>/{server.wasm, ui/ui.wasm}`, calls `describe` via `WasmRuntime`, then writes `manifest.json` with
  each file's sha256 — the output the catalog scans.
- `crates/apps/web-demo` is the ad-hoc registry this pattern replaces: `catalog()` scans `<packages-dir>` on every
  connect for WS `hello` and `GET /apps`; `ServeDir` serves `dist/` statically at `/` so `{base}/{app}/manifest.json`
  already resolves the right URL space — only `index.json` as the catalog doc is missing.
- The consumer path already has the right shape: `crates/apps/room` `fetch_package`/`verify_hash` fetch
  `{PACKAGE_BASE}/{app}/...` then instantiate wasmi; `web/ui-demo/index.html` fetches the manifest + `ui/ui.wasm` and
  verifies sha256 in the browser before `load_ui` of `crates/kits/app-client` — only the `pkg_base` source changes from `hello`/`/apps` to the index.
- CI `.github/workflows/ci.yml` job `e2e-room` already runs `cargo run -p pack -- --app counter --out dist`; the deploy target is
  the `gh-pages` GitHub Pages branch — `dist/` + `index.json` at the site root, and Pages is the static host.

## Open questions

- Versioned addressing needs a GC policy: when to delete `apps/<id>/<version>` without leaving a consumer's cached
  index pointing at nothing — how long to retain.
- Should an entry declare `abi` or client constraints so a consumer can filter before fetching the manifest — today
  the consumer checks ABI itself after the fetch.
