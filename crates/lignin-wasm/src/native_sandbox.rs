//! 原生端 Tier B `wasmtime` 零环境权限沙箱 + Fuel 熔断 + `Resolution::PluginFault`（规格 09 §3）

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use lignin_base::{DeclId, Diagnostic, DiagnosticCode, TextRange, TextSize};
use lignin_sem::{HookResolution, LocalSemanticView, MemberResolutionHook, TypeTerm};
use wasmtime::{Config, Engine, Linker, Module, Store};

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

/// 零环境权限（无 WASI / 无文件系统 / 无网络 / 无时钟）`wasmtime` 沙箱
pub struct WasmtimeSandbox {
    engine: Engine,
    cfg: SandboxConfig,
}

impl WasmtimeSandbox {
    pub fn new(cfg: SandboxConfig) -> Result<Self, wasmtime::Error> {
        let mut wc = Config::new();
        wc.consume_fuel(true);
        let engine = Engine::new(&wc)?;
        Ok(Self { engine, cfg })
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
            && flag.load(Ordering::Relaxed)
        {
            return HookResolution::PluginFault(Diagnostic::warning(
                DiagnosticCode(9002),
                format!("PLUGIN_FAULT[{}]: cancelled before execution", self.plugin_name),
                TextRange::new(TextSize(0), TextSize(0)),
            ));
        }

        let mut store = Store::new(&self.engine, ());
        if let Err(e) = store.set_fuel(self.cfg.fuel_budget) {
            return plugin_fault(&self.plugin_name, format!("set_fuel failed: {e}"));
        }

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

fn plugin_fault(name: &str, msg: String) -> HookResolution {
    HookResolution::PluginFault(Diagnostic::warning(
        DiagnosticCode(9001),
        format!("PLUGIN_FAULT[{name}]: {msg}"),
        TextRange::new(TextSize(0), TextSize(0)),
    ))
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
