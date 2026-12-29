use crate::{BridgedMemberHook, FuelInstrumentConfig, JsHookBridge, instrument_wasm_fuel};
use js_sys::{
    Function, Object, Reflect, Uint8Array,
    WebAssembly::{Instance, Memory, Module},
};
use std::{cell::RefCell, sync::Arc};
use wasm_bindgen::prelude::*;

/// Register Salsa ingredients once per instance. Otherwise the linker wraps
/// each raw parser callback in a call to every inventory constructor.
#[wasm_bindgen(start)]
pub fn initialize() {
    unsafe extern "C" {
        fn __wasm_call_ctors();
    }
    // SAFETY: wasm-bindgen invokes the start function once after instantiation,
    // before exporting any API that can create a database or call a parser.
    unsafe { __wasm_call_ctors() }
}

lignin_ffi::export_handles!(
    wasm_bindgen,
    wasm_bindgen,
    wasm_bindgen(constructor),
    [],
    JsValue,
    JsValue::from
);

use lignin_ffi::bind_views;
lignin_ffi::export_views!(bind_views [wasm_bindgen,wasm_bindgen,inline,inline,JsValue,JsValue::from]);

#[wasm_bindgen]
pub struct LanguageHost {
    session: crate::WasmHostSession,
    parsers: std::collections::BTreeMap<String, Arc<crate::parser::js::JsParser>>,
}
#[wasm_bindgen]
impl LanguageHost {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self {
            session: crate::WasmHostSession::new(),
            parsers: Default::default(),
        }
    }
    pub fn typeshed(&self, path: &str) -> Option<String> {
        self.session.typeshed_stubs.get(path).map(|s| s.to_string())
    }
    pub fn load_language_pack(&mut self, name: &str, bytes: &[u8]) -> Result<String, JsValue> {
        let metadata =
            crate::inspect_wasm_language_pack(bytes).map_err(|e| JsValue::from(e.to_string()))?;
        let language = metadata
            .sem_tables
            .as_ref()
            .map(|s| s.language_name.clone())
            .ok_or_else(|| JsValue::from("invalid semantic tables"))?;
        let parser = crate::parser::js::JsParser::new(bytes)?;
        self.session
            .language_packs
            .insert(name.to_owned(), metadata);
        self.parsers.insert(name.to_owned(), Arc::new(parser));
        Ok(language)
    }

    pub fn parse(&self, name: &str, source: &str) -> Result<Vec<u32>, JsValue> {
        let parser = self.parsers.get(name).ok_or("unknown language pack")?;
        let tree = parser.parse(source, None)?;
        Ok(lignin_ffi::parse_summary(&tree))
    }

    pub fn round_trip(&self, name: &str, source: &str) -> Result<String, JsValue> {
        let parser = self.parsers.get(name).ok_or("unknown language pack")?;
        Ok(parser.text(&parser.parse(source, None)?))
    }
}

#[wasm_bindgen]
pub fn instrument_plugin(bytes: &[u8], budget: u64) -> Result<Vec<u8>, JsValue> {
    instrument_wasm_fuel(
        bytes,
        FuelInstrumentConfig {
            fuel_budget: budget,
            ..Default::default()
        },
    )
    .map_err(|e| JsValue::from(e.to_string()))
}

struct PluginInstance {
    alloc: Function,
    memory: Memory,
    function: Function,
    fuel: JsValue,
    budget: u64,
}
thread_local! {
    static INSTANCES:RefCell<Vec<Option<PluginInstance>>>=const{RefCell::new(Vec::new())};
}

struct HostBridge(usize);

impl Drop for HostBridge {
    fn drop(&mut self) {
        INSTANCES.with(|instances| instances.borrow_mut()[self.0] = None);
    }
}

