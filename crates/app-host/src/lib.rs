//! The `WasmHost` port: the runtime contract every wasm app host implements.
//!
//! A host instantiates plain MVP wasm modules (no imports) that speak the
//! `wasm-app-abi` linear-memory JSON protocol and calls their exports by
//! name. The port is deliberately tiny — `instantiate` plus one `call` — so
//! the same guest binary runs unchanged on wasmtime (native shells, `pack`),
//! wasmi (the Cloudflare Durable Object, where workerd forbids runtime wasm
//! compilation) and a `WebAssembly` JS bridge (browser, workerd once the
//! compat flag lands).
//!
//! # Contract
//!
//! - Guests export `memory`, `in_ptr() -> u32`, `out_ptr() -> u32` and call
//!   targets `describe`/`run`/`snapshot`/`restore` (server) or
//!   `describe`/`frame` (UI), all `fn(u32) -> u32`.
//! - [`WasmInstance::call`] writes `input` at `in_ptr`, invokes
//!   `export(input.len())` and returns the `out_ptr..+len` bytes. Empty input
//!   calls `export(0)`.
//! - A trap or missing export is [`HostError`]; hosts map their runtime's
//!   errors into it and must not panic on guest misbehaviour.
//!
//! # Usage
//!
//! ```ignore
//! use app_host::{WasmRuntime, Limits};
//!
//! let mut rt = host_wasmtime::Wasmtime::new(Limits::default())?;
//! let mut guest = rt.instantiate(&wasm_bytes, &Limits::default())?;
//! let out = guest.call("describe", &[])?;
//! ```

use thiserror::Error;

/// Resource limits applied at instantiation. Adapters map these onto their
/// runtime's own knobs (wasmtime fuel + `StoreLimits`, wasmi fuel, the
/// platform's CPU/memory budget on workerd).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Optional execution budget per call, in runtime-native fuel units.
    /// `None` means "no explicit budget" (the platform default applies).
    pub fuel: Option<u64>,
    /// Maximum linear memory in bytes the instance may commit.
    pub max_memory: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: Some(50_000_000),
            max_memory: 64 << 20,
        }
    }
}

/// Everything a host can fail with, in port terms.
#[derive(Debug, Error)]
pub enum HostError {
    /// The module bytes could not be compiled or instantiated.
    #[error("instantiate failed: {0}")]
    Instantiate(String),
    /// A required export is missing or has the wrong signature.
    #[error("missing or invalid export `{0}`")]
    MissingExport(&'static str),
    /// Writing input or reading output through linear memory failed.
    #[error("memory access failed: {0}")]
    Memory(String),
    /// The guest trapped during a call.
    #[error("guest trapped in `{export}`: {reason}")]
    Trap {
        /// Export that was running.
        export: &'static str,
        /// Runtime-reported reason.
        reason: String,
    },
    /// The guest exceeded its resource limits.
    #[error("guest exceeded limits in `{export}`: {reason}")]
    Limit {
        /// Export that was running.
        export: &'static str,
        /// What ran out.
        reason: String,
    },
    /// The export returned a length outside the readable output range.
    #[error("export `{export}` returned implausible length {len}")]
    BadLength {
        /// Export that was running.
        export: &'static str,
        /// Length the guest claimed.
        len: u32,
    },
}

/// One live guest instance. Calls are sequential; hosts need not be
/// thread-safe because a room serializes access per app instance.
pub trait WasmInstance {
    /// Runs `export` with `input` as the request and returns the response
    /// bytes. See the crate docs for the memory protocol.
    fn call(&mut self, export: &'static str, input: &[u8]) -> Result<Vec<u8>, HostError>;
}

/// Instantiates guest modules. One runtime may hold many instances; each
/// [`WasmInstance`] owns its own store/memory.
pub trait WasmRuntime {
    /// Compiles `wasm` and returns a fresh instance.
    fn instantiate(
        &mut self,
        wasm: &[u8],
        limits: &Limits,
    ) -> Result<Box<dyn WasmInstance>, HostError>;
}
