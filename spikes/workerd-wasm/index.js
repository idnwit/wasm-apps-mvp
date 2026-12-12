// Spike: can workerd compile+instantiate wasm bytes at request time under
// `webassembly_dynamic_compilation`? Fetches server.wasm from a static URL (the
// "app store"), instantiates it (plain MVP wasm, no imports), calls describe+run.

const WASM_URL = "http://localhost:8123/server.wasm";

const enc = new TextEncoder();
const dec = new TextDecoder();

function call0(ex, name) {
  const n = ex[name]();
  const mem = new Uint8Array(ex.memory.buffer);
  return JSON.parse(dec.decode(mem.slice(ex.out_ptr(), ex.out_ptr() + n)));
}

function call1(ex, name, obj) {
  const data = enc.encode(JSON.stringify(obj));
  const mem = new Uint8Array(ex.memory.buffer);
  mem.set(data, ex.in_ptr());
  const n = ex[name](data.length);
  return JSON.parse(dec.decode(new Uint8Array(ex.memory.buffer).slice(ex.out_ptr(), ex.out_ptr() + n)));
}

export default {
  async fetch() {
    const res = await fetch(WASM_URL);
    if (!res.ok) return new Response(`fetch wasm: ${res.status}`, { status: 502 });
    const bytes = await res.arrayBuffer();
    const { instance } = await WebAssembly.instantiate(bytes, {});
    const ex = instance.exports;
    const describe = call0(ex, "describe");
    const run = call1(ex, "run", {
      ctx: { actor: "user", id: "ann@x", role: "user", now: 1000 },
      action: { increment: null },
    });
    return Response.json({ describe, run });
  },
};
