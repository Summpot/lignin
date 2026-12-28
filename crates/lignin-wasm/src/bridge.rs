//! Tier B plugin digest verification, WebAssembly language pack inspection, embedded typeshed
//! stubs and synchronous JavaScript hooks.

use std::collections::BTreeMap;

use lignin_base::{DeclId, Diagnostic, DiagnosticCode, Digest32, TextRange, TextSize};
use lignin_sem::{
    HookResolution, LocalSemanticView, MemberResolutionHook, TypeReductionHook, TypeTerm,
};
use lignin_std::OwnedSemFactTables;
use sha2::{Digest, Sha256};
use thiserror::Error;
use wasmparser::{Parser, Payload};

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PluginError {
    #[error("plugin SHA-256 digest mismatch: expected {expected}, got {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("invalid wasm language pack: {0}")]
    InvalidLanguagePack(String),
}

/// Verifies the pinned SHA-256 digest of a Tier B `.wasm` plugin or third-party `.lig` grammar.
pub fn verify_plugin_sha256(bytes: &[u8], expected_hex: &str) -> Result<Digest32, PluginError> {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let out = hasher.finalize();
    let actual_hex = hex_encode(&out);
    if !actual_hex.eq_ignore_ascii_case(expected_hex.trim()) {
        return Err(PluginError::DigestMismatch {
            expected: expected_hex.to_string(),
            actual: actual_hex,
        });
    }
    let mut d = [0u8; 32];
    d.copy_from_slice(&out);
    Ok(Digest32(d))
}

