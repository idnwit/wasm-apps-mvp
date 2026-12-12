# PT-0004: Split guest model — một package, hai guest, hai vai trò

| Field   | Value      |
|---------|------------|
| RFC     | PT-0004    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | split guest model: một package hai guest vai trò disjoint — logic guest authoritative chạy host-side, view guest pure chạy client-side |

Abstract. Một package phân phối ([PT-0001](pt-0001-wasm-app-package.md)) mang hai wasm guest nói cùng ABI
([PT-0002](pt-0002-guest-abi.md)) nhưng vai trò disjoint: logic guest chạy duy nhất trên authority host — decode
action, mutate draft state, emit changes — còn view guest là pure function chạy trên replica ở client. Host sở
hữu committed state, guest sở hữu draft; ranh giới giữa chúng là các change absolute per-path. Client chỉ là
replica cộng intent sender, không bao giờ authority. Cùng package cho cùng behaviour trên mọi tier;
`snapshot`/`restore` cho draft sống sót qua restart. Scene do view guest emit tuân [PT-0003](pt-0003-scene-contract.md).

## Hai vai trò

Là gì: package chứa hai artifact wasm; role của mỗi artifact là convention của pattern này.

| | Logic guest | View guest |
|---|---|---|
| Vai trò | authoritative: quyết định mọi mutation | pure: map state → scene |
| State | giữ draft state (theo PT-0002) | stateless |
| Call target chính | `run`, `snapshot`, `restore` | `frame` |
| Nơi chạy | chỉ trên authority host | client local, hoặc host cho consumer không chạy wasm |
| Số instance | đúng một per scope | một per consumer |

- Cả hai đều nói ABI của [PT-0002](pt-0002-guest-abi.md); export set phân biệt vai trò, không phải ABI khác nhau.
- Logic guest chỉ execute trên authority host; client không chạy nó.
- View guest chạy được mọi tier có wasm runtime: cùng bytes, cùng output — package chỉ cần ship một lần.
- Hai vai trò không trộn: logic guest không render, view guest không mutate.

## Luồng end-to-end

Là gì: đường đi của một intent từ client tới committed change và scene mới.

```mermaid
sequenceDiagram
    participant U as User
    participant C as Client
    participant V as View guest
    participant H as Authority host
    participant G as Logic guest
    participant O as Other clients
    U->>C: intent (action payload từ scene node)
    C->>H: action + context
    H->>G: run(request)
    G-->>H: changes[] hoặc reject
    H->>H: commit: apply changes, rev+1
    H-->>C: outcome + changes
    H-->>O: changes (fan-out trong scope)
    C->>V: view(replica, viewer, now)
    V-->>C: scene
    C-->>U: scene → renderer
```

- Mọi mutation đi qua đúng một `run` call trên logic guest; không có mutation path thứ hai.
- Commit nguyên tử theo call: mọi change của một `Ok` apply cùng nhau, `rev` tăng một, fan-out một lần. `Err` không commit gì.
- Mỗi client trong scope nhận cùng committed changes theo cùng thứ tự → converge trên cùng state.
- Client re-view mỗi khi replica đổi, dù change đến từ action của mình hay của client khác.

## Ranh giới draft và committed

Là gì: guest giữ draft, host giữ committed; changes là biên giới giữa hai thế giới.

- Guest mutate draft trong `run` rồi trả changes; draft và committed chỉ lệch trong một call — sau commit chúng khớp lại.
- Change nên là absolute per-path (`set` value hoặc `delete` path): apply lặp là no-op nên client mirror idempotent, resync đơn giản.
- Host lưu snapshot blob sau mỗi commit và `restore` vào instance mới — draft sống sót qua restart/hibernate mà không replay action (mechanics thuộc [PT-0002](pt-0002-guest-abi.md)).
- Vì guest không import gì (PT-0002), nó không có wall clock hay randomness: mọi thứ nó cần — kể cả time — đến qua input.

## Trusted context

Là gì: request tách context tin cậy khỏi action payload opaque.

- Mỗi call request gồm hai phần: context (caller identity, role, `now`) và action payload opaque.
- Guest treat context là authoritative duy nhất; nó không tin actor claim nào bên trong action.
- Permission rule của app sống trong logic guest: nó đọc role từ context để accept hay reject. Host không enforce rule của app.
- Host không decode action; decode và validate là việc đầu tiên của logic guest.

