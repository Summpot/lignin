pub mod bridge;
pub mod fuel_instrument;
#[cfg(not(target_arch = "wasm32"))]
pub mod native_sandbox;
pub mod parser;

pub use bridge::{
    BridgedMemberHook, BridgedTypeHook, JsHookBridge, PluginError, WasmHostSession,
    WasmLanguagePackInfo, compute_tier_b_plugin_digest, inspect_wasm_language_pack,
    verify_plugin_sha256,
};
pub use fuel_instrument::{FuelInstrumentConfig, InstrumentError, instrument_wasm_fuel};
#[cfg(not(target_arch = "wasm32"))]
pub use native_sandbox::{
    SandboxCancelHandle, SandboxConfig, WasmtimeMacroHook, WasmtimeMemberHook,
    WasmtimePreprocessHook, WasmtimeProjectHook, WasmtimeSandbox, WasmtimeTypeHook,
    run_instrumented_without_engine_fuel,
};

#[cfg(target_arch = "wasm32")]
mod bindings;
