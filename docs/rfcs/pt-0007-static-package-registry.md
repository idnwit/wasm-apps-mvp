# PT-0007: Static package registry — catalog tĩnh trên URL space, không registry service

| Field   | Value      |
|---------|------------|
| RFC     | PT-0007    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | static package registry: một catalog document tĩnh phục vụ package versioned qua static host, consumer tự discover và verify |

Abstract. Phân phối versioned package tới nhiều client và nhiều server mà không vận hành một registry service.
Pattern đặt mọi thứ trên một static host — CDN, object storage hay static site — serve toàn bộ URL space mà
[PT-0001](pt-0001-wasm-app-package.md) định nghĩa. Một catalog document `index.json` ở well-known path liệt kê
entry `{id, version, pkg_base}`; CI build package rồi generate catalog lúc deploy, catalog là một static artifact
tự nó. Consumer discovery theo một đường duy nhất: fetch index → chọn entry → fetch manifest + artifacts theo
`pkg_base` → verify sha256 theo manifest. Registry read-only, cacheable, không runtime logic, không per-role API;
index chỉ là hint — trust vẫn đến từ manifest và hash của [PT-0001].

## Luồng discovery

Là gì: đường đi từ "biết registry base" tới package đã verify sẵn sàng instantiate.

```mermaid
sequenceDiagram
    participant N as Consumer (server hoặc client)
    participant H as Static host
    N->>H: GET {registry-base}/{index-path}
    H-->>N: catalog {entries: [{id, version, pkg_base}]}
    N->>N: chọn entry theo policy của mình
    N->>H: GET {pkg_base}/manifest.json
    N->>H: GET {pkg_base}/{artifact}
    N->>N: sha256 verify theo manifest
    N->>N: instantiate
```

- Consumer chỉ cần biết registry base URL; mọi path còn lại đi qua index.
- Sau khi có `pkg_base`, load theo đúng [PT-0001](pt-0001-wasm-app-package.md): manifest → artifacts → hash → instantiate.
- Index là hint, không phải trust: entry sai chỉ làm fetch fail hoặc trỏ sang package khác; verify vẫn chạy y nguyên.
- Cùng một discovery path cho server-side và client-side consumer; registry không có per-role API.

## URL space

Là gì: cấu trúc thư mục mà static host serve; mọi request là GET một file tĩnh.

```
{registry-base}/
├── index.json                  # catalog document
└── apps/                       # prefix tuỳ convention của hệ thống
    ├── counter/
    │   ├── manifest.json       # entry point của package [PT-0001]
    │   ├── server.wasm
    │   └── ui/ui.wasm
    └── poll/
        └── ...
```

- `index.json` nằm ở well-known path của registry base; `{index-path}` và prefix `apps/` là convention, không phải contract.
- `pkg_base` của một entry là URL prefix mà `{pkg_base}/manifest.json` resolve được.
- Registry không có endpoint động: thêm, xoá hay đổi package đều là thay file trên host.

## Catalog document

Là gì: document tĩnh liệt kê mọi package consumer có thể chọn; metadata phụ tuỳ chọn, consumer chỉ cần `entries`.

| Field | Nghĩa |
|---|---|
| `entries` | list entry; consumer bỏ qua field lạ |
| entry `id` | package id |
| entry `version` | version khai báo trong manifest |
| entry `pkg_base` | URL prefix; `{pkg_base}/manifest.json` phải resolve |

## Addressing: latest-only vs versioned

Là gì: `pkg_base` trỏ vào bytes mutable hay immutable — quyết định rollback và tính nhất quán của một lần load.

| Variant | `pkg_base` | Đặc tính |
|---|---|---|
| Latest-only | `apps/<id>` | Deploy ghi đè; index một entry per id; đơn giản nhất |
| Versioned | `apps/<id>/<version>` | Mỗi version immutable; index entry per `(id, version)`; rollback = trỏ index về version cũ; tốn storage, cần GC |

- Latest-only là default của MVP; versioned là variant hợp lệ khi cần rollback, pin version hay chạy song song nhiều version.
- Versioned `pkg_base` immutable → consumer fetch trọn một version, không torn read; chỉ xoá version khi không index đã publish nào còn trỏ tới.
- Latest-only không làm verify thừa: torn read giữa hai deploy cho hash mismatch → consumer reject rồi retry.

## Sinh catalog và deploy

Là gì: catalog được tạo lúc build/deploy, không viết tay, không sửa lúc chạy.

