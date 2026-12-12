# PT-0009: Session identity & ephemeral presence — transport-issued id, stamped context, presence outside state

| Field   | Value      |
|---------|------------|
| RFC     | PT-0009    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | session identity & ephemeral presence: a server-issued session id per connection, trusted context re-stamped before dispatch, ephemeral facts on a separate channel outside state |

Abstract. Handlers need actor identity and trusted time, but a client can self-declare every field in a
request. The pattern: the transport issues a session id when a client connects to a scope; every later
request gets its trusted context fields (actor, role, `now`) re-stamped from the session before dispatch —
the client's claims are discarded, not merged. Identity differs from authentication: who may join a scope
and which role they hold belongs to the auth layer; the pattern only guarantees the stamped id is
server-issued per connection. Ephemeral facts (who is online, cursor, typing) travel on a separate channel
broadcast to subscribers — never into the state tree, no rev, no replay; committed state may still record
durable facts derived from identity. Composes [PT-0004](pt-0004-split-guest-model.md) (trusted context) and
[PT-0006](pt-0006-minimal-delta-session.md) (minimal session).

## Terms

| Term | Meaning |
|---|---|
| Scope | Sync unit subscribers join; everything below is scoped by it |
| Session id | Identifier the transport issues for one connection in one scope |
| Trusted context | The fields a handler trusts: actor id, role, `now` (PT-0004) |
| Stamping | Server overwrites trusted context from the session before dispatch |
| Ephemeral message | Uncommitted fact: join/leave/heartbeat, cursor, typing |

## Transport-issued session identity

What it is: an id the server issues at handshake; the client does not pick it.

```mermaid
sequenceDiagram
    participant C as Client
    participant T as Transport (authority)
    participant G as Logic guest
    C->>T: connect(scope) with self-declared metadata
    T-->>C: hello-ack: session id + catalog
    T-->>C: ephemeral join (broadcast)
    loop per request
        C->>T: request + self-declared context
        T->>T: stamp context from session + now
        T->>G: dispatch(stamped request)
        G-->>T: effect / reject
        T-->>C: result (+ committed deltas)
    end
    C->>T: disconnect
    T-->>C: ephemeral leave (broadcast)
```

- A session id is scoped by (scope, connection): two scopes of the same connection carry two different ids.
- The id is issued once in handshake/hello-ack; the client sends it with every later request.
- Reconnect = new connection = new session id; the minimal model has no resume semantics.
- A transport that holds no connection (plain HTTP) uses a separate handshake or an auth-layer session token —
  same rule: the id must be server-issued.
- Self-declared metadata (display name, profile) rides along with connect but is cosmetic, untrusted — it
  never enters trusted context.

## Context stamping

What it is: [PT-0004](pt-0004-split-guest-model.md)'s trusted context is only real when the server overwrites it; this is where the overwrite happens.

- Before each dispatch, the server overwrites the trusted fields (actor id, role source, `now`) with values
  derived from the session; client claims in those fields are discarded, not merged.
- `now` is server-stamped room time at request receipt; monotonic within the scope, never goes back; handlers
  never read the wall clock.
- The context role is the role resolved at the transport/auth layer, not the role the client self-declares.
- The guest still treats context as authoritative — stamping makes that trust real instead of assumed.
- Stamping happens once at the transport edge, before any handler/guest call; downstream never re-stamps.

## Identity is not authentication

What it is: the pattern issues per-connection identity; it does not decide who anyone is.

- Who may join a scope, with which credential, holding which role — is the deployment's auth layer.
- The pattern only guarantees: the id in context is server-issued for exactly the connection sending the request.
- One real principal may open many connections → many session ids; the principal ↔ session mapping is the auth layer's job.
- There is no durable "user" concept in the pattern; durable identity (account, persistent profile) lives in a higher layer.

## Ephemeral presence is a separate channel

What it is: facts about live connections — broadcast to subscribers, never committed.

