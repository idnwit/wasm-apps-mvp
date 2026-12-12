# PT-0004: Split guest model — one package, two guests, two roles

| Field   | Value      |
|---------|------------|
| RFC     | PT-0004    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | split guest model: one package, two guests with disjoint roles — authoritative logic guest runs host-side, pure view guest runs client-side |

Abstract. A distributed package ([PT-0001](pt-0001-wasm-app-package.md)) carries two wasm guests speaking the
same ABI ([PT-0002](pt-0002-guest-abi.md)) but with disjoint roles: the logic guest runs only on the authority
host — decoding actions, mutating draft state, emitting changes — while the view guest is a pure function
running on the client replica. The host owns committed state, the guest owns draft; the boundary between them
is absolute per-path changes. The client is only a replica plus an intent sender, never authority. The same
package yields the same behaviour on every tier; `snapshot`/`restore` let drafts survive restart. Scenes emitted
by the view guest follow [PT-0003](pt-0003-scene-contract.md).

## Two roles

What it is: a package holds two wasm artifacts; each artifact's role is a convention of this pattern.

| | Logic guest | View guest |
|---|---|---|
| Role | authoritative: decides every mutation | pure: maps state → scene |
| State | holds draft state (per PT-0002) | stateless |
| Main call target | `run`, `snapshot`, `restore` | `frame` |
| Runs on | only on the authority host | client local, or host for consumers that do not run wasm |
| Instances | exactly one per scope | one per consumer |

- Both speak the [PT-0002](pt-0002-guest-abi.md) ABI; the export set distinguishes roles, not a different ABI.
- The logic guest executes only on the authority host; clients do not run it.
- The view guest runs on any tier with a wasm runtime: same bytes, same output — the package ships once.
- The roles never mix: the logic guest does not render, the view guest does not mutate.

## End-to-end flow

What it is: the path of an intent from the client to a committed change and a new scene.

```mermaid
sequenceDiagram
    participant U as User
    participant C as Client
    participant V as View guest
    participant H as Authority host
    participant G as Logic guest
    participant O as Other clients
    U->>C: intent (action payload from a scene node)
    C->>H: action + context
    H->>G: run(request)
    G-->>H: changes[] or reject
    H->>H: commit: apply changes, rev+1
    H-->>C: outcome + changes
    H-->>O: changes (fan-out within scope)
    C->>V: view(replica, viewer, now)
    V-->>C: scene
    C-->>U: scene → renderer
```

- Every mutation goes through exactly one `run` call on the logic guest; there is no second mutation path.
- Commit is atomic per call: all changes of one `Ok` apply together, `rev` increments by one, fan-out happens
  once. `Err` commits nothing.
- Every client in scope receives the same committed changes in the same order → converges on the same state.
- The client re-views whenever the replica changes, whether the change came from its own action or another
  client's.

## Draft/committed boundary

What it is: the guest holds draft, the host holds committed; changes are the boundary between the two worlds.

- The guest mutates draft inside `run` then returns changes; draft and committed diverge only within one call —
  after commit they match again.
- Changes should be absolute per-path (`set` a value or `delete` a path): re-applying is a no-op, so the client
  mirror is idempotent and resync is simple.
- The host stores a snapshot blob after every commit and `restore`s it into a new instance — draft survives
  restart/hibernate without replaying actions (mechanics belong to [PT-0002](pt-0002-guest-abi.md)).
- Because the guest imports nothing (PT-0002), it has no wall clock or randomness: everything it needs —
  including time — arrives through input.

## Trusted context

What it is: a request separates trusted context from the opaque action payload.

- Every call request has two parts: context (caller identity, role, `now`) and an opaque action payload.
- The guest treats context as the only authority; it trusts no actor claim inside the action.
- App permission rules live in the logic guest: it reads role from context to accept or reject. The host does
  not enforce app rules.
- The host does not decode actions; decode and validate are the logic guest's first job.

## View guest runs on every tier