impl HostBridge {
    fn call(&self, input: &[u8]) -> Result<Option<Vec<u8>>, String> {
        fn pointer(value: JsValue) -> Result<i32, String> {
            let value = value.as_f64().ok_or("synchronous i32 result required")?;
            let result = value as i32;
            if f64::from(result) != value || result < -1 {
                return Err("invalid plugin pointer".into());
            }
            Ok(result)
        }
        let len = i32::try_from(input.len())
            .ok()
            .filter(|n| *n <= 16 * 1024 * 1024)
            .ok_or("plugin input exceeds memory limit")?;
        INSTANCES.with(|instances| {
            let instances = instances.borrow();
            let hook = instances
                .get(self.0)
                .and_then(Option::as_ref)
                .ok_or("missing plugin instance")?;
            Reflect::set(&hook.fuel, &"value".into(), &hook.budget.into())
                .map_err(|_| "invalid fuel global")?;
            let ptr = pointer(
                hook.alloc
                    .call1(&JsValue::UNDEFINED, &len.into())
                    .map_err(|_| "sandbox trap")?,
            )?;
            let start = u32::try_from(ptr).map_err(|_| "plugin allocation failed")?;
            let buffer = Uint8Array::new(&hook.memory.buffer());
            let end = start
                .checked_add(len as u32)
                .filter(|n| *n <= buffer.length())
                .ok_or("invalid input range")?;
            buffer.subarray(start, end).copy_from(input);
            let result = pointer(
                hook.function
                    .call2(&JsValue::UNDEFINED, &ptr.into(), &len.into())
                    .map_err(|_| "sandbox trap")?,
            )?;
            if result == -1 {
                return Ok(None);
            }
            // A guest may grow memory in either export, invalidating all earlier views.
            let buffer = Uint8Array::new(&hook.memory.buffer());
            let prefix = result as u32;
            let data = prefix
                .checked_add(4)
                .filter(|n| *n <= buffer.length())
                .ok_or("invalid response prefix")?;
            let mut size = [0; 4];
            buffer.subarray(prefix, data).copy_to(&mut size);
            let end = data
                .checked_add(u32::from_le_bytes(size))
                .filter(|n| *n <= buffer.length())
                .ok_or("invalid response range")?;
            Ok(Some(buffer.subarray(data, end).to_vec()))
        })
    }
}

impl JsHookBridge for HostBridge {
    fn invoke_member_hook(&self, _name: &str, input: &[u8]) -> Result<Option<Vec<u32>>, String> {
        self.call(input)?
            .map(|bytes| {
                if bytes.len() % 4 != 0 {
                    return Err("invalid declaration list".into());
                }
                Ok(bytes
                    .chunks_exact(4)
                    .map(|id| u32::from_le_bytes(id.try_into().unwrap()))
                    .collect())
            })
            .transpose()
    }
    fn invoke_type_hook(&self, _name: &str, term: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.call(term)
    }
}

#[wasm_bindgen]
impl Workspace {
    pub fn add_pack_file(
        &self,
        host: &LanguageHost,
        language: &str,
        path: &str,
        source: &str,
    ) -> Result<u32, JsValue> {
        let parser = host.parsers.get(language).ok_or("unknown language pack")?;
        let tables = host
            .session
            .language_packs
            .get(language)
            .and_then(|m| m.sem_tables.as_ref())
            .ok_or("missing semantic tables")?;
        self.inner
            .add_pack_file(parser.clone(), tables, &parser.schema, path, source)
            .map_err(JsValue::from)
    }

    pub fn install_member_plugin(
        &self,
        name: &str,
        bytes: &[u8],
        sha256: &str,
        budget: u64,
    ) -> Result<(), JsValue> {
        let bridge = load_plugin(bytes, sha256, budget, "resolve_member")?;
        self.inner
            .register_member_hook(
                Arc::new(BridgedMemberHook {
                    plugin_name: name.to_owned(),
                    bridge,
                }),
                crate::compute_tier_b_plugin_digest(&[
                    b"member",
                    name.as_bytes(),
                    bytes,
                    &budget.to_le_bytes(),
                ]),
            )
            .map_err(JsValue::from)
    }

