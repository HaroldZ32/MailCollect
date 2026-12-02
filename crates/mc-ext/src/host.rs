use std::sync::Arc;
use std::time::{Duration, Instant};

use mc_shared::extensions::{Capability, MAX_CALL, Manifest};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::Semaphore;
use wasmtime::{
    Config, Engine, ExternType, Instance, Store, StoreLimits, StoreLimitsBuilder, UpdateDeadline,
};

use crate::{Error, validation};

const MEMORY_BYTES: usize = 16 * 1024 * 1024;
const EPOCH_TICK: Duration = Duration::from_millis(5);
const OUTPUT_SMALL: usize = 2 * 1024;

#[derive(Clone, Copy)]
pub struct Budget {
    fuel: u64,
    duration: Duration,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            fuel: 1_000_000,
            duration: Duration::from_millis(100),
        }
    }
}

#[derive(Clone)]
pub struct Host(Arc<Runtime>);

struct Runtime {
    engine: Engine,
    admission: Arc<Semaphore>,
    execution: Arc<Semaphore>,
}

#[derive(Clone)]
pub struct Module(wasmtime::Module);

struct Guest {
    limits: StoreLimits,
    deadline: Instant,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Input<'a, T> {
    abi_version: u8,
    hook_id: &'a str,
    value: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Success<T> {
    ok: bool,
    value: T,
}

impl Host {
    pub fn new() -> Result<Self, Error> {
        let mut config = Config::new();
        config
            .consume_fuel(true)
            .epoch_interruption(true)
            .max_wasm_stack(512 * 1024);
        let engine = Engine::new(&config).map_err(|_| Error::Execution)?;
        let runtime = Arc::new(Runtime {
            engine,
            admission: Arc::new(Semaphore::new(10)),
            execution: Arc::new(Semaphore::new(2)),
        });
        let counter = Arc::downgrade(&runtime);
        std::thread::Builder::new()
            .name("extensions-clock".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(EPOCH_TICK);
                    let Some(runtime) = counter.upgrade() else {
                        break;
                    };
                    runtime.engine.increment_epoch();
                }
            })
            .map_err(|_| Error::Execution)?;
        Ok(Self(runtime))
    }

    pub async fn compile(&self, bytes: Vec<u8>, manifest: Manifest) -> Result<Module, Error> {
        self.work(Instant::now() + Duration::from_secs(2), move |runtime| {
            validation::module(&bytes)?;
            let module = wasmtime::Module::new(&runtime.engine, &bytes)
                .map_err(|_| Error::InvalidPackage)?;
            if !matches!(module.get_export("memory"), Some(ExternType::Memory(_))) {
                return Err(Error::InvalidPackage);
            }
            validate_function(&module, "mc_alloc", 1, false)?;
            for capability in Capability::ALL {
                if manifest.permissions.contains(&capability) {
                    validate_function(&module, capability.export(), 2, true)?;
                } else if module.get_export(capability.export()).is_some() {
                    return Err(Error::InvalidPackage);
                }
            }
            Ok(Module(module))
        })
        .await
    }

    pub async fn invoke<I, O>(
        &self,
        module: Module,
        capability: Capability,
        hook_id: &str,
        input: I,
        limit: Instant,
    ) -> Result<O, Error>
    where
        I: Serialize,
        O: DeserializeOwned + Send + 'static,
    {
        self.invoke_with(module, capability, hook_id, input, limit, Budget::default())
            .await
    }

    async fn invoke_with<I, O>(
        &self,
        module: Module,
        capability: Capability,
        hook_id: &str,
        input: I,
        limit: Instant,
        budget: Budget,
    ) -> Result<O, Error>
    where
        I: Serialize,
        O: DeserializeOwned + Send + 'static,
    {
        let input = serde_json::to_vec(&Input {
            abi_version: 1,
            hook_id,
            value: input,
        })
        .map_err(|_| Error::InvalidInput)?;
        if input.len() > MAX_CALL {
            return Err(Error::InvalidInput);
        }
        self.work(limit, move |runtime| {
            let deadline = limit.min(Instant::now() + budget.duration);
            execute(runtime, &module, capability, &input, deadline, budget.fuel)
        })
        .await
    }

    async fn work<T, F>(&self, deadline: Instant, work: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&Runtime) -> Result<T, Error> + Send + 'static,
    {
        let admission = self
            .0
            .admission
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::Execution)?;
        let call =
            tokio::time::timeout_at(deadline.into(), self.0.execution.clone().acquire_owned())
                .await
                .map_err(|_| Error::Execution)?
                .map_err(|_| Error::Execution)?;
        let runtime = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let (_admission, _call) = (admission, call);
            if Instant::now() >= deadline {
                return Err(Error::Execution);
            }
            work(&runtime)
        })
        .await
        .map_err(|_| Error::Execution)?
    }
}

