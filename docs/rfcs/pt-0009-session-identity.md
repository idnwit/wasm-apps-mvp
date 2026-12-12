# PT-0009: Session identity & ephemeral presence — id do transport cấp, context được stamp, presence ngoài state

| Field   | Value      |
|---------|------------|
| RFC     | PT-0009    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | session identity & ephemeral presence: session id do server cấp per connection, trusted context được stamp lại trước dispatch, fact ephemeral trên kênh riêng không vào state |

Abstract. Handler cần actor identity và thời gian tin cậy, nhưng client có thể tự khai mọi trường trong
request. Pattern: transport cấp một session id khi client connect vào scope; mọi request sau đó được server
stamp lại các trường trusted context (actor, role, `now`) từ session trước khi dispatch — claim của client bị
discard, không merge. Identity khác authentication: ai được join scope và giữ role gì là việc của auth layer;
pattern chỉ bảo đảm id được stamp là server-issued per connection. Fact ephemeral (ai online, cursor, typing)
đi trên kênh riêng broadcast tới subscriber — không vào state tree, không rev, không replay; committed state
vẫn có thể ghi fact bền derive từ identity. Compose [PT-0004](pt-0004-split-guest-model.md) (trusted context)
và [PT-0006](pt-0006-minimal-delta-session.md) (session tối thiểu).

## Thuật ngữ

| Term | Nghĩa |
|---|---|
| Scope | Đơn vị sync mà subscriber join; mọi thứ dưới đây scoped theo nó |
| Session id | Định danh do transport cấp cho một connection trong một scope |
| Trusted context | Bộ trường handler tin cậy: actor id, role, `now` (PT-0004) |
| Stamping | Server ghi đè trusted context từ session trước khi dispatch |
| Ephemeral message | Fact không commit: join/leave/heartbeat, cursor, typing |

## Session identity do transport cấp

Là gì: id do server phát lúc handshake, client không tự chọn.

```mermaid
sequenceDiagram
    participant C as Client
    participant T as Transport (authority)
    participant G as Logic guest
    C->>T: connect(scope) kèm metadata tự khai
    T-->>C: hello-ack: session id + catalog
    T-->>C: ephemeral join (broadcast)
    loop mỗi request
        C->>T: request + context tự khai
        T->>T: stamp context từ session + now
        T->>G: dispatch(request đã stamp)
        G-->>T: effect / reject
        T-->>C: result (+ committed deltas)
    end
    C->>T: disconnect
    T-->>C: ephemeral leave (broadcast)
```

- Session id scoped theo (scope, connection): hai scope của cùng một connection mang hai id khác nhau.
- Id phát một lần trong handshake/hello-ack; client gửi kèm nó trong mọi request sau đó.
- Reconnect = connection mới = session id mới; model tối thiểu không có resume semantics.
- Transport không giữ connection (HTTP thuần) dùng handshake riêng hoặc token phiên do auth layer cấp —
  cùng một quy tắc: id phải server-issued.
- Metadata tự khai (display name, profile) đi kèm connect nhưng chỉ cosmetic, untrusted — không bao giờ
  vào trusted context.

## Context stamping

Là gì: trusted context của [PT-0004](pt-0004-split-guest-model.md) chỉ thật khi server ghi đè nó; đây là chỗ ghi đè xảy ra.

- Trước mỗi dispatch, server overwrite các trường trusted (actor id, nguồn role, `now`) bằng giá trị derive
  từ session; claim client gửi trong các trường đó bị discard, không merge.
- `now` là room time do server stamp lúc nhận request; monotonic trong scope, không bao giờ lùi; handler
  không đọc wall clock.
- Role trong context là role đã resolve ở transport/auth layer, không phải role client tự khai.
- Guest vẫn treat context là authoritative — stamping làm trust đó thành thật thay vì giả định.
- Stamping xảy ra một lần ở biên transport, trước mọi handler/guest call; downstream không re-stamp.

## Identity khác authentication

Là gì: pattern cấp danh tính per connection, không quyết ai là ai.

- Ai được join scope, bằng credential gì, giữ role nào — là auth layer của deployment.
- Pattern chỉ bảo đảm: id trong context là server-issued cho đúng connection đang gửi request.
- Một principal thật có thể mở nhiều connection → nhiều session id; mapping principal ↔ session là việc auth layer.
- Không có khái niệm "user" durable trong pattern; durable identity (account, profile bền) sống ở tầng trên.

## Ephemeral presence là kênh riêng

Là gì: fact về kết nối sống — broadcast cho subscriber, không commit.

