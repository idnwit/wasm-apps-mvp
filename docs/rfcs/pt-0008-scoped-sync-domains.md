# PT-0008: Scoped sync domains — one scope, many independent sync domains

| Field   | Value      |
|---------|------------|
| RFC     | PT-0008    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | scoped sync domains: a scope holds a set of named domains `{rev, trees}`, each domain its own writer authority, the delta channel tagged by domain |

Abstract. A collaboration scope (room, session) holds state for many different subsystems: scope metadata and
the host-owned extension list, plus per-extension state owned by that extension's guest — while every client
syncs all of it over ONE session/delta channel. The pattern splits a scope into a set of named **domains**:
each domain is `{rev, trees}` — its own revision counter and its own flat path→value map, a commit bumps
exactly one domain. Two kinds: **managed domains** (host-owned, mutations are host operations) and **guest
domains** (owned by the extension's authoritative guest, per [PT-0004](pt-0004-split-guest-model.md)). The delta
channel tags every change frame with a domain; the client keeps one mirror per domain. Install/uninstall is an
ordinary mutation on a managed domain — there is no separate control channel. The pattern composes
[PT-0004](pt-0004-split-guest-model.md) and [PT-0006](pt-0006-minimal-delta-session.md).

## Terms

| Term | Meaning |
|---|---|
| Scope | Collaboration unit: the room/session every domain belongs to |
| Domain | Named `{rev, trees}`; smallest unit of sync, snapshot and delivery |
| Managed / guest domain | Host-owned domain (host operation) / domain owned by an extension's authoritative guest |

## Domain model

What it is: the shape of a scope and the relation between its domains.

```
scope
├── "room"           managed   rev · trees
├── "members"        managed   rev · trees
├── "ext/counter"    guest     rev · trees · snapshot blob
└── "ext/poll"       guest     rev · trees · snapshot blob
```

- Domain ids are unique within a scope; every domain's `trees` has the same shape: a flat `path → value` map, path app-relative within that domain.
- A commit bumps exactly one domain's `rev`; there is no scope-wide revision. A guest domain may carry host-side extras (PT-0004's snapshot blob).
- The domain set is dynamic: a domain appears when created, disappears when destroyed (see lifecycle).

## The two domain kinds

What it is: who owns each kind and who may mutate it.

| | Managed domain | Guest domain |
|---|---|---|
| Owner | Host/scope | One authoritative guest of the extension |
| Mutation | Host operation, no guest call | That guest's `run` call (PT-0004) |
| Example | Scope metadata, member list, install registry | An extension's business state |

- Every guest-domain mutation goes through exactly one `run` call; there is no second mutation path (PT-0004).
- Every managed-domain mutation is a host decision; no guest writes into it on its own, and a guest does not read other domains.

## Flow: install then commit

What it is: install/uninstall propagate as ordinary data, then the guest domain's commits run on their own channel.

```mermaid
sequenceDiagram
    participant C as Client
    participant H as Host (authority)
    participant G as Logic guest
    participant O as Other clients
    C->>H: action install "counter" into managed domain "room"
    H->>H: set path /apps/counter in domain "room"
    H-->>C: changes(domain=room)
    H-->>O: changes(domain=room)
    C->>C: mirror[room] changed → load counter's view artifact
    C->>H: action into guest domain "ext/counter"
    H->>G: run(request) — input slice for that domain
    G-->>H: changes[]
    H->>H: apply into the domain's trees, rev+1
    H-->>C: changes(domain=ext/counter)
    H-->>O: changes(domain=ext/counter)
    C->>C: fold into mirror[ext/counter]
```

- An install is an ordinary commit on a managed domain: same validate path, same fan-out path.
- A client derives a new guest domain from the managed domain's delta, then fetches that domain's state snapshot when needed.

## Delta channel and mirror

What it is: one shared session channel carries the deltas of every domain, distinguished by tag.

