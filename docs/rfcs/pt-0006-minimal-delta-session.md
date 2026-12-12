# PT-0006: Minimal delta session — catalog, action uplink, path-delta downlink, fold and scene diff

| Field   | Value      |
|---------|------------|
| RFC     | PT-0006    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | minimal delta session: hello catalog → load view artifact → opaque action uplink → broadcast path deltas → client fold, reframe and scene diff |

Abstract. Many clients view and edit the state of installed extensions on one authority. The minimal session:
the server greets with an extension catalog plus artifact links; the client downloads the view artifact to run
locally; the client sends opaque actions; the server commits through the authoritative logic guest then
broadcasts path-level deltas to every subscriber; each client folds deltas into its local replica, reruns the
view function, and the renderer diffs the new scene against the old, patching only changed nodes. This is the
minimal subset — log ordering, idempotency, replay and presence are out of scope. The pattern composes
[PT-0003](pt-0003-scene-contract.md) (scene is the view function's output),
[PT-0004](pt-0004-split-guest-model.md) (authoritative logic guest, pure view guest) and
[PT-0005](pt-0005-wasm-runtime-port.md) (the view artifact runs on any runtime).

## Session flow

What it is: the path of an action from client intent to a patched scene on every subscriber.

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server (authority)
    participant P as Package host
    participant V as View artifact (client-side)
    C->>S: connect
    S-->>C: hello: catalog {extension → artifact link}
    C->>P: fetch manifest + view artifact
    C->>S: fetch state snapshot
    C->>V: instantiate on the client's runtime
    loop per action
        C->>S: opaque action + target extension
        S->>S: decode, commit via logic guest
        S-->>C: action_result (sender only)
        S-->>C: changes: path deltas (every subscriber)
        C->>C: fold deltas into replica, new rev
        C->>V: view(state, viewer, now) → new scene
        C->>C: diff new scene vs old, patch changed nodes
    end
```

## Message catalogue

What it is: the whole protocol surface of the minimal session.

| Direction | Message | To whom | Content |
|---|---|---|---|
| S→C | `hello` | every subscriber, right at connect | catalog: extension id + package link |
| C→S | `action` | server | target extension + opaque action |
| S→C | `changes` | every subscriber of the scope | rev + list of path deltas |
| S→C | `action_result` | sender only | ok + rev + output, or error |
| S→C | `error` | sender | frame outside the protocol |

- `changes` reaches every subscriber including the sender; `action_result` reaches only the sender.
- A frame that is not an action gets an `error` reply without affecting the session.
- Push transport (socket) or HTTP request/response both trigger the same commit path and the same broadcast.

## Catalog and bootstrap

What it is: how the client learns which extensions exist and gets everything it needs to render.

- `hello` is the first message after connect; the catalog is a list of `{id, package link}`.
- The client picks an extension → fetches the manifest, verifies the view artifact's hash per the manifest, then
  fetches the artifact.
- The client fetches the full state snapshot once (`{rev, trees}`) to seed the replica; an extension with no
  state = empty.
- The view artifact instantiates on the client's runtime via the [PT-0005](pt-0005-wasm-runtime-port.md) port.
- The client never runs the logic guest; it only keeps the replica and the view artifact.

## Action uplink

What it is: an opaque intent going up, carrying no state.

- One single uplink message kind: target extension + action bytes; same shape on every transport.
- The server decodes the action using the extension's registration then runs the authoritative logic guest
  ([PT-0004](pt-0004-split-guest-model.md)); the guest decides commit or reject.
- Reject → no commit, no broadcast; the sender only gets an `action_result` error.
- Every commit goes through a single path: two different transports must not have different semantics.

## Delta downlink

What it is: only touched paths are sent, to all subscribers.

- Every successful commit → one `changes` frame `{rev, [{path, op}]}` broadcast to every subscriber.
- Path-level deltas: set or delete a value at a path — no full state, no nested patch.
- `rev` increments by exactly one per commit; the client only needs to keep the latest value.
- A slow subscriber or a missed frame → resync via full-state fetch; the minimal session has no replay cursor.
- The client only folds deltas of the open extension; other extensions resync when selected again.

## Client fold and reframe

What it is: the local replica updates, then the view function reruns to produce a new scene.

- The local replica is a flat `path → value` map plus `rev`; applying a delta is an absolute set/delete at a
  path, so re-applying the same delta is a no-op.
- After each fold, the client reruns [PT-0003](pt-0003-scene-contract.md)'s view function
  `(state, viewer, now) → scene`; the view guest is a pure function of input.
- The renderer diffs the new scene against the old by node structure, patching only changed nodes.
- Nodes are identified by their position path in the scene tree; unchanged subtrees keep their local view state
  (draft input, caret, scroll, focus).

## Resync and fallback

What it is: full state is always the answer when deltas stop being usable.

- Reconnect or suspected missed frames → refetch the state snapshot, overwrite the replica, render from
  scratch.
- HTTP-only client: POST action for uplink, GET state for resync; no socket still gives correct semantics.
- There is no cursor, per-client sequence or acknowledgement in the minimal session.

## Limits

| Not solved | Note |
|---|---|
| Global ordering, log cursor, replay | Only arrival order + `rev`; resume = full-state fetch |
| Idempotency, action dedup | A client retry may commit twice; needs a call id at a higher layer |
| Recording | No log; state is only the result of past commits |
| Presence | No ephemeral channel |
| Optimistic draft | The client renders only confirmed state; every mutation is a round trip |
| Per-reader filtering | Broadcast reaches every subscriber; every extension in scope receives each other's deltas |

## Example: use in this system

- Server WS: `crates/apps/web-demo` `GET /rooms/{room}/ws` — `hello {room, apps:[{id,pkg}]}`; the client sends
  `{"type":"action","app","req"}`; once committed the server broadcasts
  `{"type":"changes","app","rev","changes"}` to every subscriber and returns `{"type":"action_result",...}` to
  the sender. `POST .../action` goes through the same dispatch path and also broadcasts.
- Commit path: `room-core::Room::dispatch` — guest `run` → changes → apply into the tree map → `rev+1` →
  `snapshot`.
- Client: `crates/kits/app-client` is the sans-I/O session core (trees map + `rev` +
  `apply_changes`/`apply_state_response`/`apply_action_response`/`frame`); `web/ui-demo/index.html` is the
  transport + renderer: catalog from `hello`, queues `changes` until state is ready, keyed DOM diff patches
  only changed nodes, a MutationObserver counting real mutations as ground truth.
- Variant: `crates/apps/room` (RoomDO on workerd) currently has only HTTP — same commit semantics, no broadcast
  channel yet, state persists into DO storage instead of memory.

## Open questions

- When to upgrade to a full delta protocol (cursor, reader set, draft): when resuming via full state gets
  expensive or extensions need optimistic UI.
- The broadcast queue is finite: subscribers lagging too far must resync — what threshold is enough for real
  workloads.
