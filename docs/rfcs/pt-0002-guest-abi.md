# PT-0002: Guest ABI — host calls wasm via linear memory, exports `fn(u32)->u32`

| Field   | Value      |
|---------|------------|
| RFC     | PT-0002    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | guest ABI: request/response bytes via linear memory at export-provided pointers, call targets are `fn(u32)->u32` exports |

Abstract. A host needs to call wasm code like a function call with request/response, on every runtime, no WASI,
no imports. A guest is a plain wasm module exporting `memory`, two functions `in_ptr`/`out_ptr` returning buffer
offsets, and a set of call-target exports with signature `fn(u32)->u32`: the host writes input bytes at
`in_ptr`, calls the export with the input length, reads `out_len` bytes at `out_ptr`. The `describe` export
returns the guest's contract; `snapshot`/`restore` let the host migrate draft state between instances. The ABI
is the whole interface, so the same bytes run on JIT, interpreter or JS bridge. Artifacts speaking this ABI are
distributed as [PT-0001](pt-0001-wasm-app-package.md).

## Memory protocol

What it is: how request/response bytes travel through the guest's linear memory.

```
guest linear memory
┌──────────────────┬──────────────────┐
│ in buffer        │ out buffer       │
│ offset in_ptr()  │ offset out_ptr() │
│ cap: `IN_CAP`    │ cap: `OUT_CAP`   │
└──────────────────┴──────────────────┘

host: memory[in_ptr .. in_ptr+len] ← input
host: n = export(len)               // fn(u32) -> u32
host: output ← memory[out_ptr .. out_ptr+n]
```

- Every call target is `fn(u32)->u32`: the argument is the input length, the return is the output length; the
  payload carries no prefix of its own.
- `in_ptr()`/`out_ptr()` return stable offsets; the guest reserves capacity on the first call, so the host
  caches the addresses for the instance's lifetime.
- Buffer caps are guest SDK `const`s (`IN_CAP`, `OUT_CAP`); input is clamped, output truncated — the guest keeps
  responses small.
- Exports that need no input (`describe`, `snapshot`) are still called by the host with the same signature,
  with len 0.
- The host checks that `out_ptr + n` lies inside memory before reading; a guest-reported length outside memory
  is a protocol error.
- Payloads are raw bytes; JSON is a convention of the app layer above the ABI.

## Exports

What it is: the catalogue of exports a guest must have; two profiles by guest kind.

| Export | Signature | Role |
|---|---|---|
| `memory` | linear memory | the only byte channel |
| `in_ptr`, `out_ptr` | `() -> u32` | offsets of the two buffers |
| `describe` | `(u32)->u32` | returns the contract: id, abi, version, actions |
| `run` / `frame` | `(u32)->u32` | main call target (logic / view) |
| `snapshot`, `restore` | `(u32)->u32` | export / reload draft state |

- Two profiles: logic guests (`describe`, `run`, `snapshot`, `restore`) hold state; view guests (`describe`,
  `frame`) are stateless.
- `describe` is self-description: the host reads the contract without a manifest.
- snapshot/restore are a per-profile pair: view guests do not have them, the host does not call them.
- The ABI identifier (`name/rev`) appears in `describe` output and the manifest; changing the contract =
  bumping the version.

## Call sequence

What it is: one call from the host side.

```mermaid
sequenceDiagram
    participant H as Host
    participant G as Guest
    H->>G: in_ptr(), out_ptr() — once, cached
    loop per request
        H->>G: write input bytes at in_ptr
        H->>G: n = export(len)
        G-->>H: read n bytes at out_ptr
    end
```

- Calls are sequential per instance; the host serializes access because the guest is single-threaded.
- The guest returns only when done; no async, callbacks or streaming in the MVP.
- Each call is ABI-independent; guest state lives in the instance between calls.

## Guest implementation

What it is: the guest side is just a `fn(&[u8])->Vec<u8>` handler plus export plumbing.

- A guest writes one handler per export: read input from the buffer, return the bytes the handler produces.
- State lives in the guest's thread-local/statics; the host cannot see it, only the bytes.
- The guest has no I/O, clock or randomness — all input arrives as bytes; time is passed by the host in the
  request.
- On bad input the guest returns an error payload in the output; a trap is a bug, the host catches it as a
  typed error.

## State migration

What it is: `snapshot`/`restore` let the host swap instances without losing draft state.

- After every successful call the host calls `snapshot` and stores the opaque blob.
- When a new instance is needed — restart, runtime switch, hibernate — the host instantiates and calls
  `restore` with that blob.
- The snapshot is opaque to the host: only the guest understands the format; the host stores and echoes it
  verbatim.
- Stateless view guests skip this pair; each of their calls is a pure function of the input.

## Limits and failure

- The host applies resource limits at instantiate: per-call fuel and a linear-memory cap; exceeding them → a
  limit error, the host does not panic.
- Trap, missing export or wrong signature → a typed host error; every guest-side error becomes an error value.
- The host never trusts a guest-returned length without checking it lies within memory.

## Test

- Pointers stay stable across calls; input/output round-trips the exact bytes; clamp/truncate at the caps.
- `snapshot` → `restore` on a new instance recreates the draft; view guests do not need this export pair.
- A guest trap or an out-of-memory length becomes a host error, not a panic.

## Limits

| Does not solve | Note |
|---|---|
| Streaming or very large payloads | One in buffer, one out buffer; large payloads are chunked at the app layer |
| Concurrent calls per instance | Calls are sequential; parallelism is the host multiplying instances |
| Guest calling the host | No imports — the guest cannot call out on its own |

## Drawbacks

- Copying through linear memory both ways costs one memcpy per direction; large payloads are slow.
- The `fn(u32)->u32` signature carries no type — protocol errors only surface when decoding the payload.
- JSON-per-call has encode/decode cost; the ABI does not care but the app layer pays.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| WASI | Exposes filesystem/env/clock — breaks "bytes in, bytes out" and portability |
| Host-defined imports | Every runtime gets its own interface; bytes lose portability |
| Component Model / WIT | The canonical ABI is heavy; the MVP needs a small reviewable surface |
| Multi-value or typed params | One signature suffices for request/response |

## Example: use in this system

- `crates/kits/app-abi` provides buffer helpers and the `server_exports!`/`ui_exports!` macros that generate
  exports; `IN_CAP`, `OUT_CAP` are guest SDK consts.
- `crates/kits/app-host` defines the `WasmRuntime`/`WasmInstance::call(export, &[u8])` port; the
  wasmtime/wasmi adapters write input at `in_ptr`, call `TypedFunc<u32,u32>`, read `out_ptr`.
- Guests `counter-*`/`poll-*` write `fn(&[u8])->Vec<u8>` handlers; `describe` returns `{id, abi, version,
  actions}`.
- `room-core` calls `snapshot` after every successful dispatch and `restore` when a guest wakes; UI guests
  only have `frame`.
