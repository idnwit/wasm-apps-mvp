# PT-0005: Wasm runtime port — one narrow port so the same guest bytes run on runtimes of different capability

| Field   | Value      |
|---------|------------|
| RFC     | PT-0005    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | wasm runtime port: instantiate + call exports through linear memory, so guests run on JIT, interpreter or managed runtimes |

Abstract. The same wasm guest must run on many host runtimes: JIT is fast but needs permission to compile
guest bytes, an interpreter is slow but runs where platforms forbid compilation, and a platform's managed
runtime reuses an existing engine. Pattern: one narrow two-method port — `instantiate` module bytes into an
instance, `call` a named export with input/output through linear memory — plus a unified `Limits` and error
contract. Each platform maps the port onto its runtime's own knobs; the guest does not know where it runs. The
`snapshot`/`restore` exports let guest state survive restart, hibernate and runtime changes. The pattern
executes guests per the [PT-0002](pt-0002-guest-abi.md) ABI and is the foundation for every host that runs
guests.

## Port

What it is: the minimal contract between host and guest — two methods, no more.

```mermaid
sequenceDiagram
    participant H as Host
    participant P as Runtime adapter
    participant G as Guest instance
    H->>P: instantiate(module bytes, limits)
    P-->>H: instance handle
    H->>P: call(export name, input bytes)
    P->>G: write input to in_ptr, call export(input len)
    G-->>P: output length
    P-->>H: output bytes from out_ptr
```

- The port exposes exactly `instantiate` and `call`. No store, memory handle, typed func or module handle
  leaks.
- The guest exports `memory`, `in_ptr()`, `out_ptr()` and call targets per the ABI; the wire shape belongs to
  [PT-0002](pt-0002-guest-abi.md), the port does not redefine it.
- Calls are sequential per instance; each instance owns its own store/memory so the host need not be
  thread-safe.
- One runtime holds many instances; engine/module can be shared, stores cannot.
- Export lookup is cached per instance after the first call; export names are `&'static str`.

## Limits

What it is: a resource budget applied at instantiate time, mapped onto each runtime's own knobs.

| Limit | Meaning | Maps to |
|---|---|---|
| `fuel` | Execution budget per call, in the runtime's native unit; `None` = platform default | the runtime's fuel metering |
| `max_memory` | Cap on linear memory bytes per instance | store memory cap |

- The budget is per-call: the host re-arms before each `call`, so one long call does not eat into the next.
- The fuel unit is runtime-native: the same value does not mean the same wall-clock on two runtimes.
- The port promises no wall-clock bound. Where a hard time budget is needed, the adapter exposes an extra knob
  (epoch/timeout) rather than assuming fuel converts.
- Exceeding a limit is a `Limit` error, distinct from an ordinary trap.

## Error contract

What it is: one unified error enum so guest misbehaviour never panics the host.

| Variant | When |
|---|---|
| instantiate | module bytes fail to compile/instantiate |
| missing export | a required export is missing or has the wrong signature |
| memory | writing input / reading output through linear memory fails |
| trap | the guest traps inside a call |
| limit | the guest exceeds a resource limit |
| bad length | the export returns a length outside the readable output region |

- The adapter translates the runtime's native errors into the contract; `reason` keeps the original string for
  debugging.
- Every guest-side error is an error value returned to the caller; the host MUST NOT panic on a bad guest.

## State migration: snapshot/restore

What it is: an export pair so guest-private state survives instance restarts and runtime changes.

- The guest holds its own draft state, the host holds committed state — that split belongs to
  [PT-0004](pt-0004-split-guest-model.md).
- The guest exports `snapshot` (returns opaque bytes) and `restore` (takes those bytes).
- The host stores the snapshot verbatim after every commit, calls `restore` on the new instance; it does not
  parse the contents.
- This lets state migrate across: hibernate/wake, process restart, adapter changes, runtime version changes —
  as long as the guest ABI is stable. The snapshot format belongs to the guest; the host is only a carrier.

## Choosing an adapter

What it is: same guest bytes, three platform capability profiles.

| Profile | When | Trade-off |
|---|---|---|
| JIT/native | platform allows compiling guest bytes at runtime | fastest; needs code-gen permission |
| Interpreter | platform forbids compilation (policy, sandbox) | slower; same bytes, same port |
| Managed/JS bridge | platform already has a wasm engine (browser) | depends on the platform's engine |

- The capability profile is a deployment decision, not a guest concern: the guest compiles once and runs
  everywhere.
- Each adapter is implemented on every platform backend it supports, or says plainly which backends are left
  out.

## Example: use in this system

- Port: `crates/kits/app-host` — `WasmRuntime::instantiate`, `WasmInstance::call`, `Limits`, `HostError`.
- Adapters: `crates/adapters/host-wasmtime` (desktop `shell`, `pack`, `web-demo` — native JIT) and
  `crates/adapters/host-wasmi` (RoomDO on workerd — JIT is forbidden, a pure-Rust interpreter running inside the
  DO's wasm; also builds for `wasm32-unknown-unknown` so browsers/tests can use it).
- `Limits::default()` sets a fuel budget per call and a memory cap. Server guests export
  `describe`/`run`/`snapshot`/`restore`, UI guests export `describe`/`frame`.
- `room-core` calls `snapshot` after every commit and `restore` when a guest wakes up — once the DO hibernates,
  the new instance gets its state back.

## Open questions

- Epoch/wall-clock budget is not yet in `Limits`; add it when a workload needs a hard bound.
- The JS-bridge adapter for the browser's managed runtime is not written yet — the port is narrow enough to add
  later.
