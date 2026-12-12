# PT-0008: Scoped sync domains — một scope, nhiều domain sync độc lập

| Field   | Value      |
|---------|------------|
| RFC     | PT-0008    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | scoped sync domains: một scope chứa tập named domain `{rev, trees}`, mỗi domain một writer authority riêng, delta channel tag theo domain |

Abstract. Một scope cộng tác (room, session) chứa state của nhiều subsystem khác nhau: metadata của scope và
danh sách extension do host sở hữu, cộng state per-extension do guest của từng extension sở hữu — trong khi mọi
client sync tất cả qua MỘT session/delta channel. Pattern chia scope thành tập **domain** có tên: mỗi domain là
`{rev, trees}` — counter revision riêng và flat path→value map riêng, commit bump đúng một domain. Hai loại:
**managed domain** (host sở hữu, mutation là host operation) và **guest domain** (guest authoritative của
extension sở hữu, theo [PT-0004](pt-0004-split-guest-model.md)). Delta channel tag mọi change frame bằng domain;
client giữ một mirror per domain. Install/uninstall là mutation thường trên managed domain — không có control
channel riêng. Pattern compose [PT-0004](pt-0004-split-guest-model.md) và [PT-0006](pt-0006-minimal-delta-session.md).

## Thuật ngữ

| Term | Nghĩa |
|---|---|
| Scope | Đơn vị cộng tác: room/session mà mọi domain thuộc về |
| Domain | `{rev, trees}` có tên; đơn vị sync, snapshot và delivery nhỏ nhất |
| Managed / guest domain | Domain do host sở hữu (host operation) / do một guest authoritative của extension sở hữu |

## Domain model

Là gì: shape của scope và quan hệ giữa các domain.

```
scope
├── "room"           managed   rev · trees
├── "members"        managed   rev · trees
├── "ext/counter"    guest     rev · trees · snapshot blob
└── "ext/poll"       guest     rev · trees · snapshot blob
```

- Domain id unique trong scope; `trees` của mọi domain cùng shape: flat `path → value` map, path app-relative trong domain đó.
- Commit bump đúng một domain's `rev`; không có scope-wide revision. Guest domain có thể kèm host-side extras (snapshot blob của PT-0004).
- Domain set là dynamic: domain xuất hiện khi được tạo, biến mất khi bị huỷ (xem lifecycle).

## Hai loại domain

Là gì: ai sở hữu và ai được mutate mỗi loại.

| | Managed domain | Guest domain |
|---|---|---|
| Owner | Host/scope | Một guest authoritative của extension |
| Mutation | Host operation, không qua guest call | `run` call của guest đó (PT-0004) |
| Ví dụ | Scope metadata, member list, install registry | State nghiệp vụ của một extension |

- Mọi mutation của guest domain đi qua đúng một `run` call; không có mutation path thứ hai (PT-0004).
- Mọi mutation của managed domain là quyết định của host; không guest nào tự ghi vào, và guest không đọc domain khác.

## Luồng: install rồi commit

Là gì: install/uninstall lan truyền như data thường, rồi commit của guest domain chạy trên kênh riêng.

```mermaid
sequenceDiagram
    participant C as Client
    participant H as Host (authority)
    participant G as Logic guest
    participant O as Other clients
    C->>H: action install "counter" vào managed domain "room"
    H->>H: set path /apps/counter trong domain "room"
    H-->>C: changes(domain=room)
    H-->>O: changes(domain=room)
    C->>C: mirror[room] đổi → load view artifact của counter
    C->>H: action vào guest domain "ext/counter"
    H->>G: run(request) — input slice theo domain đó
    G-->>H: changes[]
    H->>H: apply vào trees của domain, rev+1
    H-->>C: changes(domain=ext/counter)
    H-->>O: changes(domain=ext/counter)
    C->>C: fold vào mirror[ext/counter]
```

- Một install là một commit thường trên managed domain: cùng đường validate, cùng đường fan-out.
- Client suy ra guest domain mới từ delta của managed domain, rồi fetch state snapshot của domain đó khi cần.

## Delta channel và mirror

Là gì: session channel chung chở delta của mọi domain, phân biệt bằng tag.