/// Computes the combined SHA-256 digest of active Tier B plugins for `L2SccInterfaceKey` and
/// `L2BodyFactsKey`.
pub fn compute_tier_b_plugin_digest(plugins: &[&[u8]]) -> Digest32 {
    let mut hasher = Sha256::new();
    hasher.update(b"lignin.tier_b.plugins.v1\0");
    for p in plugins {
        hasher.update((p.len() as u64).to_le_bytes());
        hasher.update(p);
    }
    let out = hasher.finalize();
    let mut d = [0u8; 32];
    d.copy_from_slice(&out);
    Digest32(d)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmLanguagePackInfo {
    pub has_lgsm_sem_tables: bool,
    pub lgsm_data_offset: Option<usize>,
    pub lgsm_data_len: Option<usize>,
    pub exported_functions: Vec<String>,
    pub sem_tables: Option<OwnedSemFactTables>,
}

/// Validates a language pack from `lignin compile --target wasm` and decodes its read-only `LGSM`
/// v2 semantic tables.
pub fn inspect_wasm_language_pack(wasm_bytes: &[u8]) -> Result<WasmLanguagePackInfo, PluginError> {
    wasmparser::Validator::new()
        .validate_all(wasm_bytes)
        .map_err(|e| PluginError::InvalidLanguagePack(e.to_string()))?;
    let mut has_lgsm = false;
    let mut lgsm_offset = None;
    let mut lgsm_len = None;
    let mut exports = Vec::new();
    let mut sem_tables = None;

    for payload in Parser::new(0).parse_all(wasm_bytes) {
        let payload = payload.map_err(|e| PluginError::InvalidLanguagePack(e.to_string()))?;
        match payload {
            Payload::ExportSection(reader) => {
                for exp in reader {
                    let exp = exp.map_err(|e| PluginError::InvalidLanguagePack(e.to_string()))?;
                    if exp.kind == wasmparser::ExternalKind::Func {
                        exports.push(exp.name.to_string());
                    }
                }
            }
            Payload::DataSection(reader) => {
                for data in reader {
                    let data = data.map_err(|e| PluginError::InvalidLanguagePack(e.to_string()))?;
                    if let Some(pos) = data.data.windows(4).position(|w| w == b"LGSM") {
                        has_lgsm = true;
                        lgsm_offset = Some(pos);
                        lgsm_len = Some(data.data.len() - pos);
                        if let Ok(decoded) = OwnedSemFactTables::decode_lgsm(&data.data[pos..]) {
                            sem_tables = Some(decoded);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !has_lgsm || sem_tables.is_none() || exports.is_empty() {
        return Err(PluginError::InvalidLanguagePack(
            "missing LGSM read-only sem_fact_tables data segment".into(),
        ));
    }

    Ok(WasmLanguagePackInfo {
        has_lgsm_sem_tables: has_lgsm,
        lgsm_data_offset: lgsm_offset,
        lgsm_data_len: lgsm_len,
        exported_functions: exports,
        sem_tables,
    })
}

/// Synchronous bridge to hooks instantiated in advance by the browser or Node.js host. Hooks must
/// return their results directly and cannot return promises.
pub trait JsHookBridge: Send + Sync + 'static {
    fn invoke_member_hook(
        &self,
        plugin_name: &str,
        recv_digest: &[u8; 16],
        member_name: &str,
    ) -> Result<Option<Vec<u32>>, String>;

    fn invoke_type_hook(
        &self,
        plugin_name: &str,
        term_bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, String>;
}

/// Adapts `JsHookBridge` to `MemberResolutionHook` and reports exceptions or traps as a local
/// `PluginFault`.
pub struct BridgedMemberHook<B: JsHookBridge> {
    pub plugin_name: String,
    pub bridge: B,
}

impl<B: JsHookBridge> MemberResolutionHook for BridgedMemberHook<B> {
    fn resolve_member(
        &self,
        _view: &LocalSemanticView<'_>,
        recv_type: &TypeTerm,
        _arg_types: &[TypeTerm],
        member_name: &str,
    ) -> HookResolution {
        let dig = recv_type.digest128();
        match self
            .bridge
            .invoke_member_hook(&self.plugin_name, &dig.0, member_name)
        {
            Ok(Some(ids)) => HookResolution::Resolved(ids.into_iter().map(DeclId).collect()),
            Ok(None) => HookResolution::Fallback,
            Err(err) => HookResolution::PluginFault(Diagnostic::warning(
                DiagnosticCode(9001),
                format!("PLUGIN_FAULT[{}]: {err}", self.plugin_name),
                TextRange::new(TextSize(0), TextSize(0)),
            )),
        }
    }
}

/// Adapts `JsHookBridge` to `TypeReductionHook` and reports hook failures as local diagnostics.
pub struct BridgedTypeHook<B: JsHookBridge> {
    pub plugin_name: String,
    pub bridge: B,
}

impl<B: JsHookBridge> TypeReductionHook for BridgedTypeHook<B> {
    fn reduce_type(&self, term: &TypeTerm) -> Result<TypeTerm, Diagnostic> {
        let dig = term.digest128();
        match self.bridge.invoke_type_hook(&self.plugin_name, &dig.0) {
            Ok(Some(bytes)) if bytes.len() >= 4 => {
                let raw = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                Ok(TypeTerm::Nominal {
                    type_decl: DeclId(raw),
                    args: Box::new([]),
                })
            }
            Ok(_) => Ok(term.clone()),
            Err(err) => Err(Diagnostic::warning(
                DiagnosticCode(9001),
                format!("PLUGIN_FAULT[{}]: {err}", self.plugin_name),
                TextRange::new(TextSize(0), TextSize(0)),
            )),
        }
    }
}

/// WebAssembly host with embedded typeshed stubs, language packs and pinned plugin digests.
pub struct WasmHostSession {
    pub typeshed_stubs: BTreeMap<&'static str, &'static str>,
    pub language_packs: BTreeMap<String, WasmLanguagePackInfo>,
    pub pinned_plugin_digests: BTreeMap<String, Digest32>,
}

impl Default for WasmHostSession {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmHostSession {
    pub fn new() -> Self {
        let mut stubs = BTreeMap::new();
        for &(name, content) in lignin_lang_python::embedded_typeshed_stubs() {
            stubs.insert(name, content);
        }
        Self {
            typeshed_stubs: stubs,
            language_packs: BTreeMap::new(),
            pinned_plugin_digests: BTreeMap::new(),
        }
    }

    pub fn register_language_pack(
        &mut self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
    ) -> Result<WasmLanguagePackInfo, PluginError> {
        let info = inspect_wasm_language_pack(wasm_bytes)?;
        self.language_packs.insert(name.into(), info.clone());
        Ok(info)
    }

    pub fn register_pinned_plugin(
        &mut self,
        name: impl Into<String>,
        wasm_bytes: &[u8],
        expected_sha256: &str,
    ) -> Result<Digest32, PluginError> {
        let d = verify_plugin_sha256(wasm_bytes, expected_sha256)?;
        self.pinned_plugin_digests.insert(name.into(), d);
        Ok(d)
    }
}
