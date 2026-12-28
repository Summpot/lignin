//! Native Wasmtime sandbox for Tier B hooks. It limits memory growth, meters fuel and uses epoch
//! interruption for cancellation.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
}

/// Cross-thread cancellation handle. Setting the flag and advancing the Wasmtime epoch interrupts
/// running plugins with a target latency of 2 ms.
#[derive(Clone)]
pub struct SandboxCancelHandle {
    engine: Engine,
    cancelled: Arc<AtomicBool>,
}

impl SandboxCancelHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.engine.increment_epoch();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }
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

    pub fn cancel_handle(&self) -> SandboxCancelHandle {
        SandboxCancelHandle {
            engine: self.engine.clone(),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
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
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<WasmtimeMemberHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimeMemberHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
            cancel_flag,
        })
    }

    pub fn load_type_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<WasmtimeTypeHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimeTypeHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
            cancel_flag,
        })
    }

    pub fn load_macro_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<WasmtimeMacroHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimeMacroHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
            cancel_flag,
        })
    }

    pub fn load_preprocess_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<WasmtimePreprocessHook, wasmtime::Error> {
        let module = Component::new(&self.engine, wasm_bytes)?;
        Ok(WasmtimePreprocessHook {
            plugin_name: plugin_name.into(),
            engine: self.engine.clone(),
            module,
            cfg: self.cfg,
            cancel_flag,
        })
    }
}

fn new_sandbox_store(
    engine: &Engine,
    cfg: SandboxConfig,
) -> Result<Store<SandboxStoreData>, wasmtime::Error> {
    let mut store = Store::new(
        engine,
        SandboxStoreData {
            limiter: SandboxLimiter {
                max_memory_bytes: cfg.max_memory_bytes,
            },
        },
    );
    store.limiter(|d| &mut d.limiter);
    store.set_fuel(cfg.fuel_budget)?;
    store.set_epoch_deadline(1);
    store.epoch_deadline_trap();
    Ok(store)
}

type TypeNode = (u8, u32, u32);

fn encode_term(term: &TypeTerm) -> Vec<TypeNode> {
    fn emit(term: &TypeTerm, nodes: &mut Vec<TypeNode>) {
        use lignin_sem::WrapperKind;
        let node = match term {
            TypeTerm::Dynamic => (0, 0, 0),
            TypeTerm::Nominal { type_decl, args } => {
                for arg in args {
                    emit(arg, nodes);
                }
                (1, type_decl.0, args.len() as u32)
            }
            TypeTerm::Wrapper { kind, inner } => {
                emit(inner, nodes);
                (
                    2,
                    match kind {
                        WrapperKind::Ptr => 0,
                        WrapperKind::Ref => 1,
                        WrapperKind::Optional => 2,
                    },
                    1,
                )
            }
            TypeTerm::Callable { params, ret } => {
                for arg in params {
                    emit(arg, nodes);
                }
                emit(ret, nodes);
                (3, 0, params.len() as u32 + 1)
            }
            TypeTerm::TypeParam(id) => (4, id.0, 0),
            TypeTerm::Union(items) => {
                for item in items {
                    emit(item, nodes);
                }
                (5, 0, items.len() as u32)
            }
        };
        nodes.push(node);
    }
    let mut nodes = Vec::new();
    emit(term, &mut nodes);
    nodes
}

