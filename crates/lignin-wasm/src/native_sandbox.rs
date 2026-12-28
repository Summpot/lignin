//! Native Wasmtime sandbox for Tier B hooks. It limits memory growth, meters fuel and uses epoch
//! interruption for cancellation.

use crate::bridge::{decode_term, encode_term};
use lignin_sem::HookControl;
use std::sync::Arc;

use lignin_base::{DeclId, Diagnostic, DiagnosticCode, TextRange, TextSize};
use lignin_sem::{
    HookResolution, LocalSemanticView, MacroExpansionHook, MacroExpansionOutput,
    MemberResolutionHook, PreprocessSourceHook, PreprocessedSource, TypeReductionHook, TypeTerm,
};
use wasmtime::component::{Component, Linker as ComponentLinker};
use wasmtime::{Config, Engine, Linker, Module, ResourceLimiter, Store};

mod projects {
    wasmtime::component::bindgen!({path:"wit",world:"project-discovery"});
}
mod members {
    wasmtime::component::bindgen!({path:"wit",world:"member-resolution"});
}
mod reductions {
    wasmtime::component::bindgen!({path:"wit",world:"type-reduction"});
}
mod preprocess {
    wasmtime::component::bindgen!({path:"wit",world:"preprocess-source"});
}
mod macros {
    wasmtime::component::bindgen!({path:"wit",world:"macro-expansion"});
}

#[derive(Clone, Copy, Debug)]
pub struct SandboxConfig {
    pub fuel_budget: u64,
    pub max_memory_bytes: usize,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            fuel_budget: 100_000,
            max_memory_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Caps linear memory and table growth to protect the host from excessive allocations.
struct SandboxLimiter {
    max_memory_bytes: usize,
}

impl ResourceLimiter for SandboxLimiter {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= self.max_memory_bytes)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= 10_000)
    }
}

struct SandboxStoreData {
    limiter: SandboxLimiter,
    registration: Option<Arc<dyn Fn() + Send + Sync>>,
}

/// Wasmtime sandbox without WASI, filesystem, network or clock access.
pub struct WasmtimeSandbox {
    engine: Engine,
    cfg: SandboxConfig,
}

impl WasmtimeSandbox {
    pub fn new(cfg: SandboxConfig) -> Result<Self, wasmtime::Error> {
        let mut wc = Config::new();
        wc.consume_fuel(true);
        wc.epoch_interruption(true);
        let engine = Engine::new(&wc)?;
        Ok(Self { engine, cfg })
    }

    pub fn load_project_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<WasmtimeProjectHook, wasmtime::Error> {
        Ok(WasmtimeProjectHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module: Component::new(&self.engine, wasm_bytes)?,
            cfg: self.cfg,
        })
    }

    pub fn load_member_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<WasmtimeMemberHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimeMemberHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
        })
    }

    pub fn load_type_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<WasmtimeTypeHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimeTypeHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
        })
    }

    pub fn load_macro_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<WasmtimeMacroHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimeMacroHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
        })
    }

    pub fn load_preprocess_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<WasmtimePreprocessHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimePreprocessHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
        })
    }
}

fn new_sandbox_store(
    engine: &Engine,
    cfg: SandboxConfig,
    control: &HookControl,
) -> Result<Store<SandboxStoreData>, wasmtime::Error> {
    let mut store = Store::new(
        engine,
        SandboxStoreData {
            registration: None,
            limiter: SandboxLimiter {
                max_memory_bytes: cfg.max_memory_bytes,
            },
        },
    );
    store.limiter(|d| &mut d.limiter);
    store.set_fuel(cfg.fuel_budget)?;
    store.set_epoch_deadline(1);
    let interrupt = engine.clone();
    store.data_mut().registration = Some(control.on_interrupt(move || interrupt.increment_epoch()));
    if control.is_cancelled() {
        return Err(wasmtime::Error::msg("cancelled"));
    }
    let signal = control.clone();
    store.epoch_deadline_callback(move |_| {
        // An epoch belongs to the engine, but cancellation belongs to just one database handle.
        Ok(if signal.is_cancelled() {
            wasmtime::UpdateDeadline::Interrupt
        } else {
            wasmtime::UpdateDeadline::Continue(1)
        })
    });
    Ok(store)
}

pub struct WasmtimeProjectHook {
    plugin_name: String,
    engine: Engine,
    module: Component,
    cfg: SandboxConfig,
}

