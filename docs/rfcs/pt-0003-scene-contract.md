# PT-0003: Scene contract — UI is data, the renderer only interprets

| Field   | Value      |
|---------|------------|
| RFC     | PT-0003    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | scene contract: view function (state, viewer, now) → scene data tree; the renderer is a dumb interpreter doing structural diffs |

Abstract. UI is not described with a platform's widget toolkit: it is a tree of typed nodes — pure data — produced by a pure view function from declared inputs. The renderer — GPU native, DOM, mobile — is only a dumb interpreter: walk the tree, build elements, forward intents verbatim, diff two consecutive scenes for a minimal patch. Same input gives the same tree, so live render, replay and headless tests share one path. The scene is data: serializable, hashable and snapshot-testable. The pattern is independent of wasm, transport and platform.

## Scene is data

What it is: everything the UI needs to draw is a tree of typed nodes; no widgets, no callbacks.

```
Scene
└── Column
    ├── Text { text }
    ├── Row
    │   ├── Button { label, action }
    │   └── Button { label, action }
    └── Input { label, value, action }
```

| Kind | Payload | Meaning |
|---|---|---|
| `column`, `row` | `children[]` | vertical / horizontal layout |
| `text` | `text` | static content |
| `button` | `label`, `action` | intent on activation |
| `input` | `label`, `value`, `action` | text field + intent on submit |

- A scene is a complete data value: serializable, hashable, diffable and snapshot-testable. The producer does not know which renderer exists.
- Each kind has a fixed payload; adding a kind or changing a payload is a contract change and must be versioned.
- `action` is opaque data, not a callback: the renderer sends the payload verbatim when the user activates it; for `input` it merges the field value into the template before sending.

## Pure view function

What it is: the scene is the output of `view(state, viewer, now)` — a pure function.

- Inputs are declared up front: the committed view state (read-only), viewer identity and viewer-scoped data, and `now` supplied by the caller.
- The view function has no wall clock, randomness, I/O or hidden state between calls; everything it needs arrives via input — including ephemeral input like presence if scoped.
- Same input gives the same scene, byte-identical: the condition for replay and headless render to follow the live path.
- It emits the whole scene every call; it does not diff — diffing is the renderer's job.

## Lifecycle of a frame

What it is: the path of a scene from state to pixels and the intent coming back.

```mermaid
sequenceDiagram
    participant S as Session
    participant V as View function
    participant R as Renderer
    participant A as Authority
    S->>V: view(state, viewer, now)
    V-->>S: scene (data tree)
    S->>R: new scene
    R->>R: diff with previous scene, minimal patch
    R-->>S: action payload (user intent)
    S->>A: send intent up
    A-->>S: committed changes → new view state
    S->>V: view(...) for the next scene
```

- The view reruns whenever an input changes: a committed change arrives, or ephemeral input changes.
- If the scene does not change the diff comes out empty: the renderer mutates nothing.

## The dumb renderer

What it is: the renderer only interprets the tree into platform elements; it does not know what the app logic is.

- The renderer walks the tree recursively; each kind maps to a native element per the renderer's theme. Every platform understands the same tree → the same UI.
- The renderer does not read state, does not run app logic, decides no content beyond the kind→element mapping and theme.
- The renderer owns transient view state: unsubmitted typing, caret, focus, scroll, selection. The scene does not carry them.
- Node identity is the positional path in the tree (index path), not a producer-set id: an unchanged subtree keeps its element and local view state.
- A new scene must not erase that transient state: the local draft wins over the committed value until submit.

## Scene diff

What it is: two consecutive scenes structurally diffed for minimal updates.

- The diff compares kind and payload of each node by position; identical subtrees are untouched.
- Reordering or inserting children makes the subtree at that position "new": its local view state is lost. Producers should keep the structure stable across frames.
- Update cost is proportional to the changed part of the tree, not the whole scene.

## Limits

| Does not solve | Note |
|---|---|
| Styling/theme per app | The scene only says structure + intent; theme belongs to the renderer |
| Rich content (images, media, canvas) | Fixed vocabulary; extending it = a versioned contract change |
| Stable identity on reorder | Key = position; reordering children loses that subtree's local view state |
| Continuous animation | The scene is a per-call snapshot; animation needs a separate ephemeral channel |

## Drawbacks

- The view function returns the full tree every call: encode/decode cost scales with UI size, not with the change; diffing cuts platform ops, not payload.
- The shared vocabulary forces every UI into one denominator; unfamiliar widgets must wait for a contract extension.
- No escape hatch: UI that cannot be expressed as a static tree cannot be rendered.

## Alternatives considered

| Alternative | Why not chosen |
|---|---|
| Producer calls the UI toolkit directly | Loses portability; one app-logic copy per platform |
| Retained widget tree on the client | App logic leaks into the client; two places to fix when UI changes |
| HTML/string markup | Not typed, no clean diff, not portable |
| Binary scene format | Loses debuggability; text encoding is enough at this scale, can be added later |

## Example: use in this system

- [`proto::Scene`/`Node`](../../crates/kits/proto/src/lib.rs): exactly 5 kinds `column`, `row`, `text`, `button`, `input`; `Scene { root }`.
- [`ui-gpui`](../../crates/adapters/ui-gpui/src/lib.rs): `SceneView` interpreter on GPUI; `input` is read-only — MVP gap.
- [`web/ui-demo/index.html`](../../web/ui-demo/index.html): DOM interpreter with keyed diff by index-path, MutationObserver as ground truth; `_dirty` holds unsubmitted text.
- Guests `counter-ui`, `poll-ui` export stateless `frame`: `FrameRequest { user, now, trees }` → `Scene`.
- [`app-client::frame`](../../crates/kits/app-client/src/lib.rs): builds the request from the mirror then returns the Scene; `shell` and the mobile demo share the same session core.

## Open questions

- Is the minimal node set enough for real apps: when must the vocabulary grow (rich text, dynamic lists, style hints) without breaking the contract.
