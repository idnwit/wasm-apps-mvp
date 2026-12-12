//! `WasmHost` adapter on the wasmi interpreter.
//!
//! The room worker's runtime: workerd forbids compiling wasm bytes at
//! request time (the compat flag PRs are unmerged), but wasmi interprets the
//! same plain-MVP guest binaries in pure Rust — no V8 code generation, so it
//! runs inside the Durable Object's own wasm. Slower than native wasm, ample
//! for app-scale state machines; `Limits::fuel` maps onto wasmi fuel.
//!
//! Unlike `host-wasmtime` this crate builds for `wasm32-unknown-unknown`, so
//! it is also usable in browser shells and tests.

use app_host::{HostError, Limits, WasmInstance, WasmRuntime};
use std::collections::BTreeMap;
use wasmi::{
    Config, Engine, Linker, Module, ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder,
};

/// Wasmi-backed [`WasmRuntime`]. Holds only the `Engine`; every instance
/// gets its own `Store`.
pub struct Wasmi {
    engine: Engine,
}

impl Wasmi {
    /// Builds an interpreter runtime with fuel metering enabled.
    pub fn new() -> Result<Self, HostError> {
        let mut config = Config::default();
        config.consume_fuel(true);
        Ok(Self {
            engine: Engine::new(&config),
        })
    }
}

impl WasmRuntime for Wasmi {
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
                .map_err(|e| HostError::Instantiate(format!("fuel: {}", err_text(&e))))?;
        }
        let linker = Linker::new(&self.engine);
        let instance = linker
            .instantiate_and_start(&mut store, &module)
            .map_err(|e| HostError::Instantiate(format!("instantiate: {}", err_text(&e))))?;
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or(HostError::MissingExport("memory"))?;
        let in_ptr = ptr(&store, &instance, "in_ptr")?;
        let out_ptr = ptr(&store, &instance, "out_ptr")?;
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
    store: &Store<StoreLimits>,
    instance: &wasmi::Instance,
    name: &'static str,
) -> Result<wasmi::TypedFunc<(), i32>, HostError> {
    instance
        .get_typed_func::<(), i32>(&store, name)
        .map_err(|_| HostError::MissingExport(name))
}

fn err_text(e: &wasmi::Error) -> String {
    e.to_string()
}

struct Guest {
    store: Store<StoreLimits>,
    instance: wasmi::Instance,
    memory: wasmi::Memory,
    in_ptr: wasmi::TypedFunc<(), i32>,
    out_ptr: wasmi::TypedFunc<(), i32>,
    funcs: BTreeMap<&'static str, wasmi::TypedFunc<i32, i32>>,
    fuel: Option<u64>,
}

impl WasmInstance for Guest {
    fn call(&mut self, export: &'static str, input: &[u8]) -> Result<Vec<u8>, HostError> {
        if let Some(fuel) = self.fuel {
            self.store.set_fuel(fuel).map_err(|e| HostError::Limit {
                export,
                reason: format!("refuel: {}", err_text(&e)),
            })?;
        }
        let in_ptr = self
            .in_ptr
            .call(&mut self.store, ())
            .map_err(|e| trap(export, &e))? as usize;
        {
            let mem = self.memory.data_mut(&mut self.store);
            let end = in_ptr.saturating_add(input.len());
            if end > mem.len() {
                return Err(HostError::Memory(format!(
                    "input {end} bytes exceeds memory {}",
                    mem.len()
                )));
            }
            mem[in_ptr..end].copy_from_slice(input);
        }
        let func = match self.funcs.get(export) {
            Some(f) => *f,
            None => {
                let f = self
                    .instance
                    .get_typed_func::<i32, i32>(&self.store, export)
                    .map_err(|_| HostError::MissingExport(export))?;
                self.funcs.insert(export, f);
                f
            }
        };
        let n = func
            .call(&mut self.store, input.len() as i32)
            .map_err(|e| trap(export, &e))? as usize;
        let out_ptr = self
            .out_ptr
            .call(&mut self.store, ())
            .map_err(|e| trap(export, &e))? as usize;
        let end = out_ptr.saturating_add(n);
        let data = self.memory.data(&self.store);
        if end > data.len() {
            return Err(HostError::BadLength {
                export,
                len: n as u32,
            });
        }
        Ok(data[out_ptr..end].to_vec())
    }
}

fn trap(export: &'static str, e: &wasmi::Error) -> HostError {
    let reason = err_text(e);
    if reason.contains("fuel") || reason.contains("OutOfFuel") {
        HostError::Limit { export, reason }
    } else {
        HostError::Trap { export, reason }
    }
}