## View guest chạy ở mọi tier

Là gì: view guest là pure function theo [PT-0003](pt-0003-scene-contract.md); nó không biết mình chạy ở đâu.

- Client giữ replica (committed state mirror) rồi gọi view function local: replica đổi → scene mới → renderer. Client không cần hỏi host để vẽ.
- Host cũng chạy view guest cho consumer không chạy wasm — endpoint headless trả scene do cùng bytes sinh ra.
- View guest stateless nên không cần `snapshot`/`restore`; mỗi call là pure function của input.

## Client không authority

Là gì: client giữ bản sao committed state và gửi intent; nó không bao giờ quyết định mutation.

- Client mirror là flat path→value map cộng rev; cập nhật từ state snapshot và changes — cùng semantics set/delete mọi nơi.
- Client không chạy logic guest, không decode action semantics, không predict hay mutate committed state: mọi thứ nó hiển thị đến từ committed changes.
- Latency của một intent là một round trip tới authority; đổi lại mọi client thấy cùng một truth, cùng thứ tự.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| Offline mutation, multi-authority | Một logic guest per scope; mọi intent phải tới được host |
| Ephemeral/presence channel | Model chỉ chở committed state; kênh ephemeral là contract riêng |
| Logic guest untrusted | Sandbox giới hạn syscall, không giới hạn semantics — rule của app vẫn do app tự enforce |
| Ai được gán context | Pattern giả định context đến từ phía tin cậy; auth layer là việc của deployment |

## Nhược điểm

- Hai guest đồng bộ contract bằng convention: action names, tree paths, hằng số nghiệp vụ phải khớp tay — `describe.actions` chỉ là hint, không enforce.
- Snapshot sau mỗi commit tốn serialize draft state mỗi action.
- View guest chạy lại mỗi frame: chi phí client tỉ lệ tần suất frame × kích thước replica.
- Package luôn chứa cả hai artifact kể cả khi một vai trò không dùng (app headless vẫn ship view bytes).

## Các alternative đã cân nhắc

| Alternative | Lý do không chọn |
|---|---|
| Một guest vừa logic vừa view | Phải chạy mọi tier → draft state và mutation path lộ ra client, hoặc client phải host được authority |
| Client-side logic + server chỉ sync state | Hai bản logic drift; server không verify được intent |
| Remote rendering (server gửi pixels) | Mất scene diff và native feel; tốn bandwidth mỗi frame |
| Native plugin per platform | Mất load-by-URL; mỗi platform một artifact, không còn "một package mọi nơi" |

## Ví dụ: dùng trong hệ thống này

- [`proto`](../../crates/kits/proto/src/lib.rs): `Manifest`, `RunRequest`/`RunOutput`/`Change`, `FrameRequest`/`Scene`; `Ctx` là trusted context.
- Guest pairs `counter-server`/`counter-ui`, `poll-server`/`poll-ui`: `poll` mirror hằng `OPTIONS` giữa hai guest bằng convention.
- [`app-abi`](../../crates/kits/app-abi/src/lib.rs) + [`app-host`](../../crates/kits/app-host/src/lib.rs): export set mỗi vai trò và port `WasmRuntime`/`WasmInstance`.
- [`room-core`](../../crates/kits/room-core/src/lib.rs): `Room::dispatch` — `run` → apply changes → `rev+1` → `snapshot`; `restore` cho instance mới.
- Hai host cùng protocol: [`web-demo`](../../crates/apps/web-demo/src/lib.rs) (wasmtime, state in-memory) và [`room` worker](../../crates/apps/room/src/lib.rs) (wasmi trong Durable Object, persist storage); cả hai verify sha256 theo manifest và chạy `ui.wasm` host-side cho endpoint `frame`.
- [`app-client`](../../crates/kits/app-client/src/lib.rs): session core mirror + `frame()`; [`shell`](../../crates/apps/shell/src/lib.rs) (wasmtime) và `web/ui-demo` (JS `WebAssembly`) là hai client tier dùng chung nó.
- MVP gap: client hiện tự khai `ctx` (kể cả `role`, `now`) trong `RunRequest`; enforcement thật của trusted context là việc của auth layer phía trên.

## Câu hỏi chưa giải quyết

- Hai guest đồng bộ contract bằng convention sẽ drift theo thời gian: có cần shared schema hay codegen cho action/path không, và khi nào.
