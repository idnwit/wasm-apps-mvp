# PT-0001: Wasm app package — distribution unit verify bằng manifest

| Field   | Value      |
|---------|------------|
| RFC     | PT-0001    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | wasm app package: một URL space gồm manifest + artifact wasm, hash-verify trước instantiate |

Abstract. Host cần chạy app do bên thứ ba build, phân phối qua URL và thực thi trên nhiều runtime khác nhau.
Package gom mọi artifact của app vào một URL space kèm manifest khai báo sha256 từng file; loader fetch theo URL,
verify hash trước khi instantiate, nên bytes chạy đúng những gì manifest pin. Constraint module không import —
ABI nằm hoàn toàn ở exports — làm cùng binary chạy trên mọi runtime tuân thủ: JIT, interpreter hay JS bridge.
Pattern tách distribution khỏi execution: manifest là trust anchor, runtime là chi tiết thay thế được; catalog và
discovery là lớp optional phía trên, không phải một phần của format.

## Package layout

Là gì: package là một URL space — directory serve qua HTTP hoặc filesystem — chứa manifest và các artifact wasm.

```
<pkg-base>/<package-id>/
├── manifest.json      # identity + sha256 của mọi file
├── <artifact-a>.wasm  # role do convention đặt tên
└── <artifact-b>.wasm  # optional
```

- Package id trùng tên directory; `{base}/{id}/manifest.json` là điểm vào duy nhất của package.
- Mọi file ship đều có entry trong `manifest.files`; file ngoài manifest không thuộc package.
- Một app có thể nhiều artifact theo role — ví dụ một module giữ state, một module thuần render; role là
  convention của hệ thống, package chỉ là container.

## Manifest

Là gì: document JSON duy nhất pin identity, version, ABI và hash của từng file.

| Field | Nghĩa |
|---|---|
| `id` | package identity; trùng directory name |
| `version` | version app report qua self-description của artifact |
| `abi` | ABI identifier của artifact chính (`name/rev`, versioned) |
| `files` | map `path -> sha256 hex` cho mọi file |

- Loader fetch manifest đầu tiên; nó là trust anchor của toàn bộ load.
- `files` dùng path relative phân tách `/`; hash là sha256 của raw bytes, recompute lúc load.
- `abi` là string versioned; loader reject package khai báo ABI nó không hỗ trợ.
- Manifest tự nó không nằm trong `files`; builder điền `files` sau khi artifact cuối cùng được ghi.

## Load và verify

Là gì: đường đi của một artifact từ URL tới instance.

```mermaid
sequenceDiagram
    participant L as Loader
    participant P as Package host
    participant R as Runtime
    L->>P: GET {base}/{id}/manifest.json
    L->>P: GET {base}/{id}/{artifact}
    L->>L: sha256(bytes) == files[path]?
    alt khớp
        L->>R: instantiate(bytes)
    else mismatch hoặc thiếu entry
        L-->>L: reject, không instantiate
    end
```

- Verify xảy ra trước instantiate, không bao giờ sau.
- Hash mismatch hay path thiếu trong `files` reject artifact đó; loader quyết reject cả package.
- Cùng bytes chạy trên mọi runtime tuân thủ vì module không import — constraint thuộc guest ABI; package chỉ cần
  giữ artifact ở dạng plain wasm.
- Loader được cache instance theo package id; persist hay không là việc của host, không của package.

## Catalog và discovery

Là gì: cách client tìm package có sẵn; optional, không thuộc format.

- Catalog là list `{id, url}` do host serve; một số hệ thống nhét nó vào handshake message thay vì endpoint riêng.
- Discovery có thể là quét directory (mọi subdir có `manifest.json`) hoặc listing tĩnh; cả hai đều hợp lệ.
- Client không tự suy ra URL của artifact: mọi path đều đi qua manifest.

## Test

- Hash mismatch và path thiếu trong `files` đều reject trước instantiate; ABI lạ bị reject ở build/load.
- Cùng package load được trên hai runtime khác nhau cho cùng kết quả `describe`.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| AuthN/authZ của package host | Package giả định transport tin cậy hoặc có lớp auth riêng |
| Update và rollback | `version` chỉ là số; chọn bản nào là việc catalog/host |
| Chia sẻ file giữa các package | Mỗi package self-contained; dedup là tối ưu sau |

## Nhược điểm

- sha256 pin bytes, không pin semantics: hai build khác nhau vẫn là hai package khác nhau.
- Manifest phải được tin: trên transport đáng tin hash chỉ chống corruption; chống manifest độc hại cần signature.

## Các alternative đã cân nhắc

| Alternative | Lý do không chọn |
|---|---|
| Signed manifest (key pair) | Thêm key management; MVP chỉ cần integrity |
| Content-addressed store (hash trong URL) | URL space phức tạp hơn; manifest đã pin bytes |
| WASM có host imports | Phá portability — bytes không chạy trên mọi runtime |
| Không verify | Bytes thay đổi âm thầm giữa build và chạy |

## Ví dụ: dùng trong hệ thống này

- `crates/apps/pack` build cặp guest `<app>-server`/`<app>-ui` ở `wasm32-unknown-unknown --release`, copy ra
  `dist/<app>/{server.wasm,ui/ui.wasm}`, gọi `describe` qua `WasmRuntime` rồi ghi `manifest.json`.
- `crates/apps/web-demo` serve `dist/` tĩnh tại `/` nên `{base}/{app}/manifest.json` resolve; `GET /apps` trả
  catalog `{apps:[{id,pkg}]}`.
- `crates/apps/room` fetch manifest + artifact theo URL, verify sha256 trước khi instantiate trên wasmi; `shell`,
  `mobile/*-demo` và `web/ui-demo` làm cùng việc phía client trên wasmtime/wasmi/JS.
