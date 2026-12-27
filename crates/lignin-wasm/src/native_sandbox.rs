//! 原生端 Tier B `wasmtime` 零环境权限沙箱 + ResourceLimiter 内存上限 + Fuel/Epoch 协同取消 + 4 类 Hook（规格 09 §3）

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lignin_base::{DeclId, Diagnostic, DiagnosticCode, TextRange, TextSize};
use lignin_sem::{
    HookResolution, LocalSemanticView, MacroExpansionHook, MacroExpansionOutput,
    MemberResolutionHook, PreprocessSourceHook, PreprocessedSource, TypeReductionHook, TypeTerm,
};
use wasmtime::{Config, Engine, Linker, Module, ResourceLimiter, Store};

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

/// 沙箱内存/表硬上限限流器（防止内存炸弹导致宿主 OOM，规格 09 §3 & 10 #8）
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

/// 跨线程实时取消句柄：触发原子标志并推进 Wasmtime Epoch（确保正在运行的插件 ≤ 2 ms 内中止）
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

/// 零环境权限（无 WASI / 无文件系统 / 无网络 / 无时钟）`wasmtime` 沙箱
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

    pub fn load_member_hook(
        &self,
        plugin_name: impl Into<String>,
        wasm_bytes: &[u8],
        cancel_flag: Option<Arc<AtomicBool>>,
    ) -> Result<WasmtimeMemberHook, wasmtime::Error> {
        let module = Module::new(&self.engine, wasm_bytes)?;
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
        let module = Module::new(&self.engine, wasm_bytes)?;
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
        let module = Module::new(&self.engine, wasm_bytes)?;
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
        let module = Module::new(&self.engine, wasm_bytes)?;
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

pub struct WasmtimeMemberHook {
    pub plugin_name: String,
    engine: Engine,
    module: Module,
    cfg: SandboxConfig,
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl MemberResolutionHook for WasmtimeMemberHook {
    fn resolve_member(
        &self,
        _view: &LocalSemanticView<'_>,
        recv_type: &TypeTerm,
        _arg_types: &[TypeTerm],
        member_name: &str,
    ) -> HookResolution {
        if let Some(ref flag) = self.cancel_flag
            && flag.load(Ordering::SeqCst)
        {
            return HookResolution::PluginFault(Diagnostic::warning(
                DiagnosticCode(9002),
                format!("PLUGIN_FAULT[{}]: cancelled before execution", self.plugin_name),
                TextRange::new(TextSize(0), TextSize(0)),
            ));
        }

        let mut store = match new_sandbox_store(&self.engine, self.cfg) {
            Ok(s) => s,
            Err(e) => return plugin_fault(&self.plugin_name, format!("store setup failed: {e}")),
        };

        // 零环境权限 Linker：不挂载任何 WASI / 系统调用
        let linker = Linker::new(&self.engine);
        let instance = match linker.instantiate(&mut store, &self.module) {
            Ok(inst) => inst,
            Err(e) => return plugin_fault(&self.plugin_name, format!("instantiate trap: {e}")),
        };
        let func = match instance.get_typed_func::<(i32, i32), i32>(&mut store, "resolve_member") {
            Ok(f) => f,
            Err(e) => return plugin_fault(&self.plugin_name, format!("missing resolve_member: {e}")),
        };

        let dig = recv_type.digest128();
        let recv_arg = i32::from_le_bytes(dig.0[0..4].try_into().unwrap());
        let name_len = member_name.len() as i32;

        match func.call(&mut store, (recv_arg, name_len)) {
            Ok(v) if v >= 0 => HookResolution::Resolved(vec![DeclId(v as u32)]),
            Ok(_) => HookResolution::Fallback,
            Err(e) => plugin_fault(&self.plugin_name, format!("sandbox trap: {e}")),
        }
    }
}

pub struct WasmtimeTypeHook {
    pub plugin_name: String,
    engine: Engine,
    module: Module,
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
        let linker = Linker::new(&self.engine);
        let inst = linker
            .instantiate(&mut store, &self.module)
            .map_err(|e| fault_diag(&self.plugin_name, format!("instantiate trap: {e}")))?;
        let func = inst
            .get_typed_func::<i32, i32>(&mut store, "reduce_type")
            .map_err(|e| fault_diag(&self.plugin_name, format!("missing reduce_type: {e}")))?;
        let dig = term.digest128();
        let arg = i32::from_le_bytes(dig.0[0..4].try_into().unwrap());
        match func.call(&mut store, arg) {
            Ok(v) if v >= 0 => Ok(TypeTerm::Nominal {
                type_decl: DeclId(v as u32),
                args: Box::new([]),
            }),
            Ok(_) => Ok(term.clone()),
            Err(e) => Err(fault_diag(&self.plugin_name, format!("sandbox trap: {e}"))),
        }
    }
}

pub struct WasmtimeMacroHook {
    pub plugin_name: String,
    engine: Engine,
    module: Module,
    cfg: SandboxConfig,
    cancel_flag: Option<Arc<AtomicBool>>,
}

impl MacroExpansionHook for WasmtimeMacroHook {
    fn expand_macro(
        &self,
        call_node: &lignin_syntax::GreenSubtree,
    ) -> Result<MacroExpansionOutput, Diagnostic> {
        if let Some(ref flag) = self.cancel_flag
            && flag.load(Ordering::SeqCst)
        {
            return Err(fault_diag(&self.plugin_name, "cancelled".into()));
        }
        let mut store = new_sandbox_store(&self.engine, self.cfg)
            .map_err(|e| fault_diag(&self.plugin_name, format!("store setup failed: {e}")))?;
        let linker = Linker::new(&self.engine);
        let inst = linker
            .instantiate(&mut store, &self.module)
            .map_err(|e| fault_diag(&self.plugin_name, format!("instantiate trap: {e}")))?;
        let func = inst
            .get_typed_func::<(i32, i32), i32>(&mut store, "expand_macro")
            .map_err(|e| fault_diag(&self.plugin_name, format!("missing expand_macro: {e}")))?;
        let n_nodes = call_node.arena.nodes.len() as i32;
        let n_toks = call_node.arena.tokens.len() as i32;
        match func.call(&mut store, (n_nodes, n_toks)) {
            Ok(_) => Ok(MacroExpansionOutput {
                virtual_arena: call_node.clone(),
                expansion_map: lignin_sem::ExpansionMap::new(),
            }),
            Err(e) => Err(fault_diag(&self.plugin_name, format!("sandbox trap: {e}"))),
        }
    }
}

pub struct WasmtimePreprocessHook {
    pub plugin_name: String,
    engine: Engine,
    module: Module,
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
        let linker = Linker::new(&self.engine);
        let inst = linker
            .instantiate(&mut store, &self.module)
            .map_err(|e| fault_diag(&self.plugin_name, format!("instantiate trap: {e}")))?;
        let func = inst
            .get_typed_func::<i32, i32>(&mut store, "preprocess")
            .map_err(|e| fault_diag(&self.plugin_name, format!("missing preprocess: {e}")))?;
        match func.call(&mut store, raw_source.len() as i32) {
            Ok(_) => Ok(PreprocessedSource {
                text: Arc::from(raw_source),
                line_map: Box::new([]),
                allows_rewrite: false,
            }),
            Err(e) => Err(fault_diag(&self.plugin_name, format!("sandbox trap: {e}"))),
        }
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

/// 在关闭引擎 Fuel 的情况下运行经过静态字节码插桩的 `.wasm`，证明静态插桩本身可同步熔断死循环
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
