# PT-0005: Wasm runtime port — một port hẹp để cùng guest bytes chạy trên runtime capability khác nhau

| Field   | Value      |
|---------|------------|
| RFC     | PT-0005    |
| Status  | Draft      |
| Authors | giangndm   |
| Created | 2026-12-12 |
| Updated | 2026-12-12 |
| Owns    | wasm runtime port: instantiate + call export qua linear memory, để guest chạy trên JIT, interpreter hay managed runtime |

Abstract. Cùng một guest wasm phải chạy được trên nhiều host runtime: JIT nhanh nhưng cần quyền compile
guest bytes, interpreter chậm nhưng chạy được nơi platform cấm compile, managed runtime của nền tảng thì
dùng sẵn engine có sẵn. Pattern: một port hẹp hai method — `instantiate` module bytes thành instance,
`call` một export theo tên với input/output qua linear memory — cộng `Limits` và error contract thống
nhất. Mỗi platform map port lên knob riêng của runtime; guest không biết mình đang chạy ở đâu. Export
`snapshot`/`restore` cho phép guest state sống sót qua restart, hibernate và đổi runtime. Pattern này
execute các guest theo ABI của [PT-0002](pt-0002-guest-abi.md) và là nền cho mọi host chạy guest.

## Port

Là gì: contract tối thiểu giữa host và guest — hai method, không hơn.

```mermaid
sequenceDiagram
    participant H as Host
    participant P as Runtime adapter
    participant G as Guest instance
    H->>P: instantiate(module bytes, limits)
    P-->>H: instance handle
    H->>P: call(export name, input bytes)
    P->>G: write input vào in_ptr, gọi export(input len)
    G-->>P: output length
    P-->>H: output bytes từ out_ptr
```

- Port expose đúng `instantiate` và `call`. Không lộ store, memory handle, typed func hay module handle.
- Guest export `memory`, `in_ptr()`, `out_ptr()` và các call target theo ABI; wire shape thuộc
  [PT-0002](pt-0002-guest-abi.md), port không định nghĩa lại.
- Call tuần tự per instance; instance sở hữu store/memory riêng nên host không cần thread-safe.
- Một runtime giữ nhiều instance; engine/module có thể share, store thì không.
- Export lookup được cache per instance sau lần gọi đầu; tên export là `&'static str`.

## Limits

Là gì: resource budget áp lúc instantiate, map sang knob riêng của từng runtime.

| Limit | Ý nghĩa | Map sang |
|---|---|---|
| `fuel` | Budget thực thi mỗi call, đơn vị native của runtime; `None` = platform default | fuel metering của runtime |
| `max_memory` | Trần linear memory bytes per instance | store memory cap |

- Budget là per-call: host re-arm trước mỗi `call`, một call dài không ăn vào call sau.
- Đơn vị fuel là runtime-native: cùng giá trị không đồng nghĩa cùng wall-clock trên hai runtime.
- Port không hứa wall-clock bound. Nơi cần time budget cứng, adapter expose thêm knob (epoch/timeout)
  thay vì giả định fuel quy đổi được.
- Vượt limit là lỗi `Limit`, phân biệt với trap thường.

## Error contract

Là gì: một error enum thống nhất để guest misbehaviour không bao giờ panic host.

| Variant | Khi nào |
|---|---|
| instantiate | module bytes không compile/instantiate được |
| missing export | export bắt buộc thiếu hoặc sai signature |
| memory | ghi input / đọc output qua linear memory fail |
| trap | guest trap trong một call |
| limit | guest vượt resource limit |
| bad length | export trả length ngoài vùng output đọc được |

- Adapter dịch lỗi native của runtime sang contract; `reason` giữ chuỗi gốc để debug.
- Mọi lỗi guest-side là error value trả về caller; host MUST NOT panic trên guest xấu.

## State migration: snapshot/restore

Là gì: cặp export để guest-private state sống sót qua instance restart và đổi runtime.

- Guest giữ draft state riêng, host giữ committed state — split đó thuộc [PT-0004](pt-0004-split-guest-model.md).
- Guest export `snapshot` (trả bytes opaque) và `restore` (nhận bytes đó).
- Host lưu snapshot verbatim sau mỗi commit, gọi `restore` trên instance mới; không parse nội dung.
- Nhờ đó state migrate qua: hibernate/wake, process restart, đổi adapter, đổi version runtime —
  miễn ABI guest ổn định. Snapshot format thuộc guest, host chỉ là carrier.

## Chọn adapter

Là gì: cùng guest bytes, ba capability profile của platform.

| Profile | Khi nào | Đánh đổi |
|---|---|---|
| JIT/native | platform cho compile guest bytes lúc runtime | nhanh nhất; cần quyền code-gen |
| Interpreter | platform cấm compile (policy, sandbox) | chậm hơn; cùng bytes, cùng port |
| Managed/JS bridge | platform có sẵn wasm engine (browser) | phụ thuộc engine của platform |

- Capability profile là quyết định deploy, không phải guest concern: guest compile một lần, chạy mọi nơi.
- Mỗi adapter implement trên mọi backend platform hỗ trợ, hoặc nói rõ backend nào bị bỏ qua.

## Ví dụ: dùng trong hệ thống này

- Port: `crates/kits/app-host` — `WasmRuntime::instantiate`, `WasmInstance::call`, `Limits`, `HostError`.
- Adapters: `crates/adapters/host-wasmtime` (desktop `shell`, `pack`, `web-demo` — JIT native) và
  `crates/adapters/host-wasmi` (RoomDO trên workerd — JIT bị cấm, interpreter thuần Rust chạy trong
  wasm của DO; cũng build được cho `wasm32-unknown-unknown` nên browser/test dùng được).
- `Limits::default()` đặt sẵn fuel budget per call và memory cap. Guest server export
  `describe`/`run`/`snapshot`/`restore`, UI guest export `describe`/`frame`.
- `room-core` gọi `snapshot` sau mỗi commit và `restore` khi guest mới wake — DO hibernate xong
  instance mới nhận lại state.

## Câu hỏi chưa giải quyết

- Epoch/wall-clock budget chưa có trong `Limits`; thêm khi có workload cần bound cứng.
- Adapter JS-bridge cho managed runtime của browser chưa viết — port đã đủ hẹp để thêm sau.