- Builder scan output của mọi package vừa build, đọc `manifest.json` lấy `id`/`version`, tính `pkg_base`, emit catalog doc.
- Catalog là static artifact như mọi file khác: regenerate = deploy mới; một deploy là một snapshot nhất quán của index lẫn bytes.
- Deploy lên static host nên atomic ở mức file-set (object storage, Pages): consumer thấy index cũ hoặc mới, không thấy nửa vời.

## Consumer contract

Là gì: những gì consumer được và không được suy ra từ registry.

- Consumer tự quyết policy chọn entry: latest, pin version, allow-list `id`; catalog không ép.
- Cache index và package aggressively — cả hai immutable theo deploy (versioned) hay theo snapshot deploy (latest-only); invalidation = deploy mới.
- Muốn consumer thấy thay đổi ngay thì publish index mới; đổi `pkg_base` của một entry là cách rollback duy nhất.
- Registry không push: consumer poll index, hoặc nhận gợi ý app nào tồn tại từ kênh khác (handshake của session, config) rồi tra index.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| Ai được publish | Quyền push lên host/deploy pipeline thuộc về host, không phải pattern |
| Index bị poison | Index không signature: trỏ tới package xấu mà manifest + hash tự nhất quán thì verify vẫn pass — "package nào hợp lệ" tin vào deploy pipeline |
| Push/update notification | Không có; consumer poll hoặc được kênh khác gợi ý |
| Runtime query | Không có API động; mọi thứ là GET tĩnh |
| Version GC | Pattern không nói khi nào xoá version cũ an toàn |

## Nhược điểm

- Thêm/xoá package = build + regenerate index + deploy; quên regenerate thì index lệch packages trên host.
- Latest-only đánh đổi rollback và torn-read window lấy sự đơn giản; versioned đánh đổi storage + GC lấy immutability.
- Mọi consumer fetch index trước: thêm một hop và một điểm stale; muốn bỏ qua phải hard-code `pkg_base`.
- Client không tự tìm thấy registry: ai không được cấu hình registry base thì không discover được gì.

## Các alternative đã cân nhắc

| Alternative | Lý do không chọn |
|---|---|
| Registry service (REST/DB, OCI-style) | Thêm service phải vận hành, scale, auth; MVP chỉ cần đọc tĩnh |
| Signed index / transparency log | Cần key management; hash verify đã đủ integrity cho MVP |
| Content-addressed fetch (hash trong URL) | URL space phức tạp hơn; manifest đã pin bytes |
| Catalog nhúng trong handshake | Vẫn cần một nguồn catalog; tách registry ra để mọi consumer dùng chung một discovery |
| Quét directory listing | Directory listing không phải interface ổn định; index doc tường minh hơn |

## Ví dụ: dùng trong hệ thống này

- `crates/apps/pack` (`src/lib.rs`, `src/main.rs`) build `<app>-server`/`<app>-ui` ở `wasm32-unknown-unknown --release`,
  copy ra `dist/<app>/{server.wasm, ui/ui.wasm}`, gọi `describe` qua `WasmRuntime` rồi ghi `manifest.json` kèm
  sha256 từng file — output mà catalog scan.
- `crates/apps/web-demo` là ad-hoc registry mà pattern thay: `catalog()` scan `<packages-dir>` mỗi lần connect cho
  WS `hello` và `GET /apps`; `ServeDir` serve `dist/` tĩnh tại `/` nên `{base}/{app}/manifest.json` đã resolve đúng
  URL space — chỉ thiếu `index.json` làm catalog doc.
- Consumer path đã đúng shape: `crates/apps/room` `fetch_package`/`verify_hash` fetch
  `{PACKAGE_BASE}/{app}/...` rồi instantiate wasmi; `web/ui-demo/index.html` fetch manifest + `ui/ui.wasm` và sha256
  trong browser trước `load_ui` của `crates/kits/app-client` — chỉ cần đổi nguồn `pkg_base` từ `hello`/`/apps` sang index.
- CI `.github/workflows/ci.yml` job `e2e-room` đã `cargo run -p pack -- --app counter --out dist`; deploy target là
  GitHub Pages branch `gh-pages` — `dist/` + `index.json` ở site root, Pages chính là static host.

## Câu hỏi chưa giải quyết

- Versioned addressing cần GC policy: xoá `apps/<id>/<version>` khi nào mà không làm index đã cache của consumer
  trỏ vào hư không — retention bao lâu.
- Entry có nên khai `abi` hay ràng buộc client để consumer lọc trước khi fetch manifest không — hiện consumer tự
  check ABI sau khi fetch.