fn validate_function(
    module: &wasmtime::Module,
    export: &str,
    arity: usize,
    packed: bool,
) -> Result<(), Error> {
    use wasmtime::ValType;
    let Some(ExternType::Func(function)) = module.get_export(export) else {
        return Err(Error::InvalidPackage);
    };
    let params: Vec<_> = function.params().collect();
    let mut results = function.results();
    let result = results.next();
    if params.len() != arity
        || params.iter().any(|ty| !matches!(ty, ValType::I32))
        || !matches!(
            (packed, result),
            (false, Some(ValType::I32)) | (true, Some(ValType::I64))
        )
        || results.next().is_some()
    {
        return Err(Error::InvalidPackage);
    }
    Ok(())
}

fn execute<T: DeserializeOwned>(
    runtime: &Runtime,
    module: &Module,
    capability: Capability,
    input: &[u8],
    deadline: Instant,
    fuel: u64,
) -> Result<T, Error> {
    let limits = StoreLimitsBuilder::new()
        .memory_size(MEMORY_BYTES)
        .memories(1)
        .instances(1)
        .tables(1)
        .table_elements(65_536)
        .build();
    let mut store = Store::new(&runtime.engine, Guest { limits, deadline });
    store.limiter(|guest| &mut guest.limits);
    store.set_fuel(fuel).map_err(|_| Error::Execution)?;
    store.set_epoch_deadline(1);
    store.epoch_deadline_callback(|guest| {
        Ok(if Instant::now() >= guest.data().deadline {
            UpdateDeadline::Interrupt
        } else {
            UpdateDeadline::Continue(1)
        })
    });
    let instance = Instance::new(&mut store, &module.0, &[]).map_err(|_| Error::Execution)?;
    let memory = instance
        .get_memory(&mut store, "memory")
        .ok_or(Error::Execution)?;
    let allocate = instance
        .get_typed_func::<i32, i32>(&mut store, "mc_alloc")
        .map_err(|_| Error::Execution)?;
    let function = instance
        .get_typed_func::<(i32, i32), i64>(&mut store, capability.export())
        .map_err(|_| Error::Execution)?;
    let len = i32::try_from(input.len()).map_err(|_| Error::InvalidInput)?;
    let address = allocate
        .call(&mut store, len)
        .map_err(|_| Error::Execution)?;
    let offset = usize::try_from(address)
        .ok()
        .filter(|value| *value != 0)
        .ok_or(Error::Execution)?;
    memory
        .write(&mut store, offset, input)
        .map_err(|_| Error::Execution)?;
    let raw = function
        .call(&mut store, (address, len))
        .map_err(|_| Error::Execution)?
        .to_le_bytes();
    let size = usize::try_from(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
        .map_err(|_| Error::Execution)?;
    let start = usize::try_from(u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]))
        .map_err(|_| Error::Execution)?;
    let limit = if capability == Capability::Transform {
        MAX_CALL
    } else {
        OUTPUT_SMALL
    };
    if start == 0 || size == 0 || size > limit || Instant::now() >= deadline {
        return Err(Error::Execution);
    }
    let end = start.checked_add(size).ok_or(Error::Execution)?;
    let bytes = memory
        .data(&store)
        .get(start..end)
        .ok_or(Error::Execution)?;
    let result: Success<T> = serde_json::from_slice(bytes).map_err(|_| Error::Execution)?;
    if result.ok {
        Ok(result.value)
    } else {
        Err(Error::Execution)
    }
}

#[cfg(test)]
mod tests;