pub type ProjectOutput = (Vec<(String, String)>, Vec<(String, String, String)>);
impl WasmtimeProjectHook {
    pub fn discover_project(
        &self,
        root: &str,
        config: &str,
        paths: &[String],
        manifests: &[(String, String)],
    ) -> Result<ProjectOutput, String> {
        let fault = |e: wasmtime::Error| format!("PLUGIN_FAULT[{}]: {e}", self.plugin_name);
        let mut store =
            new_sandbox_store(&self.engine, self.cfg, &HookControl::default()).map_err(fault)?;
        let linker = ComponentLinker::new(&self.engine);
        let bindings = projects::ProjectDiscovery::instantiate(&mut store, &self.module, &linker)
            .map_err(fault)?;
        bindings
            .call_discover_project(&mut store, root, config, paths, manifests)
            .map_err(fault)
    }
}

pub struct WasmtimeMemberHook {
    pub plugin_name: String,
    engine: Engine,
    module: Component,
    cfg: SandboxConfig,
}

impl MemberResolutionHook for WasmtimeMemberHook {
    fn resolve_member(
        &self,
        view: &LocalSemanticView<'_>,
        recv_type: &TypeTerm,
        arg_types: &[TypeTerm],
        member_name: &str,
    ) -> HookResolution {
        let mut store = match new_sandbox_store(&self.engine, self.cfg, view.control) {
            Ok(s) => s,
            Err(e) => return plugin_fault(&self.plugin_name, format!("store setup failed: {e}")),
        };

        let linker = ComponentLinker::new(&self.engine);
        let bindings =
            match members::MemberResolution::instantiate(&mut store, &self.module, &linker) {
                Ok(bindings) => bindings,
                Err(e) => return plugin_fault(&self.plugin_name, format!("instantiate trap: {e}")),
            };
        let declarations = crate::bridge::declarations(view.graph);
        let arguments = arg_types.iter().map(encode_term).collect::<Vec<_>>();
        match bindings.call_resolve_member(
            &mut store,
            &declarations,
            &encode_term(recv_type),
            &arguments,
            member_name,
        ) {
            Ok(Some(ids)) => HookResolution::Resolved(ids.into_iter().map(DeclId).collect()),
            Ok(None) => HookResolution::Fallback,
            Err(e) => plugin_fault(&self.plugin_name, format!("sandbox trap: {e}")),
        }
    }
}

pub struct WasmtimeTypeHook {
    pub plugin_name: String,
    engine: Engine,
    module: Component,
    cfg: SandboxConfig,
}

impl TypeReductionHook for WasmtimeTypeHook {
    fn reduce_type(
        &self,
        term: &TypeTerm,
        context: &lignin_sem::TypeReductionContext<'_>,
    ) -> Result<TypeTerm, Diagnostic> {
        let mut store = new_sandbox_store(&self.engine, self.cfg, context.control)
            .map_err(|e| fault_diag(&self.plugin_name, format!("store setup failed: {e}")))?;
        let linker = ComponentLinker::new(&self.engine);
        let bindings = reductions::TypeReduction::instantiate(&mut store, &self.module, &linker)
            .map_err(|e| fault_diag(&self.plugin_name, format!("instantiate trap: {e}")))?;
        let interfaces = context
            .interfaces
            .iter()
            .map(|m| crate::bridge::declarations(&m.graph))
            .collect::<Vec<_>>();
        match bindings.call_reduce_type(&mut store, &encode_term(term), &interfaces) {
            Ok(Some(nodes)) => decode_term(&nodes)
                .ok_or_else(|| fault_diag(&self.plugin_name, "invalid type term".into())),
            Ok(None) => Ok(term.clone()),
            Err(e) => Err(fault_diag(&self.plugin_name, format!("sandbox trap: {e}"))),
        }
    }
}

pub struct WasmtimeMacroHook {
    pub plugin_name: String,
    engine: Engine,
    module: Component,
    cfg: SandboxConfig,
}