| Kind | Trigger | To whom |
|---|---|---|
| join | connection enters scope | every subscriber, sender included |
| leave | connection closes or times out | every subscriber |
| heartbeat | server-side timer | internal; the UI derives liveness or asks the roster |

- An ephemeral message is a separate frame kind on the subscriber channel, clearly distinct from
  [PT-0006](pt-0006-minimal-delta-session.md)'s committed deltas.
- They never enter the state tree, never bump rev, never replay, never pass through a reducer.
- A late-joining subscriber gets the current roster once (presence snapshot) or derives it from the join/leave stream.
- Committed state may still record durable facts derived from identity: e.g. a commit's author = the session id
  at commit time — through an ordinary action.
- The roster is public within the scope by default; a scope needing a closed roster is the auth layer's job.

## Limits

| Not solved | Note |
|---|---|
| Authentication | Who enters a scope, with which role: the deployment's auth layer |
| Durable identity | Session id dies with the connection; "same person" across reconnects is mapped by auth |
| Ephemeral replay/cursor | No rev; a lagging subscriber only sees new facts or a roster snapshot |
| Roster privacy | Who is online is public within the scope; closed scopes need auth above |
| Session resume | Reconnect = new id; resume semantics belong to a higher layer |

## Drawbacks

- The client must hold and send the session id with every request; a stateless transport (HTTP) needs a session token instead of a socket.
- Every request pays one session lookup on the server before dispatch.
- Reconnect changes identity: a durable fact recording "who wrote" sees two ids for the same person without an auth map.
- Presence does not replay → a late client needs a roster snapshot or waits for new facts; one more message type.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Client self-declares identity, server trusts it | Every claim can be forged; the guest enforces rules on client-controlled data |
| Identity inside the action payload | Actions are app-opaque (PT-0004); separating trusted/untrusted is the point of the pattern |
| Commit presence into state then delete | Enters rev/log/replay/permission; ephemeral gets committed, wrong semantics |
| Session id sticky per principal | Needs a server-side auth store; the MVP only needs an id per connection, resume lives in the auth layer |
| One shared channel for state and presence | Mixes two committed/ephemeral semantics; subscribers cannot tell them apart |

## Example: use in this system

- [`proto`](../../crates/kits/proto/src/lib.rs): `Ctx { actor, id, role, now }` + `Role`; the doc already says
  the guest "must treat it as authoritative" — this RFC defines where the server makes that trust real.
- [`web-demo`](../../crates/apps/web-demo/src/lib.rs): `WsAction` carries the client's `RunRequest` verbatim —
  `handle_client_msg` dispatches `req` directly; `ws_session` has no per-connection identity yet, `hello` does not
  issue `client_id`, the doc itself notes "there is no presence channel".
- [`room`](../../crates/apps/room/src/lib.rs): the Durable Object variant also passes `RunRequest` through
  the HTTP `POST .../action`.
- Every client builds ctx itself today: [`ui-demo`](../../web/ui-demo/index.html)
  (`ctx:{actor:"user",id:user,role:"user",now:Date.now()}`), [`shell`](../../crates/apps/shell/src/lib.rs),
  [`android-demo`](../../mobile/android-demo/src/lib.rs), [`ios-demo`](../../mobile/ios-demo/src/main.rs).
- The gap this RFC closes: [PT-0004](pt-0004-split-guest-model.md) `## Limits` "Who gets context assigned" and
  "Ephemeral/presence channel"; [PT-0006](pt-0006-minimal-delta-session.md) `## Limits` "Presence".
- Planned: WS hello-ack issues `client_id`; the action frame gets `ctx` stamped before `Room::dispatch`; add
  presence join/leave broadcast.

## Open questions

- Where does an HTTP-only client get a session id: a token in the auth layer or a dedicated handshake endpoint — depends
  on the auth layer not yet written.
- Roster snapshot for late joiners: one `presence_state` message or derived from the stream — decide at implementation.
- Session id per (scope, connection) or per connection globally: the MVP picks per scope; cross-scope identity
  is the auth layer's job.