fn decode_term(nodes: &[TypeNode]) -> Option<TypeTerm> {
    use lignin_sem::{MAX_TYPE_TERM_DEPTH, MAX_TYPE_TERM_NODES, MAX_UNION_ARITY, WrapperKind};
    if nodes.len() > MAX_TYPE_TERM_NODES {
        return None;
    }
    let mut stack: Vec<TypeTerm> = Vec::new();
    for &(tag, payload, arity) in nodes {
        let mut children = stack.split_off(stack.len().checked_sub(arity as usize)?);
        let term = match (tag, payload, arity) {
            (0, 0, 0) => TypeTerm::Dynamic,
            (1, id, _) => TypeTerm::Nominal {
                type_decl: DeclId(id),
                args: children.into(),
            },
            (2, kind, 1) => TypeTerm::Wrapper {
                kind: match kind {
                    0 => WrapperKind::Ptr,
                    1 => WrapperKind::Ref,
                    2 => WrapperKind::Optional,
                    _ => return None,
                },
                inner: Box::new(children.pop()?),
            },
            (3, 0, _) => TypeTerm::Callable {
                ret: Box::new(children.pop()?),
                params: children.into(),
            },
            (4, id, 0) => TypeTerm::TypeParam(DeclId(id)),
            (5, 0, 1..) if children.len() <= MAX_UNION_ARITY => TypeTerm::Union(children.into()),
            _ => return None,
        };
        stack.push(term);
    }
    (stack.len() == 1).then(|| stack[0].normalize_bounded(MAX_TYPE_TERM_DEPTH))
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
        let mut store = new_sandbox_store(&self.engine, self.cfg).map_err(fault)?;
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
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl MemberResolutionHook for WasmtimeMemberHook {
    fn resolve_member(
        &self,
        view: &LocalSemanticView<'_>,
        recv_type: &TypeTerm,
        arg_types: &[TypeTerm],
        member_name: &str,
    ) -> HookResolution {
        if let Some(ref flag) = self.cancel_flag
            && flag.load(Ordering::SeqCst)
        {
            return HookResolution::PluginFault(Diagnostic::warning(
                DiagnosticCode(9002),
                format!(
                    "PLUGIN_FAULT[{}]: cancelled before execution",
                    self.plugin_name
                ),
                TextRange::new(TextSize(0), TextSize(0)),
            ));
        }

        let mut store = match new_sandbox_store(&self.engine, self.cfg) {
            Ok(s) => s,
            Err(e) => return plugin_fault(&self.plugin_name, format!("store setup failed: {e}")),
        };

        let linker = ComponentLinker::new(&self.engine);
        let bindings =
            match members::MemberResolution::instantiate(&mut store, &self.module, &linker) {
                Ok(bindings) => bindings,
                Err(e) => return plugin_fault(&self.plugin_name, format!("instantiate trap: {e}")),
            };
        let declarations = view
            .graph
            .decls
            .values()
            .map(|d| (d.id.0, d.scope.0, d.name.0))
            .collect::<Vec<_>>();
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
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl TypeReductionHook for WasmtimeTypeHook {
    fn reduce_type(&self, term: &TypeTerm) -> Result<TypeTerm, Diagnostic> {
        if let Some(ref flag) = self.cancel_flag
            && flag.load(Ordering::SeqCst)
        {
            return Err(Diagnostic::warning(
                DiagnosticCode(9002),
                format!("PLUGIN_FAULT[{}]: cancelled", self.plugin_name),
                TextRange::new(TextSize(0), TextSize(0)),
            ));
        }
        let mut store = new_sandbox_store(&self.engine, self.cfg)
            .map_err(|e| fault_diag(&self.plugin_name, format!("store setup failed: {e}")))?;
        let linker = ComponentLinker::new(&self.engine);
        let bindings = reductions::TypeReduction::instantiate(&mut store, &self.module, &linker)
            .map_err(|e| fault_diag(&self.plugin_name, format!("instantiate trap: {e}")))?;
        match bindings.call_reduce_type(&mut store, &encode_term(term)) {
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
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl MacroExpansionHook for WasmtimeMacroHook {
    fn expand_macro(
        &self,
        call_node: &lignin_syntax::GreenSubtree,
        syntax: &dyn lignin_std::SyntaxDriver,
    ) -> Result<MacroExpansionOutput, Diagnostic> {
        if let Some(ref flag) = self.cancel_flag
            && flag.load(Ordering::SeqCst)
        {
            return Err(fault_diag(&self.plugin_name, "cancelled".into()));
        }
        let mut store = new_sandbox_store(&self.engine, self.cfg)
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
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl PreprocessSourceHook for WasmtimePreprocessHook {
    fn preprocess(&self, raw_source: &str) -> Result<PreprocessedSource, Diagnostic> {
        if let Some(ref flag) = self.cancel_flag
            && flag.load(Ordering::SeqCst)
        {
            return Err(fault_diag(&self.plugin_name, "cancelled".into()));
        }
        let mut store = new_sandbox_store(&self.engine, self.cfg)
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