impl MacroExpansionHook for WasmtimeMacroHook {
    fn expand_macro(
        &self,
        call_node: &lignin_syntax::GreenSubtree,
        syntax: &dyn lignin_std::SyntaxDriver,
        control: &HookControl,
    ) -> Result<MacroExpansionOutput, Diagnostic> {
        let mut store = new_sandbox_store(&self.engine, self.cfg, control)
            .map_err(|e| fault_diag(&self.plugin_name, format!("store setup failed: {e}")))?;
        let linker = ComponentLinker::new(&self.engine);
        let bindings = macros::MacroExpansion::instantiate(&mut store, &self.module, &linker)
            .map_err(|e| fault_diag(&self.plugin_name, format!("instantiate trap: {e}")))?;
        let text = call_node.text(|kind| syntax.static_token_text(kind));
        let out = bindings
            .call_expand_macro(&mut store, &text)
            .map_err(|e| fault_diag(&self.plugin_name, format!("sandbox trap: {e}")))?;
        let virtual_arena = if let Some((kind, source)) = out {
            if source.is_empty() || source.contains('\0') {
                return Err(fault_diag(&self.plugin_name, "invalid macro output".into()));
            }
            let sigil = lignin_std::TemplateSigil {
                open: "\0".into(),
                close: "".into(),
            };
            let parsed = syntax
                .parse_template_fragment(lignin_base::RuleId(kind), &source, sigil)
                .map_err(|e| fault_diag(&self.plugin_name, e.message.to_string()))?;
            if parsed.root.header().has_error()
                || parsed.root.text(|kind| syntax.static_token_text(kind)) != source
            {
                return Err(fault_diag(
                    &self.plugin_name,
                    "invalid expansion fragment".into(),
                ));
            }
            parsed.root
        } else {
            call_node.clone()
        };
        Ok(MacroExpansionOutput {
            virtual_arena,
            expansion_map: Default::default(),
        })
    }
}

pub struct WasmtimePreprocessHook {
    pub plugin_name: String,
    engine: Engine,
    module: Component,
    cfg: SandboxConfig,
}

impl PreprocessSourceHook for WasmtimePreprocessHook {
    fn preprocess(&self, raw_source: &str) -> Result<PreprocessedSource, Diagnostic> {
        let mut store = new_sandbox_store(&self.engine, self.cfg, &HookControl::default())
            .map_err(|e| fault_diag(&self.plugin_name, format!("store setup failed: {e}")))?;
        let linker = ComponentLinker::new(&self.engine);
        let bindings = preprocess::PreprocessSource::instantiate(&mut store, &self.module, &linker)
            .map_err(|e| fault_diag(&self.plugin_name, format!("instantiate trap: {e}")))?;
        let (text, map) = bindings
            .call_preprocess(&mut store, raw_source)
            .map_err(|e| fault_diag(&self.plugin_name, format!("sandbox trap: {e}")))?;
        let lines = |s: &str| s.bytes().filter(|&b| b == b'\n').count() as u32;
        let original = lines(raw_source);
        let generated = lines(&text);
        if map.windows(2).any(|w| w[0].0 >= w[1].0)
            || map
                .iter()
                .any(|&(to, from)| to > generated || from > original)
        {
            return Err(fault_diag(
                &self.plugin_name,
                "invalid preprocessor line map".into(),
            ));
        }
        Ok(PreprocessedSource {
            text: Arc::from(text),
            line_map: map.into_boxed_slice(),
            allows_rewrite: false,
        })
    }
}

fn fault_diag(name: &str, msg: String) -> Diagnostic {
    Diagnostic::warning(
        DiagnosticCode(9001),
        format!("PLUGIN_FAULT[{name}]: {msg}"),
        TextRange::new(TextSize(0), TextSize(0)),
    )
}

fn plugin_fault(name: &str, msg: String) -> HookResolution {
    HookResolution::PluginFault(fault_diag(name, msg))
}

/// Runs an instrumented module with engine fuel metering disabled to test that the injected
/// checks alone can stop an infinite loop.
pub fn run_instrumented_without_engine_fuel(
    instrumented_wasm: &[u8],
    export_name: &str,
) -> Result<i32, String> {
    let mut wc = Config::new();
    wc.consume_fuel(false);
    let engine = Engine::new(&wc).map_err(|e| e.to_string())?;
    let module = Module::new(&engine, instrumented_wasm).map_err(|e| e.to_string())?;
    let mut store = Store::new(&engine, ());
    let linker = Linker::new(&engine);
    let instance = linker
        .instantiate(&mut store, &module)
        .map_err(|e| e.to_string())?;
    let func = instance
        .get_typed_func::<(i32, i32), i32>(&mut store, export_name)
        .map_err(|e| e.to_string())?;
    func.call(&mut store, (0, 0)).map_err(|e| e.to_string())
}
