# PT-0003: Scene contract — UI là data, renderer chỉ diễn giải

| Field   | Value      |
|---------|------------|
| RFC     | PT-0003    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | scene contract: view function (state, viewer, now) → scene data tree; renderer là dumb interpreter diff structural |

Abstract. UI không được mô tả bằng widget toolkit của platform: nó là một tree of typed nodes — data thuần —
do một view function pure sinh ra từ input đã khai báo. Renderer — GPU native, DOM, mobile — chỉ là dumb
interpreter: walk tree, dựng element, forward intent nguyên văn, diff hai scene liên tiếp để patch tối thiểu.
Cùng input cho cùng tree nên live render, replay và headless test đi chung một đường. Scene là data:
serialize, hash và snapshot-test được. Pattern độc lập với wasm, transport và platform.

## Scene là data

Là gì: toàn bộ UI cần vẽ là một tree các node typed; không widget, không callback.

```
Scene
└── Column
    ├── Text { text }
    ├── Row
    │   ├── Button { label, action }
    │   └── Button { label, action }
    └── Input { label, value, action }
```

| Kind | Payload | Nghĩa |
|---|---|---|
| `column`, `row` | `children[]` | layout dọc / ngang |
| `text` | `text` | nội dung tĩnh |
| `button` | `label`, `action` | intent khi kích hoạt |
| `input` | `label`, `value`, `action` | field text + intent khi submit |

- Scene là một giá trị data trọn vẹn: serialize, hash, diff và snapshot-test được. Producer không biết renderer nào tồn tại.
- Mỗi kind có payload cố định; thêm kind hay đổi payload là thay đổi contract, phải version.
- `action` là data opaque, không phải callback: renderer gửi nguyên payload khi user kích hoạt; với `input` nó merge giá trị field vào template trước khi gửi.

## View function thuần

Là gì: scene là output của `view(state, viewer, now)` — một pure function.

- Input khai báo trước: state view đã commit (read-only), viewer identity và dữ liệu scoped theo viewer, và `now` do caller đưa vào.
- View function không wall clock, randomness, I/O hay state ẩn giữa các call; mọi thứ nó cần đến qua input — kể cả ephemeral input như presence nếu scope có.
- Cùng input cho cùng scene, byte-identical: điều kiện để replay và headless render đi cùng đường live.
- Nó emit toàn bộ scene mỗi call; không tính diff — diff là việc của renderer.

## Vòng đời một frame

Là gì: đường đi của một scene từ state tới pixels và intent quay về.

```mermaid
sequenceDiagram
    participant S as Session
    participant V as View function
    participant R as Renderer
    participant A as Authority
    S->>V: view(state, viewer, now)
    V-->>S: scene (data tree)
    S->>R: scene mới
    R->>R: diff với scene trước, patch tối thiểu
    R-->>S: action payload (user intent)
    S->>A: gửi intent lên
    A-->>S: committed changes → state view mới
    S->>V: view(...) cho scene tiếp theo
```

- View chạy lại mỗi khi input đổi: committed change đến, hoặc ephemeral input đổi.
- Scene không đổi thì diff ra rỗng: renderer không mutation gì.

## Renderer dumb

Là gì: renderer chỉ diễn giải tree thành element của platform; nó không biết app logic là gì.

- Renderer walk tree đệ quy; mỗi kind map sang element native theo theme của renderer. Mọi platform hiểu cùng tree → cùng một UI.
- Renderer không đọc state, không chạy app logic, không quyết định nội dung ngoài mapping kind→element và theme.
- Renderer sở hữu transient view state: text đang gõ chưa submit, caret, focus, scroll, selection. Scene không mang chúng.
- Node identity là đường dẫn vị trí trong cây (index path), không phải id producer đặt: subtree không đổi giữ nguyên element và view state cục bộ của nó.
- Scene mới không được xoá transient state đó: draft local thắng committed value cho tới khi submit.

## Diff scene

Là gì: hai scene liên tiếp diff cấu trúc cho update tối thiểu.

- Diff so kind và payload từng node theo vị trí; subtree giống hệt không bị đụng.
- Reorder hay chèn con làm subtree tại vị trí đó thành "mới": view state cục bộ của nó mất. Producer nên giữ cấu trúc ổn định giữa các frame.
- Chi phí update tỉ lệ phần tree đổi, không tỉ lệ toàn scene.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| Styling/theme per app | Scene chỉ nói cấu trúc + intent; theme thuộc renderer |
| Rich content (ảnh, media, canvas) | Vocabulary cố định; mở rộng = contract change có version |
| Stable identity khi reorder | Khoá = vị trí; reorder con mất view state cục bộ subtree đó |
| Continuous animation | Scene là snapshot per call; animation cần kênh ephemeral riêng |

## Nhược điểm

- View function trả full tree mỗi call: encode/decode cost tỉ lệ kích thước UI, không tỉ lệ thay đổi; diff giảm platform ops chứ không giảm payload.
- Vocabulary chung buộc mọi UI về một denominator; widget lạ phải chờ contract mở rộng.
- Không có escape hatch: UI không diễn tả được bằng tree tĩnh thì không render được.

## Các alternative đã cân nhắc

| Alternative | Lý do không chọn |
|---|---|
| Producer gọi trực tiếp UI toolkit | Mất portability; mỗi platform một bản app logic |
| Widget tree retained phía client | App logic rò vào client; hai nơi phải sửa khi đổi UI |
| HTML/string markup | Không typed, không diff sạch, không portable |
| Binary scene format | Mất debuggability; text encoding đủ ở quy mô này, có thể thêm sau |

## Ví dụ: dùng trong hệ thống này

- [`proto::Scene`/`Node`](../../crates/kits/proto/src/lib.rs): đúng 5 kind `column`, `row`, `text`, `button`, `input`; `Scene { root }`.
- [`ui-gpui`](../../crates/adapters/ui-gpui/src/lib.rs): `SceneView` interpreter trên GPUI; `input` read-only — MVP gap.
- [`web/ui-demo/index.html`](../../web/ui-demo/index.html): DOM interpreter với keyed diff theo index-path, MutationObserver làm ground truth; `_dirty` giữ text chưa submit.
- Guests `counter-ui`, `poll-ui` export `frame` stateless: `FrameRequest { user, now, trees }` → `Scene`.
- [`app-client::frame`](../../crates/kits/app-client/src/lib.rs): build request từ mirror rồi trả Scene; `shell` và mobile demo dùng chung session core.

## Câu hỏi chưa giải quyết

- Node set tối thiểu có đủ cho app thật không: khi nào cần mở rộng vocabulary (rich text, list động, style hint) mà không phá contract.
