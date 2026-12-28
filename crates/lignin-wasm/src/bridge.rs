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

pub(crate) fn declarations(graph: &lignin_sem::ScopeGraph) -> Vec<(u32, u32, u32)> {
    graph
        .decls
        .values()
        .map(|d| (d.id.0, d.scope.0, d.name.0))
        .collect()
}

pub(crate) type TypeNode = (u8, u32, u32);

pub(crate) fn encode_term(term: &TypeTerm) -> Vec<TypeNode> {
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

pub(crate) fn decode_term(nodes: &[TypeNode]) -> Option<TypeTerm> {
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

// The browser ABI uses little-endian u32 counts and postorder type triples.
// An input contains no pointers into the host's address space.
fn put_word(out: &mut Vec<u8>, n: u32) {
    out.extend(n.to_le_bytes());
}

fn put_declarations(out: &mut Vec<u8>, graph: &lignin_sem::ScopeGraph) {
    put_word(out, graph.decls.len() as u32);
    for (id, scope, name) in declarations(graph) {
        put_word(out, id);
        put_word(out, scope);
        put_word(out, name);
    }
}

fn put_term(out: &mut Vec<u8>, term: &TypeTerm) {
    let nodes = encode_term(term);
    put_word(out, nodes.len() as u32);
    for (tag, payload, arity) in nodes {
        put_word(out, tag.into());
        put_word(out, payload);
        put_word(out, arity);
    }
}

fn read_term(bytes: &[u8]) -> Option<TypeTerm> {
    let mut words = bytes.chunks_exact(4);
    if !words.remainder().is_empty() {
        return None;
    }
    let mut word = || Some(u32::from_le_bytes(words.next()?.try_into().ok()?));
    let count = word()? as usize;
    if count > lignin_sem::MAX_TYPE_TERM_NODES || bytes.len() != 4 + 12 * count {
        return None;
    }
    let mut nodes = Vec::with_capacity(count);
    for _ in 0..count {
        nodes.push((u8::try_from(word()?).ok()?, word()?, word()?));
    }
    decode_term(&nodes)
}

/// Synchronous bridge to hooks instantiated in advance by the browser or Node.js host. Hooks must
/// return their results directly and cannot return promises.
pub trait JsHookBridge: Send + Sync + 'static {
    fn invoke_member_hook(
        &self,
        plugin_name: &str,
        request: &[u8],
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
        view: &LocalSemanticView<'_>,
        recv_type: &TypeTerm,
        arg_types: &[TypeTerm],
        member_name: &str,
    ) -> HookResolution {
        let mut input = recv_type.digest128().0.to_vec();
        put_word(&mut input, member_name.len() as u32);
        input.extend(member_name.as_bytes());
        put_declarations(&mut input, view.graph);
        put_term(&mut input, recv_type);
        put_word(&mut input, arg_types.len() as u32);
        for term in arg_types {
            put_term(&mut input, term);
        }
        match self.bridge.invoke_member_hook(&self.plugin_name, &input) {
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
    fn reduce_type(
        &self,
        term: &TypeTerm,
        context: &lignin_sem::TypeReductionContext<'_>,
    ) -> Result<TypeTerm, Diagnostic> {
        let mut input = Vec::new();
        put_term(&mut input, term);
        put_word(&mut input, context.interfaces.len() as u32);
        for module in context.interfaces {
            put_declarations(&mut input, &module.graph);
        }
        match self
            .bridge
            .invoke_type_hook(&self.plugin_name, &input)
            .and_then(|output| {
                output
                    .map(|bytes| read_term(&bytes).ok_or_else(|| "invalid type term".to_owned()))
                    .transpose()
            }) {
            Ok(reduced) => Ok(reduced.unwrap_or_else(|| term.clone())),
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