- Every change frame on the channel carries a domain id; one frame carries the delta of exactly one domain.
- The client keeps a `domain → mirror {rev, trees}` map; folds each delta into the right mirror by tag.
- The fold rule stays the same: absolute set/delete per path, resync by full-state fetch (PT-0006); resync is per domain — one lagging domain does not block another.
- Cross-domain atomic commit is out of scope: one logical change touching two domains = two separate commits.

## Install/uninstall as data

What it is: extension lifecycle is expressed as mutations on a managed domain.

- Install = set a path in a managed domain listing the extension id and package link; uninstall = delete that path.
- A client sees the delta like any other change → loads or unloads the view artifact; no new message type, no control channel.
- The guest domain is created at install or first commit, destroyed/archived at uninstall — retention is a host decision.

## Guest isolation and ordering

What it is: a guest sees only its own domain, and no cross ordering is promised.

- `run`/`frame` input is sliced by the host per owned domain: the guest gets only its own trees, never sees other domains.
- Namespacing lives in the host's domain map, not in guest paths: guests stay app-relative (PT-0004).
- Deltas arrive in commit order within each domain, interleaving between domains is arbitrary; the client folds each mirror independently and needs no cross ordering.

## Limits

| Not solved | Note |
|---|---|
| Cross-domain atomic commit | One logical change, two domains = two commits; compensating logic is the app's job |
| Cross-domain ordering/consistency | Domains are independent; a client may see the "in-between" state of a two-step change |
| Guest writes managed domain | The pattern only defines host operations; whether a guest may request a managed write is host policy |

## Drawbacks

- The client keeps N mirrors: memory scales with subscribed domains, not just open extensions; domain ids must be unique and stable.
- Per-domain resync makes disconnect recovery more complex than a single snapshot; a dynamic domain set makes the client learn new domains via managed deltas then fetch state — two steps instead of one.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| One shared flat tree, path prefix as namespace | Loses per-domain rev/snapshot/isolation; one rev for every writer; path collisions between extensions |
| One session/channel per domain | N connections, N hellos; loses the clean fan-out and single control path |
| Guest domains only, no managed domain | Install registry and scope metadata have no home; lifecycle cannot be expressed as data |
| Separate control channel for install | A second path parallel to the delta path; same effect but two protocols to maintain |

## Example: use in this system

- [`room-core`](../../crates/kits/room-core/src/lib.rs): `Room{apps: BTreeMap<String,App>}` with `App{rev, trees,
  snapshot}` — already a set of per-extension guest domains, missing exactly a room-level managed domain; `dispatch`
  bumps the per-app rev, `apply_change` is absolute set/delete. [`proto`](../../crates/kits/proto/src/lib.rs): `Change{path,
  op}`, `RunRequest`/`RunOutput`, `Ctx` — guest input is already per-app, matching the slice-by-domain model.
- [`web-demo`](../../crates/apps/web-demo/src/lib.rs): `broadcast_changes` emits `{type:"changes", app, rev,
  changes}` — the `app` field is today's domain tag; `RoomSession` holds `Room` + guest map.
  [`app-client`](../../crates/kits/app-client/src/lib.rs) mirror is currently single-domain (trees + rev of one app);
  the pattern demands a mirror per domain. [`web/ui-demo/index.html`](../../web/ui-demo/index.html): `onChanges` filters
  `m.app !== currentApp` then drops — other domains only resync when selected again.
- [`room`](../../crates/apps/room/src/lib.rs): the Durable Object variant persists `Room` via serde — the serde shape is
  the serialization of the domain map.
- This pattern opens the way: add a room-level managed domain for room meta + installed-app list; the `changes`
  frame gets an explicit domain field (wire evolution).

## Open questions

- Post-uninstall retention: destroy immediately, archive with a TTL, or keep until reinstall — undecided.
- Do managed domains need per-reader filtering (e.g. member list readable in part only by admins).
- May one extension own several guest domains, or do several guests share one domain — the MVP assumes 1:1.