- Mọi change frame trên channel mang domain id; một frame chở delta của đúng một domain.
- Client giữ map `domain → mirror {rev, trees}`; fold delta vào đúng mirror theo tag.
- Fold rule giữ nguyên: absolute set/delete per path, resync bằng full-state fetch (PT-0006); resync là per domain — một domain lag không chặn domain khác.
- Cross-domain atomic commit ngoài phạm vi: một logical change chạm hai domain = hai commit riêng.

## Install/uninstall như data

Là gì: lifecycle của extension biểu diễn bằng mutation trên managed domain.

- Install = set một path trong managed domain liệt kê extension id và link package; uninstall = delete path đó.
- Client thấy delta như mọi change khác → load hoặc unload view artifact; không message type mới, không control channel.
- Guest domain tạo lúc install hoặc first commit, huỷ/archive lúc uninstall — retention là quyết định của host.

## Guest isolation và ordering

Là gì: guest chỉ thấy domain mình, và không có ordering chéo nào được hứa.

- Input của `run`/`frame` được host slice theo domain sở hữu: guest nhận trees của riêng nó, không thấy domain khác.
- Namespacing nằm ở domain map của host, không ở path của guest: guest vẫn app-relative (PT-0004).
- Delta tới theo commit order trong từng domain, interleaving giữa các domain tuỳ ý; client fold từng mirror độc lập, không cần thứ tự chéo.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| Atomic commit chéo domain | Một logical change hai domain = hai commit; compensating logic là việc của app |
| Ordering/consistency chéo domain | Domains độc lập; client có thể thấy trạng thái "giữa" của một thay đổi hai bước |
| Guest ghi managed domain | Pattern chỉ định nghĩa host operation; guest có được request một managed write là policy của host |

## Nhược điểm

- Client giữ N mirror: memory tỉ lệ số domain được subscribe, không chỉ extension đang mở; domain id phải unique và ổn định.
- Resync per domain làm disconnect recovery phức tạp hơn một snapshot duy nhất; dynamic domain set đòi client học domain mới qua managed delta rồi fetch state — hai bước thay vì một.

## Các alternative đã cân nhắc

| Alternative | Lý do không chọn |
|---|---|
| Một flat tree chung, path prefix làm namespace | Mất per-domain rev/snapshot/isolation; một rev cho mọi writer; path collision giữa extension |
| Một session/channel per domain | N kết nối, N hello; mất fan-out gọn và một control path duy nhất |
| Chỉ guest domains, không managed domain | Install registry và scope metadata không có nhà; lifecycle không biểu diễn được bằng data |
| Control channel riêng cho install | Đường thứ hai song song delta path; cùng một hiệu ứng nhưng hai protocol phải maintain |

## Ví dụ: dùng trong hệ thống này

- [`room-core`](../../crates/kits/room-core/src/lib.rs): `Room{apps: BTreeMap<String,App>}` với `App{rev, trees,
  snapshot}` — đã là một tập guest domain per-extension, thiếu đúng managed domain mức room; `dispatch` bump
  per-app rev, `apply_change` là absolute set/delete. [`proto`](../../crates/kits/proto/src/lib.rs): `Change{path,
  op}`, `RunRequest`/`RunOutput`, `Ctx` — input của guest hiện là per-app, khớp mô hình slice-theo-domain.
- [`web-demo`](../../crates/apps/web-demo/src/lib.rs): `broadcast_changes` emit `{type:"changes", app, rev,
  changes}` — field `app` chính là domain tag hôm nay; `RoomSession` giữ `Room` + guest map.
  [`app-client`](../../crates/kits/app-client/src/lib.rs) mirror hiện single-domain (trees + rev của một app);
  pattern đòi mirror per domain. [`web/ui-demo/index.html`](../../web/ui-demo/index.html): `onChanges` lọc
  `m.app !== currentApp` rồi drop — domain khác chỉ resync khi được chọn lại.
- [`room`](../../crates/apps/room/src/lib.rs): biến thể DO persist `Room` qua serde — serde shape chính là
  serialization của domain map.
- Thay đổi pattern này mở đường: thêm managed domain mức room cho room meta + installed-app list; frame
  `changes` có field domain tường minh (wire evolution).

## Câu hỏi chưa giải quyết

- Retention sau uninstall: huỷ ngay, archive có TTL, hay giữ tới khi reinstall — chưa chốt.
- Managed domain có cần per-reader filtering không (ví dụ member list chỉ admin đọc phần riêng).
- Một extension được sở hữu nhiều guest domain, hay nhiều guest share một domain — MVP giả định 1:1.