    pub fn install_type_plugin(
        &self,
        name: &str,
        bytes: &[u8],
        sha256: &str,
        budget: u64,
    ) -> Result<(), JsValue> {
        let bridge = load_plugin(bytes, sha256, budget, "reduce_type")?;
        self.inner
            .register_type_hook(
                Arc::new(crate::BridgedTypeHook {
                    plugin_name: name.to_owned(),
                    bridge,
                }),
                crate::compute_tier_b_plugin_digest(&[
                    b"type",
                    name.as_bytes(),
                    bytes,
                    &budget.to_le_bytes(),
                ]),
            )
            .map_err(JsValue::from)
    }
}

fn load_plugin(
    bytes: &[u8],
    sha256: &str,
    budget: u64,
    export: &str,
) -> Result<HostBridge, JsValue> {
    crate::verify_plugin_sha256(bytes, sha256).map_err(|e| JsValue::from(e.to_string()))?;
    for payload in wasmparser::Parser::new(0).parse_all(bytes) {
        match payload.map_err(|e| JsValue::from(e.to_string()))? {
            wasmparser::Payload::MemorySection(memories) => {
                if memories.count() != 1 {
                    return Err("plugins must export a single memory".into());
                }
                for memory in memories {
                    let memory = memory.map_err(|e| JsValue::from(e.to_string()))?;
                    if memory.memory64
                        || memory.shared
                        || memory.maximum.is_none_or(|pages| pages > 256)
                    {
                        return Err("plugin memory must be bounded to 16 MiB".into());
                    }
                }
            }
            wasmparser::Payload::ImportSection(imports) if imports.count() != 0 => {
                return Err("plugin imports are disabled".into());
            }
            wasmparser::Payload::TableSection(tables) if tables.count() != 0 => {
                return Err("plugins cannot allocate tables".into());
            }
            _ => {}
        }
    }
    let instrumented = instrument_plugin(bytes, budget)?;
    let module = Module::new(&Uint8Array::from(instrumented.as_slice()))?;
    let instance = Instance::new(&module, &Object::new())?;
    let exports = instance.exports();
    let function = Reflect::get(&exports, &export.into())?.dyn_into::<Function>()?;
    let alloc = Reflect::get(&exports, &"alloc".into())?.dyn_into::<Function>()?;
    let memory = Reflect::get(&exports, &"memory".into())?.dyn_into::<Memory>()?;
    if alloc.length() != 1 || function.length() != 2 {
        return Err("expected alloc(len) and hook(ptr, len)".into());
    }
    let fuel = Reflect::get(&exports, &crate::fuel_instrument::FUEL_EXPORT.into())?;
    let bridge = INSTANCES.with(|instances| {
        let mut instances = instances.borrow_mut();
        let slot = instances
            .iter()
            .position(Option::is_none)
            .unwrap_or(instances.len());
        if slot == instances.len() {
            instances.push(None);
        }
        instances[slot] = Some(PluginInstance {
            alloc,
            memory,
            function,
            fuel,
            budget,
        });
        HostBridge(slot)
    });
    Ok(bridge)
}

/// Full builtin parse with the live byte length, body count, diagnostic count and root digest.
#[wasm_bindgen]
pub fn parse_summary(language: &str, source: &str) -> Result<Vec<u32>, JsValue> {
    use lignin_base::LanguageId;
    let lang = match language {
        "lig" => LanguageId(0),
        "python" => LanguageId(1),
        "go" => LanguageId(2),
        _ => return Err("unknown language".into()),
    };
    thread_local! {static FRONTENDS:lignin_ffi::WorkspaceHandle=lignin_ffi::WorkspaceHandle::default();}
    FRONTENDS.with(|ws| ws.parse_summary(lang, source).map_err(JsValue::from))
}
