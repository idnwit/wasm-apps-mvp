//! `WasmHost` adapter on the wasmtime runtime.
//!
//! Native-only: wasmtime does not run on `wasm32-unknown-unknown`, so this
//! crate is empty there (its dependency is target-gated). Used by `pack`
//! (describe at pack time) and the desktop `shell` (UI guests); the room
//! worker uses `host-wasmi` instead because workerd forbids runtime wasm
//! compilation.
//!
//! Each instance owns a `Store` with fuel metering and `StoreLimits` on
//! linear memory; every `call` re-arms the fuel budget.

#![cfg(not(target_arch = "wasm32"))]

use app_host::{HostError, Limits, WasmInstance, WasmRuntime};
use std::collections::BTreeMap;
use wasmtime::{
    Config, Engine, Instance, Memory, Module, ResourceLimiter, Store, StoreLimits,
    StoreLimitsBuilder, TypedFunc,
};

/// Wasmtime-backed [`WasmRuntime`]. Holds only the `Engine`; every instance
/// gets its own `Store`.
pub struct Wasmtime {
    engine: Engine,
}

impl Wasmtime {
    /// Builds a runtime with fuel metering enabled.
    pub fn new() -> Result<Self, HostError> {
        let mut config = Config::new();
        config.consume_fuel(true);
        Engine::new(&config)
            .map(|engine| Self { engine })
            .map_err(|e| HostError::Instantiate(format!("engine: {e}")))
    }
}

impl WasmRuntime for Wasmtime {
    fn instantiate(
        &mut self,
        wasm: &[u8],
        limits: &Limits,
    ) -> Result<Box<dyn WasmInstance>, HostError> {
        let module = Module::new(&self.engine, wasm)
            .map_err(|e| HostError::Instantiate(format!("compile: {e}")))?;
        let store_limits = StoreLimitsBuilder::new()
            .memory_size(limits.max_memory)
            .build();
        let mut store = Store::new(&self.engine, store_limits);
        store.limiter(|s| -> &mut dyn ResourceLimiter { s });
        if let Some(fuel) = limits.fuel {
            store
                .set_fuel(fuel)
                .map_err(|e| HostError::Instantiate(format!("fuel: {e}")))?;
        }
        let instance = Instance::new(&mut store, &module, &[])
            .map_err(|e| HostError::Instantiate(format!("instantiate: {e}")))?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or(HostError::MissingExport("memory"))?;
        let in_ptr = ptr(&mut store, &instance, "in_ptr")?;
        let out_ptr = ptr(&mut store, &instance, "out_ptr")?;
        Ok(Box::new(Guest {
            store,
            instance,
            memory,
            in_ptr,
            out_ptr,
            funcs: BTreeMap::new(),
            fuel: limits.fuel,
        }))
    }
}

fn ptr(
    store: &mut Store<StoreLimits>,
    instance: &Instance,
    name: &'static str,
) -> Result<TypedFunc<(), u32>, HostError> {
    instance
        .get_typed_func::<(), u32>(&mut *store, name)
        .map_err(|_| HostError::MissingExport(name))
}

struct Guest {
    store: Store<StoreLimits>,
    instance: Instance,
    memory: Memory,
    in_ptr: TypedFunc<(), u32>,
    out_ptr: TypedFunc<(), u32>,
    funcs: BTreeMap<&'static str, TypedFunc<u32, u32>>,
    fuel: Option<u64>,
}

impl WasmInstance for Guest {
    fn call(&mut self, export: &'static str, input: &[u8]) -> Result<Vec<u8>, HostError> {
        if let Some(fuel) = self.fuel {
            self.store.set_fuel(fuel).map_err(|e| HostError::Limit {
                export,
                reason: format!("refuel: {e}"),
            })?;
        }
        let in_ptr = self
            .in_ptr
            .call(&mut self.store, ())
            .map_err(|e| trap(export, &e))? as usize;
        self.memory
            .write(&mut self.store, in_ptr, input)
            .map_err(|e| HostError::Memory(format!("write input: {e}")))?;
        let func = match self.funcs.get(export) {
            Some(f) => f.clone(),
            None => {
                let f = self
                    .instance
                    .get_typed_func::<u32, u32>(&mut self.store, export)
                    .map_err(|_| HostError::MissingExport(export))?;
                self.funcs.insert(export, f.clone());
                f
            }
        };
        let n = func
            .call(&mut self.store, input.len() as u32)
            .map_err(|e| trap(export, &e))?;
        let out_ptr = self
            .out_ptr
            .call(&mut self.store, ())
            .map_err(|e| trap(export, &e))? as usize;
        let len = n as usize;
        let end = out_ptr.saturating_add(len);
        if end > self.memory.data_size(&self.store) {
            return Err(HostError::BadLength { export, len: n });
        }
        let mut buf = vec![0u8; len];
        self.memory
            .read(&mut self.store, out_ptr, &mut buf)
            .map_err(|e| HostError::Memory(format!("read output: {e}")))?;
        Ok(buf)
    }
}

fn trap(export: &'static str, e: &wasmtime::Error) -> HostError {
    let reason = e.to_string();
    if reason.contains("fuel") {
        HostError::Limit { export, reason }
    } else {
        HostError::Trap { export, reason }
    }
}
