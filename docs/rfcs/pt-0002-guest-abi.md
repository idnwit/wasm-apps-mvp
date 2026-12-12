# PT-0002: Guest ABI — host gọi wasm qua linear memory, exports `fn(u32)->u32`

| Field   | Value      |
|---------|------------|
| RFC     | PT-0002    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | guest ABI: request/response bytes qua linear memory tại export-provided pointer, call-target là export `fn(u32)->u32` |

Abstract. Host cần gọi code wasm như một function call có request/response, trên mọi runtime, không WASI không
imports. Guest là plain wasm module export `memory`, hai hàm `in_ptr`/`out_ptr` trả offset buffer, và một tập
export call-target chữ ký `fn(u32)->u32`: host ghi input bytes vào `in_ptr`, gọi export với input length, đọc
`out_len` bytes tại `out_ptr`. `describe` export trả contract của guest; `snapshot`/`restore` cho host migrate
draft state giữa các instance. ABI là toàn bộ interface nên cùng bytes chạy trên JIT, interpreter hay JS bridge.
Artifact nói ABI này được phân phối dưới dạng [PT-0001](pt-0001-wasm-app-package.md).

## Memory protocol

Là gì: cách request/response bytes đi qua linear memory của guest.

```
guest linear memory
┌──────────────────┬──────────────────┐
│ in buffer        │ out buffer       │
│ offset in_ptr()  │ offset out_ptr() │
│ cap: `IN_CAP`    │ cap: `OUT_CAP`   │
└──────────────────┴──────────────────┘

host: memory[in_ptr .. in_ptr+len] ← input
host: n = export(len)               // fn(u32) -> u32
host: output ← memory[out_ptr .. out_ptr+n]
```

- Mọi call-target là `fn(u32)->u32`: arg là input length, return là output length; payload không tự mang prefix.
- `in_ptr()`/`out_ptr()` trả offset ổn định; guest reserve capacity ngay lần gọi đầu nên host cache địa chỉ suốt
  đời instance.
- Buffer cap là `const` của guest SDK (`IN_CAP`, `OUT_CAP`); input clamp, output truncate — guest giữ response nhỏ.
- Export không cần input (`describe`, `snapshot`) host vẫn gọi theo cùng signature, với len 0.
- Host kiểm `out_ptr + n` nằm trong memory trước khi đọc; length guest nói dối là protocol error.
- Payload là bytes thuần; JSON là convention của app layer phía trên ABI.

## Exports

Là gì: catalogue export một guest phải có; hai profile theo loại guest.

| Export | Signature | Vai trò |
|---|---|---|
| `memory` | linear memory | kênh bytes duy nhất |
| `in_ptr`, `out_ptr` | `() -> u32` | offset hai buffer |
| `describe` | `(u32)->u32` | trả contract: id, abi, version, actions |
| `run` / `frame` | `(u32)->u32` | call-target chính (logic / view) |
| `snapshot`, `restore` | `(u32)->u32` | export / nạp lại draft state |

- Hai profile: logic guest (`describe`, `run`, `snapshot`, `restore`) giữ state; view guest (`describe`, `frame`)
  stateless.
- `describe` là self-description: host đọc contract mà không cần manifest.
- Snapshot/restore là cặp theo profile: view guest không có, host không gọi.
- ABI identifier (`name/rev`) xuất hiện trong `describe` output và manifest; đổi contract = bump version.

## Call sequence

Là gì: một call từ phía host.

```mermaid
sequenceDiagram
    participant H as Host
    participant G as Guest
    H->>G: in_ptr(), out_ptr() — một lần, cache
    loop mỗi request
        H->>G: ghi input bytes tại in_ptr
        H->>G: n = export(len)
        G-->>H: đọc n bytes tại out_ptr
    end
```

- Call tuần tự per instance; host serialize truy cập vì guest single-threaded.
- Guest xử lý xong mới trả; không có async, callback hay streaming trong MVP.
- Mỗi call độc lập về mặt ABI; state guest sống trong instance giữa các call.

## Guest implementation

Là gì: phía guest chỉ là handler `fn(&[u8])->Vec<u8>` cộng plumbing export.

- Guest viết một handler per export: đọc input từ buffer, trả bytes handler sinh ra.
- State giữ trong thread-local/static của guest; host không thấy, chỉ thấy bytes.
- Guest không có I/O, clock hay randomness — mọi input đến qua bytes; time do host truyền trong request.
- Sai input guest trả error payload trong output; trap là bug, host bắt thành typed error.

## State migration

Là gì: `snapshot`/`restore` cho host đổi instance mà draft state không mất.

- Sau mỗi call thành công host gọi `snapshot` và lưu blob opaque.
- Khi cần instance mới — restart, đổi runtime, hibernate — host instantiate rồi gọi `restore` với blob đó.
- Snapshot opaque với host: chỉ guest hiểu format; host lưu và echo nguyên văn.
- View guest stateless bỏ qua cặp này; mỗi call của nó là pure function của input.

## Limits và failure

- Host áp resource limits lúc instantiate: fuel per call và trần linear memory; guest vượt → limit error, host
  không panic.
- Trap, missing export hay sai signature → typed host error; mọi lỗi guest-side đều thành error value.
- Host không bao giờ tin length guest trả mà không kiểm nó nằm trong memory.

## Test

- Pointer ổn định qua nhiều call; input/output round-trip đúng bytes; clamp/truncate ở cap.
- `snapshot` → `restore` trên instance mới tái tạo draft; view guest không cần cặp export này.
- Guest trap hay trả length ngoài memory thành host error, không panic.

## Giới hạn

| Không giải quyết | Ghi chú |
|---|---|
| Streaming hay payload rất lớn | Một buffer in, một buffer out; payload lớn chunk ở app layer |
| Concurrent calls per instance | Calls tuần tự; song song hoá là việc host nhân instance |
| Guest tự gọi host | Không có imports — guest không chủ động gọi ra |

## Nhược điểm

- Copy qua linear memory hai chiều tốn một memcpy mỗi chiều; payload lớn chậm.
- Signature `fn(u32)->u32` không mang type — lỗi protocol chỉ lộ khi decode payload.
- JSON-per-call có chi phí encode/decode; ABI không quan tâm nhưng app layer chịu.

## Các alternative đã cân nhắc

| Alternative | Lý do không chọn |
|---|---|
| WASI | Expose filesystem/env/clock — phá "bytes in, bytes out" và portability |
| Host-defined imports | Mỗi runtime một interface; bytes mất tính portable |
| Component Model / WIT | Canonical ABI nặng; MVP cần surface nhỏ review được |
| Multi-value hay typed params | Một signature duy nhất đủ cho request/response |

## Ví dụ: dùng trong hệ thống này

- `crates/kits/app-abi` cung cấp helper buffer và macro `server_exports!`/`ui_exports!` sinh exports;
  `IN_CAP`, `OUT_CAP` là const của guest SDK.
- `crates/kits/app-host` định nghĩa port `WasmRuntime`/`WasmInstance::call(export, &[u8])`; adapter wasmtime/wasmi
  ghi input tại `in_ptr`, gọi `TypedFunc<u32,u32>`, đọc `out_ptr`.
- Guests `counter-*`/`poll-*` viết handler `fn(&[u8])->Vec<u8>`; `describe` trả `{id, abi, version, actions}`.
- `room-core` gọi `snapshot` sau mỗi dispatch thành công và `restore` khi guest mới wake; UI guest chỉ có `frame`.