What it is: the view guest is a pure function per [PT-0003](pt-0003-scene-contract.md); it does not know where
it runs.

- The client keeps a replica (committed state mirror) then calls the view function locally: replica changes →
  new scene → renderer. The client does not ask the host to draw.
- The host also runs the view guest for consumers that cannot run wasm — the headless endpoint returns scenes
  produced by the same bytes.
- The view guest is stateless so it needs no `snapshot`/`restore`; every call is a pure function of input.

## Client is not authority

What it is: the client keeps a copy of committed state and sends intents; it never decides mutations.

- The client mirror is a flat path→value map plus rev; updates come from state snapshots and changes — the same
  set/delete semantics everywhere.
- The client does not run the logic guest, decode action semantics, predict or mutate committed state:
  everything it shows comes from committed changes.
- An intent's latency is one round trip to the authority; in exchange every client sees the same truth, in the
  same order.

## Limits

| Not solved | Note |
|---|---|
| Offline mutation, multi-authority | One logic guest per scope; every intent must reach the host |
| Ephemeral/presence channel | The model carries only committed state; the ephemeral channel is a separate contract |
| Untrusted logic guest | The sandbox limits syscalls, not semantics — app rules are still enforced by the app itself |
| Who gets context assigned | The pattern assumes context comes from a trusted side; the auth layer is deployment's job |

## Drawbacks

- Two guests sync their contract by convention: action names, tree paths and business constants must match by
  hand — `describe.actions` is only a hint, not enforced.
- A snapshot after every commit costs serializing draft state per action.
- The view guest reruns every frame: client cost scales with frame rate × replica size.
- The package always contains both artifacts even when one role is unused (a headless app still ships view
  bytes).

## Alternatives considered

| Alternative | Why not |
|---|---|
| One guest doing both logic and view | Must run on every tier → draft state and the mutation path are exposed to the client, or the client must host the authority |
| Client-side logic + server only syncs state | Two copies of the logic drift; the server cannot verify intents |
| Remote rendering (server sends pixels) | Loses scene diff and native feel; costs bandwidth every frame |
| Native plugin per platform | Loses load-by-URL; one artifact per platform, no more "one package everywhere" |

## Example: use in this system

- [`proto`](../../crates/kits/proto/src/lib.rs): `Manifest`, `RunRequest`/`RunOutput`/`Change`,
  `FrameRequest`/`Scene`; `Ctx` is the trusted context.
- Guest pairs `counter-server`/`counter-ui`, `poll-server`/`poll-ui`: `poll` mirrors the `OPTIONS` constant
  between the two guests by convention.
- [`app-abi`](../../crates/kits/app-abi/src/lib.rs) + [`app-host`](../../crates/kits/app-host/src/lib.rs): the
  export set per role and the `WasmRuntime`/`WasmInstance` port.
- [`room-core`](../../crates/kits/room-core/src/lib.rs): `Room::dispatch` — `run` → apply changes → `rev+1` →
  `snapshot`; `restore` for new instances.
- Two hosts on the same protocol: [`web-demo`](../../crates/apps/web-demo/src/lib.rs) (wasmtime, in-memory
  state) and the [`room` worker](../../crates/apps/room/src/lib.rs) (wasmi inside a Durable Object, persisted
  storage); both verify sha256 per the manifest and run `ui.wasm` host-side for the `frame` endpoint.
- [`app-client`](../../crates/kits/app-client/src/lib.rs): session core mirror + `frame()`;
  [`shell`](../../crates/apps/shell/src/lib.rs) (wasmtime) and `web/ui-demo` (JS `WebAssembly`) are two client
  tiers sharing it.
- MVP gap: the client currently self-declares `ctx` (including `role`, `now`) in `RunRequest`; real
  trusted-context enforcement is the job of the auth layer above.

## Open questions

- Two guests syncing their contract by convention will drift over time: is a shared schema or codegen needed
  for actions/paths, and when.