| Loại | Trigger | Tới ai |
|---|---|---|
| join | connection vào scope | mọi subscriber, kể cả sender |
| leave | connection đóng hoặc timeout | mọi subscriber |
| heartbeat | timer server-side | nội bộ; UI suy ra liveness hoặc hỏi roster |

- Ephemeral message là loại frame riêng trên kênh subscriber, phân biệt rõ với committed deltas của
  [PT-0006](pt-0006-minimal-delta-session.md).
- Chúng không vào state tree, không tăng rev, không replay, không qua reducer.
- Subscriber join muộn nhận roster hiện tại một lần (snapshot presence) hoặc tự suy ra từ join/leave stream.
- Committed state vẫn được ghi durable fact derive từ identity: ví dụ author của một commit = session id
  tại thời điểm commit — đi qua action bình thường.
- Roster public trong scope theo mặc định; scope cần roster kín là việc auth layer.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| Authentication | Ai vào scope, role gì: auth layer của deployment |
| Durable identity | Session id chết theo connection; "cùng một người" qua reconnect do auth map |
| Ephemeral replay/cursor | Không rev; subscriber lag chỉ thấy fact mới hoặc roster snapshot |
| Privacy của roster | Ai online là public trong scope; scope kín cần auth ở trên |
| Resume session | Reconnect = id mới; resume semantics là việc tầng trên |

## Nhược điểm

- Client phải giữ và gửi session id kèm mọi request; transport stateless (HTTP) cần token phiên thay socket.
- Mỗi request trả giá một session lookup phía server trước dispatch.
- Reconnect đổi identity: durable fact ghi "ai viết" thấy hai id cho cùng một người nếu không có auth map.
- Presence không replay → client vào muộn cần roster snapshot hoặc chờ fact mới; thêm một message type.

## Các alternative đã cân nhắc

| Alternative | Lý do không chọn |
|---|---|
| Client tự khai identity, server tin | Mọi claim giả được; guest enforce rule trên dữ liệu client kiểm soát |
| Identity nằm trong action payload | Action opaque của app (PT-0004); tách trusted/untrusted là điểm của pattern |
| Presence commit vào state rồi xoá | Vào rev/log/replay/permission; ephemeral bị committed hoá, sai semantics |
| Session id sticky theo principal | Cần auth store phía server; MVP chỉ cần id per connection, resume ở tầng auth |
| Một kênh chung cho state và presence | Trộn hai semantics committed/ephemeral; subscriber không phân biệt được |

## Ví dụ: dùng trong hệ thống này

- [`proto`](../../crates/kits/proto/src/lib.rs): `Ctx { actor, id, role, now }` + `Role`; doc đã ghi guest
  "must treat it as authoritative" — RFC này định nghĩa chỗ server làm cho trust đó thật.
- [`web-demo`](../../crates/apps/web-demo/src/lib.rs): `WsAction` mang nguyên `RunRequest` từ client —
  `handle_client_msg` dispatch thẳng `req`; `ws_session` chưa có per-connection identity, `hello` chưa cấp
  `client_id`, doc tự ghi "there is no presence channel".
- [`room`](../../crates/apps/room/src/lib.rs): biến thể Durable Object cùng pass-through `RunRequest` qua
  HTTP `POST .../action`.
- Mọi client tự dựng ctx hôm nay: [`ui-demo`](../../web/ui-demo/index.html)
  (`ctx:{actor:"user",id:user,role:"user",now:Date.now()}`), [`shell`](../../crates/apps/shell/src/lib.rs),
  [`android-demo`](../../mobile/android-demo/src/lib.rs), [`ios-demo`](../../mobile/ios-demo/src/main.rs).
- Gap mà RFC đóng: [PT-0004](pt-0004-split-guest-model.md) `## Giới hạn` "Ai được gán context" và
  "Ephemeral/presence channel"; [PT-0006](pt-0006-minimal-delta-session.md) `## Giới hạn` "Presence".
- Planned: WS hello-ack cấp `client_id`; action frame được stamp `ctx` trước `Room::dispatch`; thêm presence
  join/leave broadcast.

## Câu hỏi chưa giải quyết

- HTTP-only client lấy session id ở đâu: token trong auth layer hay endpoint handshake riêng — phụ thuộc
  auth layer chưa viết.
- Roster snapshot cho late joiner: một message `presence_state` hay suy ra từ stream — chọn khi implement.
- Session id per (scope, connection) hay per connection toàn cục: MVP chọn per scope; cross-scope identity
  là việc auth.
