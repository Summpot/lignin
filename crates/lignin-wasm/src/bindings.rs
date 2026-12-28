use crate::{BridgedMemberHook, FuelInstrumentConfig, JsHookBridge, instrument_wasm_fuel};
use js_sys::{
    Function, Object, Reflect, Uint8Array,
    WebAssembly::{Instance, Module},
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
        let tree = parser.parse(source)?;
        Ok(lignin_ffi::parse_summary(&tree))
    }

    pub fn round_trip(&self, name: &str, source: &str) -> Result<String, JsValue> {
        let parser = self.parsers.get(name).ok_or("unknown language pack")?;
        Ok(parser.text(&parser.parse(source)?))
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
    fn call(&self, digest: &[u8], member: Option<&str>) -> Result<Option<u32>, String> {
        let input: [u8; 4] = digest
            .get(..4)
            .ok_or("short type digest")?
            .try_into()
            .unwrap();
        INSTANCES.with(|instances| {
            let instances = instances.borrow();
            let hook = instances
                .get(self.0)
                .and_then(Option::as_ref)
                .ok_or("missing plugin instance")?;
            let arg = i32::from_le_bytes(input);
            Reflect::set(&hook.fuel, &"value".into(), &hook.budget.into())
                .map_err(|_| "invalid fuel global")?;
            let value = match member {
                Some(name) => hook.function.call2(
                    &JsValue::UNDEFINED,
                    &arg.into(),
                    &(name.len() as i32).into(),
                ),
                None => hook.function.call1(&JsValue::UNDEFINED, &arg.into()),
            }
            .map_err(|_| "sandbox trap")?;
            let value = value.as_f64().ok_or("synchronous i32 result required")?;
            let id = value as i32;
            if f64::from(id) != value {
                return Err("invalid declaration ID".into());
            }
            Ok((id >= 0).then_some(id as u32))
        })
    }
}

impl JsHookBridge for HostBridge {
    fn invoke_member_hook(
        &self,
        _name: &str,
        digest: &[u8; 16],
        member: &str,
    ) -> Result<Option<Vec<u32>>, String> {
        Ok(self.call(digest, Some(member))?.map(|id| vec![id]))
    }
    fn invoke_type_hook(&self, _name: &str, term: &[u8]) -> Result<Option<Vec<u8>>, String> {
        Ok(self.call(term, None)?.map(|id| id.to_le_bytes().to_vec()))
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
            .register_member_hook(Arc::new(BridgedMemberHook {
                plugin_name: name.to_owned(),
                bridge,
            }))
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
            .register_type_hook(Arc::new(crate::BridgedTypeHook {
                plugin_name: name.to_owned(),
                bridge,
            }))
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
                for memory in memories {
                    let memory = memory.map_err(|e| JsValue::from(e.to_string()))?;
                    if memory.memory64 || memory.maximum.is_none_or(|pages| pages > 256) {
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
