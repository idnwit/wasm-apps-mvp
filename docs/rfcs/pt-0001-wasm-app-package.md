# PT-0001: Wasm app package — distribution unit verified by manifest

| Field   | Value      |
|---------|------------|
| RFC     | PT-0001    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | wasm app package: a URL space of manifest + wasm artifacts, hash-verified before instantiate |

Abstract. A host needs to run third-party apps, distributed over URLs and executed on different runtimes.
The package gathers every app artifact into one URL space with a manifest declaring the sha256 of each file;
the loader fetches by URL, verifies hashes before instantiate, so the bytes that run are exactly what the
manifest pins. The no-import module constraint — the ABI lives entirely in exports — makes the same binary
run on every compliant runtime: JIT, interpreter or JS bridge. This is a pattern that separates distribution
from execution: the manifest is the trust anchor, the runtime a replaceable detail; catalog and discovery are
an optional layer on top, not part of the format.

## Package layout

What it is: a package is a URL space — a directory served over HTTP or a filesystem — containing the manifest
and wasm artifacts.

```
<package-id>/
├── manifest.json      # identity + sha256 of every file
├── <artifact-a>.wasm  # role by naming convention
└── <artifact-b>.wasm  # optional
```

- The package id matches the directory name; `{base}/{id}/manifest.json` is the package's only entry point.
- Every shipped file has an entry in `manifest.files`; files outside the manifest do not belong to the package.
- An app can have multiple artifacts by role — e.g. one state-keeping module, one pure render module; the role
  is a system convention, the package is only a container.

## Manifest

What it is: a single JSON document pinning identity, version, ABI and the hash of each file.

| Field | Meaning |
|---|---|
| `id` | package identity; matches the directory name |
| `version` | app version reported via the artifact's self-description |
| `abi` | ABI identifier of the main artifact (`name/rev`, versioned) |
| `files` | map `path -> sha256 hex` for every file |

- The loader fetches the manifest first; it is the trust anchor of the whole load.
- `files` uses relative paths separated by `/`; the hash is the sha256 of the raw bytes, recomputed at load.
- `abi` is a versioned string; the loader rejects packages declaring an ABI it does not support.
- The manifest itself is not in `files`; the builder fills in `files` after the last artifact is written.

## Load and verify

What it is: the path of an artifact from URL to instance.

```mermaid
sequenceDiagram
    participant L as Loader
    participant P as Package host
    participant R as Runtime
    L->>P: GET {base}/{id}/manifest.json
    L->>P: GET {base}/{id}/{artifact}
    L->>L: sha256(bytes) == files[path]?
    alt match
        L->>R: instantiate(bytes)
    else mismatch or missing entry
        L-->>L: reject, no instantiate
    end
```

- Verification happens before instantiate, never after.
- A hash mismatch or a path missing from `files` rejects that artifact; the loader decides whether to reject
  the whole package.
- The same bytes run on every compliant runtime because the module has no imports — a constraint of the guest
  ABI; the package only needs to keep the artifact as plain wasm.
- The loader may cache instances by package id; persistence is the host's business, not the package's.

## Catalog and discovery

What it is: how clients find available packages; optional, not part of the format.

- A catalog is a `{id, url}` list served by the host; some systems embed it in the handshake message instead of
  a separate endpoint.
- Discovery can be directory scanning (every subdir with `manifest.json`) or a static listing; both are valid.
- Clients do not derive artifact URLs themselves: every path goes through the manifest.

## Test

- Hash mismatch and paths missing from `files` both reject before instantiate; unknown ABIs are rejected at
  build/load.
- The same package loads on two different runtimes with the same `describe` result.

## Limits

| Does not solve | Note |
|---|---|
| AuthN/authZ of the package host | The package assumes a trusted transport or a separate auth layer |
| Update and rollback | `version` is just a number; choosing a version is the catalog/host's job |
| Sharing files between packages | Each package is self-contained; dedup is a later optimization |

## Drawbacks

- sha256 pins bytes, not semantics: two different builds are still two different packages.
- The manifest must be trusted: over a trusted transport the hash only guards corruption; guarding against a
  hostile manifest needs a signature.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Signed manifest (key pair) | Added key management; the MVP only needs integrity |
| Content-addressed store (hash in URL) | More complex URL space; the manifest already pins bytes |
| WASM with host imports | Breaks portability — bytes would not run on every runtime |
| No verification | Bytes could change silently between build and run |

## Example: use in this system

- `crates/apps/pack` builds the guest pair `<app>-server`/`<app>-ui` for `wasm32-unknown-unknown --release`,
  copies them to `dist/<app>/{server.wasm,ui/ui.wasm}`, calls `describe` through `WasmRuntime` and writes
  `manifest.json`.
- `crates/apps/web-demo` serves `dist/` statically at `/` so `{base}/{app}/manifest.json` resolves; `GET /apps`
  returns the catalog `{apps:[{id,pkg}]}`.
- `crates/apps/room` fetches manifest + artifacts by URL, verifies sha256 before instantiating on wasmi;
  `shell`, `mobile/*-demo` and `web/ui-demo` do the same on the client side with wasmtime/wasmi/JS.
