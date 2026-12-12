# PT-0006: Minimal delta session — catalog, action uplink, path-delta downlink, fold và scene diff

| Field   | Value      |
|---------|------------|
| RFC     | PT-0006    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | minimal delta session: hello catalog → load view artifact → opaque action uplink → broadcast path deltas → client fold, reframe và scene diff |

Abstract. Nhiều client cùng xem và sửa state của các extension cài sẵn trên một authority. Session tối
thiểu gồm: server chào catalog extension kèm link artifact; client tải view artifact về chạy local; client
gửi action opaque; server commit qua logic guest authoritative rồi broadcast delta mức path cho mọi
subscriber; mỗi client fold delta vào replica local, chạy lại view function và renderer diff scene mới
với scene cũ, chỉ patch node đổi. Đây là subset tối thiểu — ordering log, idempotency, replay và
presence nằm ngoài phạm vi. Pattern compose [PT-0003](pt-0003-scene-contract.md) (scene là output của
view function), [PT-0004](pt-0004-split-guest-model.md) (logic guest authoritative, view guest pure)
và [PT-0005](pt-0005-wasm-runtime-port.md) (view artifact chạy trên runtime nào cũng được).

## Luồng session

Là gì: đường đi của một action từ client intent tới scene đã patch trên mọi subscriber.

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
    C->>V: instantiate trên runtime của client
    loop mỗi action
        C->>S: action opaque + extension đích
        S->>S: decode, commit qua logic guest
        S-->>C: action_result (chỉ sender)
        S-->>C: changes: path deltas (mọi subscriber)
        C->>C: fold deltas vào replica, rev mới
        C->>V: view(state, viewer, now) → scene mới
        C->>C: diff scene mới vs cũ, patch node đổi
    end
```

## Message catalogue

Là gì: toàn bộ bề mặt protocol của session tối thiểu.

| Hướng | Message | Tới ai | Nội dung |
|---|---|---|---|
| S→C | `hello` | mỗi subscriber, ngay khi connect | catalog: extension id + link package |
| C→S | `action` | server | extension đích + action opaque |
| S→C | `changes` | mọi subscriber của scope | rev + danh sách path delta |
| S→C | `action_result` | chỉ sender | ok + rev + output, hoặc error |
| S→C | `error` | sender | frame không thuộc protocol |

- `changes` đi tới mọi subscriber kể cả sender; `action_result` chỉ tới sender.
- Frame không phải action được trả `error`, không ảnh hưởng session.
- Transport push (socket) hay HTTP request/response đều kích hoạt cùng một commit path và cùng broadcast.

## Catalog và bootstrap

Là gì: cách client biết extension nào tồn tại và lấy đủ đồ chơi để render.

- `hello` là message đầu tiên sau connect; catalog là danh sách `{id, link package}`.
- Client chọn extension → fetch manifest, verify hash của view artifact theo manifest, rồi fetch artifact.
- Client fetch full state snapshot một lần (`{rev, trees}`) để seed replica; extension chưa có state = rỗng.
- View artifact instantiate trên runtime của client qua port của [PT-0005](pt-0005-wasm-runtime-port.md).
- Client không bao giờ chạy logic guest; nó chỉ giữ replica và view artifact.

## Action uplink

Là gì: intent opaque đi lên, không mang state.

- Một loại message uplink duy nhất: extension đích + action bytes; cùng shape trên mọi transport.
- Server decode action bằng registration của extension rồi chạy logic guest authoritative
  ([PT-0004](pt-0004-split-guest-model.md)); guest quyết định commit hay reject.
- Reject → không commit, không broadcast; sender chỉ nhận `action_result` lỗi.
- Mọi commit đi qua một đường duy nhất: hai transport khác nhau không được có semantics khác nhau.

## Delta downlink

Là gì: chỉ path đã chạm được gửi, cho tất cả subscriber.

- Mỗi commit thành công → một `changes` frame `{rev, [{path, op}]}` broadcast tới mọi subscriber.
- Delta ở mức path: set hoặc delete giá trị tại một path — không gửi full state, không nested patch.
- `rev` tăng đúng một mỗi commit; client chỉ cần lưu giá trị mới nhất.
- Subscriber chậm hoặc lỡ frame → resync bằng full-state fetch; session tối thiểu không có replay cursor.
- Client chỉ fold delta của extension đang mở; extension khác resync khi được chọn lại.

## Client fold và reframe

Là gì: replica local cập nhật rồi view function chạy lại để sinh scene mới.

- Replica local là flat map `path → value` cộng `rev`; apply delta là set/delete tuyệt đối tại path,
  nên re-apply cùng delta là no-op.
- Sau mỗi fold, client chạy lại view function `(state, viewer, now) → scene` của
  [PT-0003](pt-0003-scene-contract.md); view guest là pure function của input.
- Renderer diff scene mới với scene cũ theo cấu trúc node, patch chỉ node đổi.
- Node được định danh bởi đường dẫn vị trí trong scene tree; subtree không đổi giữ nguyên view state
  cục bộ (draft input, caret, scroll, focus).

## Resync và fallback

Là gì: full state luôn là câu trả lời khi delta không còn dùng được.

- Reconnect hay nghi lỡ frame → fetch lại state snapshot, ghi đè replica, render lại từ đầu.
- HTTP-only client: POST action cho uplink, GET state cho resync; không cần socket vẫn đúng semantics.
- Không có cursor, sequence per client hay acknowledgement nào trong session tối thiểu.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| Ordering toàn cục, log cursor, replay | Chỉ arrival order + `rev`; resume = full-state fetch |
| Idempotency, dedup action | Retry của client có thể commit hai lần; cần call id ở tầng trên |
| Recording | Không có log; state chỉ là kết quả các commit đã qua |
| Presence | Không có kênh ephemeral nào |
| Optimistic draft | Client chỉ render confirmed state; mọi mutation là một round trip |
| Per-reader filtering | Broadcast đi tới mọi subscriber; mọi extension trong scope đều nhận delta của nhau |

## Ví dụ: dùng trong hệ thống này

- Server WS: `crates/apps/web-demo` `GET /rooms/{room}/ws` — `hello {room, apps:[{id,pkg}]}`;
  client gửi `{"type":"action","app","req"}`; commit xong server broadcast
  `{"type":"changes","app","rev","changes"}` tới mọi subscriber và trả
  `{"type":"action_result",...}` cho sender. `POST .../action` đi cùng dispatch path và cũng broadcast.
- Commit path: `room-core::Room::dispatch` — guest `run` → changes → apply vào tree map → `rev+1` →
  `snapshot`.
- Client: `crates/kits/app-client` là session core sans-I/O (trees map + `rev` +
  `apply_changes`/`apply_state_response`/`apply_action_response`/`frame`); `web/ui-demo/index.html`
  là transport + renderer: catalog từ `hello`, queue `changes` tới khi state sẵn sàng, keyed DOM diff
  patch chỉ node đổi, MutationObserver đếm mutation thật làm ground truth.
- Biến thể: `crates/apps/room` (RoomDO trên workerd) hiện chỉ có HTTP — cùng semantics commit,
  chưa có broadcast channel, state persist vào DO storage thay vì memory.

## Câu hỏi chưa giải quyết

- Khi nào cần nâng cấp lên full delta protocol (cursor, reader set, draft): khi resume bằng full state
  trở nên đắt hoặc extension cần optimistic UI.
- Broadcast queue hữu hạn: subscriber lag quá xa phải resync — ngưỡng nào là đủ cho workload thật.
