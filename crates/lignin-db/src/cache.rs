//! Two-level disk cache in `.lignin-cache/` with redb tables and relocatable rkyv archives.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use lignin_base::{
    BoundaryId, CanonicalAstId, CanonicalPredicateKey, ConcurrentInterner, DeclId, Digest32,
    LocalNodeIndex, RuleId, StructuralDigest128,
};
#[cfg(test)]
use lignin_ql::SessionAgnosticRow;
use lignin_ql::{FactRows, SessionAgnosticFactSlice, SessionAgnosticValue};
use lignin_sem::{TypeInterner, TypeTerm, WrapperKind};
use parking_lot::Mutex;
#[cfg(not(target_arch = "wasm32"))]
use redb::{Database, ReadableDatabase, TableDefinition};
use rkyv::{Archive, Deserialize, Serialize};

use crate::project::CanonicalUnitKey;
use crate::vfs::{VfsPath, VfsSnapshot};

#[cfg(not(target_arch = "wasm32"))]
const L1_CORE_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l1_core");
#[cfg(not(target_arch = "wasm32"))]
const L1_SLICE_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l1_slice");
#[cfg(not(target_arch = "wasm32"))]
const L2_SCC_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l2_scc");
#[cfg(not(target_arch = "wasm32"))]
const L2_BODY_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l2_body");
#[cfg(all(feature = "jit", not(target_arch = "wasm32")))]
const GRAMMAR_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("tier_a_grammar");

#[cfg(all(feature = "jit", not(target_arch = "wasm32")))]
#[derive(Archive, Serialize, Deserialize)]
pub(crate) struct CachedGrammar {
    pub lir: Vec<u8>,
    pub runtime: Vec<u8>,
    pub semantics: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L1CoreKey {
    pub lignin_version: u32,
    pub language_digest: Digest32,
    pub grammar_digest: Digest32,
    pub syntax_target_hash: u64,
    pub file_content_hash: Digest32,
}

impl L1CoreKey {
    pub fn to_bytes(self) -> [u8; 108] {
        let mut out = [0u8; 108];
        out[0..4].copy_from_slice(&self.lignin_version.to_le_bytes());
        out[4..36].copy_from_slice(&self.grammar_digest.0);
        out[36..44].copy_from_slice(&self.syntax_target_hash.to_le_bytes());
        out[44..76].copy_from_slice(&self.file_content_hash.0);
        out[76..108].copy_from_slice(&self.language_digest.0);
        out
    }

    pub fn hash32(self) -> Digest32 {
        Digest32(*blake3::hash(&self.to_bytes()).as_bytes())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L1FactSliceKey {
    pub l1_core_hash: Digest32,
    pub predicate_key: CanonicalPredicateKey,
}

impl L1FactSliceKey {
    pub fn to_bytes(self) -> [u8; 40] {
        let mut out = [0u8; 40];
        out[0..32].copy_from_slice(&self.l1_core_hash.0);
        out[32..40].copy_from_slice(&self.predicate_key.0.to_le_bytes());
        out
    }

    pub fn pack_key(self) -> [u8; 32] {
        *blake3::hash(&self.to_bytes()).as_bytes()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L2SccInterfaceKey {
    pub lignin_version: u32,
    pub scc_members_l1_merkle: Digest32,
    pub tier_b_plugin_digest: Digest32,
    pub scc_macro_context_hash: Digest32,
    pub external_upstream_interface_hash: Digest32,
}

impl L2SccInterfaceKey {
    pub fn to_bytes(self) -> [u8; 132] {
        let mut out = [0u8; 132];
        out[0..4].copy_from_slice(&self.lignin_version.to_le_bytes());
        out[4..36].copy_from_slice(&self.scc_members_l1_merkle.0);
        out[36..68].copy_from_slice(&self.tier_b_plugin_digest.0);
        out[68..100].copy_from_slice(&self.scc_macro_context_hash.0);
        out[100..132].copy_from_slice(&self.external_upstream_interface_hash.0);
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L2BodyFactsKey {
    pub file_l1_core_hash: Digest32,
    pub own_scc_interface_hash: Digest32,
    pub body_imported_interfaces_hash: Digest32,
    pub unit_layout_hash: u64,
    pub tier_b_plugin_digest: Digest32,
    pub macro_context_hash: Digest32,
    pub predicate_key: CanonicalPredicateKey,
}

impl L2BodyFactsKey {
    pub fn to_bytes(self) -> [u8; 176] {
        let mut out = [0u8; 176];
        out[0..32].copy_from_slice(&self.file_l1_core_hash.0);
        out[32..64].copy_from_slice(&self.own_scc_interface_hash.0);
        out[64..96].copy_from_slice(&self.body_imported_interfaces_hash.0);
        out[96..104].copy_from_slice(&self.unit_layout_hash.to_le_bytes());
        out[104..136].copy_from_slice(&self.tier_b_plugin_digest.0);
        out[136..168].copy_from_slice(&self.macro_context_hash.0);
        out[168..176].copy_from_slice(&self.predicate_key.0.to_le_bytes());
        out
    }

    pub fn pack_key(self) -> [u8; 32] {
        *blake3::hash(&self.to_bytes()).as_bytes()
    }
}

// ---------------------------------------------------------------------------
// The rkyv wire format uses local IDs so another process can load the same archive.
// ---------------------------------------------------------------------------

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct L1BoundaryMeta {
    pub boundary_id: u64,
    pub rule_id: u16,
    pub digest: [u8; 16],
    pub has_member_write: bool,
    pub contributions: Vec<crate::portable::Contribution>,
    pub local_imports: Vec<(String, u8)>,
    pub lex_range: (u32, u32),
}

impl L1BoundaryMeta {
    pub fn new(
        boundary_id: BoundaryId,
        rule_id: RuleId,
        digest: StructuralDigest128,
        has_member_write: bool,
    ) -> Self {
        Self {
            boundary_id: boundary_id.0,
            rule_id: rule_id.0,
            digest: digest.0,
            has_member_write,
            contributions: Vec::new(),
            local_imports: Vec::new(),
            lex_range: (0, 0),
        }
    }

    pub fn id(&self) -> BoundaryId {
        BoundaryId(self.boundary_id)
    }

    pub fn structural_digest(&self) -> StructuralDigest128 {
        StructuralDigest128(self.digest)
    }
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct L1FileHeader {
    pub signatures: Vec<crate::signature::Signature>,
    pub skeleton_digest: [u8; 16],
    pub interface_digest: [u8; 32],
    pub exports: Vec<(String, u8, u32)>,
    pub boundaries: Vec<L1BoundaryMeta>,
    pub imports: Vec<(String, u8)>,
    pub diagnostics: Vec<(u32, u8, String, u32, u32)>,
}

#[derive(Archive, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerializedFile {
    Local(u32),
    /// Index into local_strings containing the stable language key.
    Builtins(u32),
}

#[derive(Archive, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SerializedAstId {
    pub local_file: SerializedFile,
    pub boundary: u64,
    pub local: u32,
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum SerializedFactValue {
    LocalNode(u32),
    CanonicalAst(SerializedAstId),
    Sym(u32),
    Type(u32),
    Int(i64),
    Str(u32),
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SerializedFactSlice {
    pub predicate: u64,
    pub row_count: u32,
    pub values: Vec<SerializedFactValue>,
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BlockFactSliceEntry {
    pub boundary_id: u64,
    /// Indices of this block's dependencies in `transitive_sccs`. A transitive change invalidates
    /// only blocks that depend on the changed component.
    pub dep_scc_indices: Vec<u16>,
    pub slice: SerializedFactSlice,
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FileFactSlicePack {
    pub transitive_sccs: Vec<(String, [u8; 32])>,
    pub blocks: Vec<BlockFactSliceEntry>,
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SerializedSccInterface {
    pub key_units: Vec<String>,
    pub modules: Vec<crate::portable::Module>,
    pub iterations: u32,
    pub converged: bool,
    pub interface_digest: [u8; 32],
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum SerializedTypeTerm {
    Dynamic,
    TypeParam(u32),
    Nominal { type_decl: u32, args: Vec<u32> },
    Wrapper { kind: u8, inner: u32 },
    Callable { params: Vec<u32>, ret: u32 },
    Union(Vec<u32>),
}

impl SerializedTypeTerm {
    pub fn intern_from_type_term(t: &TypeTerm, arena: &mut Vec<SerializedTypeTerm>) -> u32 {
        let node = match t {
            TypeTerm::Dynamic => Self::Dynamic,
            TypeTerm::TypeParam(d) => Self::TypeParam(d.0),
            TypeTerm::Nominal { type_decl, args } => Self::Nominal {
                type_decl: type_decl.0,
                args: args
                    .iter()
                    .map(|a| Self::intern_from_type_term(a, arena))
                    .collect(),
            },
            TypeTerm::Wrapper { kind, inner } => Self::Wrapper {
                kind: match kind {
                    WrapperKind::Ptr => 0,
                    WrapperKind::Ref => 1,
                    WrapperKind::Optional => 2,
                },
                inner: Self::intern_from_type_term(inner, arena),
            },
            TypeTerm::Callable { params, ret } => Self::Callable {
                params: params
                    .iter()
                    .map(|p| Self::intern_from_type_term(p, arena))
                    .collect(),
                ret: Self::intern_from_type_term(ret, arena),
            },
            TypeTerm::Union(elems) => Self::Union(
                elems
                    .iter()
                    .map(|e| Self::intern_from_type_term(e, arena))
                    .collect(),
            ),
        };
        let idx = arena.len() as u32;
        arena.push(node);
        idx
    }

    pub fn decode_from_arena(idx: u32, arena: &[SerializedTypeTerm]) -> TypeTerm {
        let Some(node) = arena.get(idx as usize) else {
            return TypeTerm::Dynamic;
        };
        match node {
            Self::Dynamic => TypeTerm::Dynamic,
            Self::TypeParam(d) => TypeTerm::TypeParam(DeclId(*d)),
            Self::Nominal { type_decl, args } => TypeTerm::Nominal {
                type_decl: DeclId(*type_decl),
                args: args
                    .iter()
                    .map(|&a| Self::decode_from_arena(a, arena))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            },
            Self::Wrapper { kind, inner } => TypeTerm::Wrapper {
                kind: match kind {
                    0 => WrapperKind::Ptr,
                    1 => WrapperKind::Ref,
                    _ => WrapperKind::Optional,
                },
                inner: Box::new(Self::decode_from_arena(*inner, arena)),
            },
            Self::Callable { params, ret } => TypeTerm::Callable {
                params: params
                    .iter()
                    .map(|&p| Self::decode_from_arena(p, arena))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
                ret: Box::new(Self::decode_from_arena(*ret, arena)),
            },
            Self::Union(elems) => TypeTerm::Union(
                elems
                    .iter()
                    .map(|&e| Self::decode_from_arena(e, arena))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            ),
        }
    }
}

/// A cached artifact with the file, unit, string and type tables needed to relocate its payload.
#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CachedArtifactEnvelope<T> {
    pub local_files: Vec<String>,
    pub local_units: Vec<String>,
    pub local_strings: Vec<String>,
    pub local_type_terms: Vec<SerializedTypeTerm>,
    pub type_declarations: Vec<(String, u64, u32)>,
    pub payload: T,
}

/// In-memory fact slices for one file, sorted by `BoundaryId` for logarithmic lookup.
#[derive(Clone, Debug)]
pub struct HydratedFileFactPack {
    pub transitive_sccs: Box<[(CanonicalUnitKey, Digest32)]>,
    pub blocks: Box<[(BoundaryId, Box<[u16]>, Arc<SessionAgnosticFactSlice>)]>,
}

impl HydratedFileFactPack {
    /// Looks up a block and verifies only the SCC digests listed in its `dep_scc_indices`.
    pub fn get_validated_block<F>(
        &self,
        boundary_id: BoundaryId,
        mut current_scc_hash: F,
    ) -> Option<Arc<SessionAgnosticFactSlice>>
    where
        F: FnMut(&CanonicalUnitKey) -> Option<Digest32>,
    {
        let idx = self
            .blocks
            .binary_search_by_key(&boundary_id, |(bid, _, _)| *bid)
            .ok()?;
        let (_, dep_indices, slice) = &self.blocks[idx];
        for &si in dep_indices.iter() {
            let (unit_key, expected) = self.transitive_sccs.get(si as usize)?;
            if current_scc_hash(unit_key).as_ref() != Some(expected) {
                return None;
            }
        }
        Some(slice.clone())
    }

    pub fn validate_block<F>(&self, boundary_id: BoundaryId, current_scc_hash: F) -> bool
    where
        F: FnMut(&CanonicalUnitKey) -> Option<Digest32>,
    {
        self.get_validated_block(boundary_id, current_scc_hash)
            .is_some()
    }
}

/// Packs session-independent fact slices into a `CachedArtifactEnvelope<FileFactSlicePack>` that
/// can be loaded in another process. A reference with no registered language
/// or VFS path cannot be relocated and makes the slice uncacheable.
pub fn pack_fact_slice_envelope<T>(
    vfs: &VfsSnapshot,
    languages: &lignin_base::LanguageRegistry<T>,
    interner: &ConcurrentInterner,
    type_interner: &TypeInterner,
    transitive_sccs: &[(CanonicalUnitKey, Digest32)],
    blocks: &[(BoundaryId, Vec<u16>, Arc<SessionAgnosticFactSlice>)],
) -> Option<CachedArtifactEnvelope<FileFactSlicePack>> {
    let mut file_map: BTreeMap<String, u32> = BTreeMap::new();
    let mut local_files: Vec<String> = Vec::new();
    let mut str_map: BTreeMap<String, u32> = BTreeMap::new();
    let mut local_strings: Vec<String> = Vec::new();
    let mut type_map: BTreeMap<u32, u32> = BTreeMap::new();
    let mut local_type_terms: Vec<SerializedTypeTerm> = Vec::new();

    let mut intern_file = |fid: lignin_base::FileId| -> Option<u32> {
        let path = vfs.entry(fid)?.path.as_str();
        if path.is_empty() {
            return None;
        }
        let index = file_map.entry(path.to_owned()).or_insert_with(|| {
            let i = local_files.len() as u32;
            local_files.push(path.to_owned());
            i
        });
        Some(*index)
    };
    let mut intern_str = |s: &str| -> u32 {
        if let Some(&i) = str_map.get(s) {
            i
        } else {
            let i = local_strings.len() as u32;
            local_strings.push(s.to_string());
            str_map.insert(s.to_string(), i);
            i
        }
    };
    let mut intern_type = |tid: lignin_base::TypeTermId| -> u32 {
        if let Some(&i) = type_map.get(&tid.0) {
            i
        } else {
            let term = type_interner.term(tid).unwrap_or(TypeTerm::Dynamic);
            let i = SerializedTypeTerm::intern_from_type_term(&term, &mut local_type_terms);
            type_map.insert(tid.0, i);
            i
        }
    };

    let mut ser_blocks: Vec<BlockFactSliceEntry> = Vec::with_capacity(blocks.len());
    for (bid, deps, slice) in blocks {
        let mut vals = Vec::with_capacity(slice.rows.values().len());
        for v in slice.rows.values() {
            vals.push(match v {
                SessionAgnosticValue::LocalNode(ln) => SerializedFactValue::LocalNode(ln.0),
                SessionAgnosticValue::CanonicalAst(cid) => {
                    SerializedFactValue::CanonicalAst(SerializedAstId {
                        local_file: match languages.builtin_key(cid.file) {
                            Some(key) => SerializedFile::Builtins(intern_str(key.as_str())),
                            None => SerializedFile::Local(intern_file(cid.file)?),
                        },
                        boundary: cid.boundary.0,
                        local: cid.local.0,
                    })
                }
                SessionAgnosticValue::Sym(sym) => {
                    let resolved = interner.resolve(*sym);
                    SerializedFactValue::Sym(intern_str(&resolved))
                }
                SessionAgnosticValue::Type(tid) => SerializedFactValue::Type(intern_type(*tid)),
                SessionAgnosticValue::Int(i) => SerializedFactValue::Int(*i),
                SessionAgnosticValue::Str(s) => SerializedFactValue::Str(intern_str(s)),
            });
        }
        ser_blocks.push(BlockFactSliceEntry {
            boundary_id: bid.0,
            dep_scc_indices: deps.clone(),
            slice: SerializedFactSlice {
                predicate: slice.predicate.0,
                row_count: u32::try_from(slice.rows.len()).expect("too many rows in block"),
                values: vals,
            },
        });
    }
    ser_blocks.sort_by_key(|b| b.boundary_id);

    let local_units: Vec<String> = transitive_sccs
        .iter()
        .map(|(u, _)| u.0.to_string())
        .collect();
    let ser_sccs = transitive_sccs
        .iter()
        .map(|(u, d)| (u.0.to_string(), d.0))
        .collect();

    let mut type_declarations = Vec::new();
    let mut canonical = BTreeMap::new();
    for term in &mut local_type_terms {
        if let SerializedTypeTerm::Nominal { type_decl: d, .. } | SerializedTypeTerm::TypeParam(d) =
            term
            && let Some(key) = type_interner.declaration_key(DeclId(*d))
        {
            *d = *canonical.entry(*d).or_insert_with(|| {
                let local = 0x8000_0000 | type_declarations.len() as u32;
                type_declarations.push((key.0.0, key.1.0, key.2.0));
                local
            });
        }
    }
    Some(CachedArtifactEnvelope {
        type_declarations,
        local_files,
        local_units,
        local_strings,
        local_type_terms,
        payload: FileFactSlicePack {
            transitive_sccs: ser_sccs,
            blocks: ser_blocks,
        },
    })
}

/// Relocates archived facts in one pass using the current VFS, string interner and type interner.
pub fn relocate_fact_slice_envelope<T>(
    env: &CachedArtifactEnvelope<FileFactSlicePack>,
    vfs: &VfsSnapshot,
    languages: &lignin_base::LanguageRegistry<T>,
    interner: &ConcurrentInterner,
    type_interner: &TypeInterner,
) -> Option<HydratedFileFactPack> {
    // 1. Map paths to current file IDs. A missing path is a cache miss.
    let mut file_remap = Vec::with_capacity(env.local_files.len());
    for p in &env.local_files {
        let fid = vfs.file_id(&VfsPath::new(p))?;
        file_remap.push(fid);
    }
    // 2. Intern the local strings and build the symbol and fact string mappings.
    let mut sym_remap = Vec::with_capacity(env.local_strings.len());
    let mut str_remap: Vec<lignin_ql::FactString> = Vec::with_capacity(env.local_strings.len());
    for s in &env.local_strings {
        sym_remap.push(interner.intern(s));
        str_remap.push(s.clone().into());
    }
    // 3. Intern local type terms to obtain current `TypeTermId` values.
    let mut type_remap = Vec::with_capacity(env.local_type_terms.len());
    let mut terms = env.local_type_terms.clone();
    for term in &mut terms {
        if let SerializedTypeTerm::Nominal { type_decl: d, .. } | SerializedTypeTerm::TypeParam(d) =
            term
            && *d >= 0x8000_0000
        {
            let (unit, bid, local) = env.type_declarations.get((*d & 0x7fff_ffff) as usize)?;
            *d = type_interner
                .declaration((
                    lignin_base::CanonicalUnitKey(unit.clone()),
                    BoundaryId(*bid),
                    LocalNodeIndex(*local),
                ))
                .0;
        }
    }
    for i in 0..terms.len() as u32 {
        type_remap.push(type_interner.intern(SerializedTypeTerm::decode_from_arena(i, &terms)));
    }

    // 4. Relocate all block slices in a single pass.
    let transitive_sccs: Box<[(CanonicalUnitKey, Digest32)]> = env
        .payload
        .transitive_sccs
        .iter()
        .map(|(u, d)| (CanonicalUnitKey(u.clone().into_boxed_str()), Digest32(*d)))
        .collect::<Vec<_>>()
        .into_boxed_slice();

    let mut blocks = Vec::with_capacity(env.payload.blocks.len());
    for entry in &env.payload.blocks {
        let mut vals = Vec::with_capacity(entry.slice.values.len());
        for v in &entry.slice.values {
            let relocated = match v {
                SerializedFactValue::LocalNode(ln) => {
                    SessionAgnosticValue::LocalNode(LocalNodeIndex(*ln))
                }
                SerializedFactValue::CanonicalAst(sast) => {
                    let fid = match sast.local_file {
                        SerializedFile::Builtins(id) => {
                            languages.builtin_file(env.local_strings.get(id as usize)?)?
                        }
                        SerializedFile::Local(i) => *file_remap.get(i as usize)?,
                    };
                    SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                        fid,
                        BoundaryId(sast.boundary),
                        LocalNodeIndex(sast.local),
                    ))
                }
                SerializedFactValue::Sym(si) => {
                    let &sym = sym_remap.get(*si as usize)?;
                    SessionAgnosticValue::Sym(sym)
                }
                SerializedFactValue::Type(ti) => {
                    let &tid = type_remap.get(*ti as usize)?;
                    SessionAgnosticValue::Type(tid)
                }
                SerializedFactValue::Int(i) => SessionAgnosticValue::Int(*i),
                SerializedFactValue::Str(si) => {
                    let s = str_remap.get(*si as usize)?;
                    SessionAgnosticValue::Str(s.clone())
                }
            };
            vals.push(relocated);
        }
        blocks.push((
            BoundaryId(entry.boundary_id),
            entry.dep_scc_indices.clone().into_boxed_slice(),
            Arc::new(SessionAgnosticFactSlice {
                predicate: CanonicalPredicateKey(entry.slice.predicate),
                rows: FactRows::from_flat(entry.slice.row_count as usize, vals)?,
            }),
        ));
    }
    blocks.sort_by_key(|(bid, _, _)| *bid);

    Some(HydratedFileFactPack {
        transitive_sccs,
        blocks: blocks.into_boxed_slice(),
    })
}

/// An LRU cache of relocated files. The first request relocates the file and subsequent requests
/// find blocks by binary search.
pub struct HydratedPackCache {
    max_entries: usize,
    inner: Mutex<HydratedPackState>,
}

struct HydratedPackState {
    clock: u64,
    map: BTreeMap<[u8; 32], (u64, Arc<HydratedFileFactPack>)>,
}

impl Default for HydratedPackCache {
    fn default() -> Self {
        Self::new(256)
    }
}

impl HydratedPackCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            inner: Mutex::new(HydratedPackState {
                clock: 0,
                map: BTreeMap::new(),
            }),
        }
    }

    pub fn get(&self, pack_key: &[u8; 32]) -> Option<Arc<HydratedFileFactPack>> {
        let mut st = self.inner.lock();
        st.clock += 1;
        let seq = st.clock;
        if let Some((last, pack)) = st.map.get_mut(pack_key) {
            *last = seq;
            return Some(pack.clone());
        }
        None
    }

    pub fn insert(&self, pack_key: [u8; 32], pack: Arc<HydratedFileFactPack>) {
        let mut st = self.inner.lock();
        st.clock += 1;
        let seq = st.clock;
        st.map.insert(pack_key, (seq, pack));
        while st.map.len() > self.max_entries {
            let victim = st
                .map
                .iter()
                .min_by_key(|(_, (last, _))| *last)
                .map(|(&k, _)| k);
            if let Some(vk) = victim {
                st.map.remove(&vk);
            } else {
                break;
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub struct DiskCache {
    db: Database,
}

#[cfg(target_arch = "wasm32")]
#[derive(Default)]
pub struct DiskCache {
    l1_core: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
    l1_slice: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
    l2_scc: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
    l2_body: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
}

#[cfg(target_arch = "wasm32")]
impl DiskCache {
    pub fn open(_path: &Path) -> Result<Self, std::io::Error> {
        Ok(Self::default())
    }
    pub fn put_l1_header(
        &self,
        key: L1CoreKey,
        header: &L1FileHeader,
    ) -> Result<(), std::io::Error> {
        let vb = rkyv::to_bytes::<rkyv::rancor::Error>(header).expect("rkyv encode L1FileHeader");
        self.l1_core
            .lock()
            .insert(key.to_bytes().to_vec(), vb.to_vec());
        Ok(())
    }
    pub fn put_l1_headers_batch(
        &self,
        items: &[(L1CoreKey, L1FileHeader)],
    ) -> Result<(), std::io::Error> {
        let mut g = self.l1_core.lock();
        for (k, h) in items {
            let vb = rkyv::to_bytes::<rkyv::rancor::Error>(h).expect("rkyv encode L1FileHeader");
            g.insert(k.to_bytes().to_vec(), vb.to_vec());
        }
        Ok(())
    }
    pub fn get_l1_header(&self, key: L1CoreKey) -> Result<Option<L1FileHeader>, std::io::Error> {
        Ok(self
            .l1_core
            .lock()
            .get(key.to_bytes().as_slice())
            .and_then(|v| decode_rkyv(v)))
    }
    pub fn put_l1_fact_pack(
        &self,
        key: L1FactSliceKey,
        env: &CachedArtifactEnvelope<FileFactSlicePack>,
    ) -> Result<(), std::io::Error> {
        let vb = rkyv::to_bytes::<rkyv::rancor::Error>(env).expect("rkyv encode");
        self.l1_slice
            .lock()
            .insert(key.to_bytes().to_vec(), vb.to_vec());
        Ok(())
    }
    pub fn put_l1_packs(
        &self,
        items: &[(L1FactSliceKey, CachedArtifactEnvelope<FileFactSlicePack>)],
    ) -> Result<(), std::io::Error> {
        for (key, env) in items {
            self.put_l1_fact_pack(*key, env)?;
        }
        Ok(())
    }
    pub fn get_l1_fact_pack(
        &self,
        key: L1FactSliceKey,
    ) -> Result<Option<CachedArtifactEnvelope<FileFactSlicePack>>, std::io::Error> {
        Ok(self
            .l1_slice
            .lock()
            .get(key.to_bytes().as_slice())
            .and_then(|v| decode_rkyv(v)))
    }
    pub fn put_l2_scc_interface(
        &self,
        key: L2SccInterfaceKey,
        iface: &SerializedSccInterface,
    ) -> Result<(), std::io::Error> {
        let vb = rkyv::to_bytes::<rkyv::rancor::Error>(iface).expect("rkyv encode");
        self.l2_scc
            .lock()
            .insert(key.to_bytes().to_vec(), vb.to_vec());
        Ok(())
    }
    pub fn get_l2_scc_interface(
        &self,
        key: L2SccInterfaceKey,
    ) -> Result<Option<SerializedSccInterface>, std::io::Error> {
        Ok(self
            .l2_scc
            .lock()
            .get(key.to_bytes().as_slice())
            .and_then(|v| decode_rkyv(v)))
    }
    pub fn put_l2_body_fact_pack(
        &self,
        key: L2BodyFactsKey,
        env: &CachedArtifactEnvelope<FileFactSlicePack>,
    ) -> Result<(), std::io::Error> {
        let vb = rkyv::to_bytes::<rkyv::rancor::Error>(env).expect("rkyv encode");
        self.l2_body
            .lock()
            .insert(key.to_bytes().to_vec(), vb.to_vec());
        Ok(())
    }
    pub fn put_l2_packs(
        &self,
        items: &[(L2BodyFactsKey, CachedArtifactEnvelope<FileFactSlicePack>)],
    ) -> Result<(), std::io::Error> {
        for (key, env) in items {
            self.put_l2_body_fact_pack(*key, env)?;
        }
        Ok(())
    }
    pub fn get_l2_body_fact_pack(
        &self,
        key: L2BodyFactsKey,
    ) -> Result<Option<CachedArtifactEnvelope<FileFactSlicePack>>, std::io::Error> {
        Ok(self
            .l2_body
            .lock()
            .get(key.to_bytes().as_slice())
            .and_then(|v| decode_rkyv(v)))
    }
}

fn decode_rkyv<T>(bytes: &[u8]) -> Option<T>
where
    T: Archive,
    T::Archived: for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>
        + Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    let mut aligned = rkyv::util::AlignedVec::<16>::new();
    aligned.extend_from_slice(bytes);
    rkyv::from_bytes::<T, rkyv::rancor::Error>(&aligned).ok()
}

impl DiskCache {
    /// Opens a shared workspace cache, preserving OS error codes for tools and bindings.
    pub fn open_shared(path: &Path) -> std::io::Result<Arc<Self>> {
        let cache = Self::open(path);
        #[cfg(not(target_arch = "wasm32"))]
        let cache = cache.map_err(cache_io_error);
        cache.map(Arc::new)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn cache_io_error(error: redb::Error) -> std::io::Error {
    match error {
        redb::Error::Io(error) => error,
        other => std::io::Error::other(other),
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl DiskCache {
    pub fn open(path: &Path) -> Result<Self, redb::Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // The workspace already retains decoded facts and live relation indexes.
        let db = Database::builder()
            .set_cache_size(64 * 1024 * 1024)
            .create(path)?;
        let write_txn = db.begin_write()?;
        {
            write_txn.open_table(L1_CORE_TABLE)?;
            write_txn.open_table(L1_SLICE_TABLE)?;
            write_txn.open_table(L2_SCC_TABLE)?;
            write_txn.open_table(L2_BODY_TABLE)?;
            #[cfg(feature = "jit")]
            write_txn.open_table(GRAMMAR_TABLE)?;
        }
        write_txn.commit()?;
        Ok(Self { db })
    }

    #[cfg(feature = "jit")]
    pub(crate) fn get_grammar(&self, key: &[u8]) -> Option<CachedGrammar> {
        let txn = self.db.begin_read().ok()?;
        let table = txn.open_table(GRAMMAR_TABLE).ok()?;
        let guard = table.get(key).ok()??;
        let (checksum, body) = guard.value().split_at_checked(32)?;
        if checksum != blake3::hash(body).as_bytes() {
            return None;
        }
        decode_rkyv(body)
    }

    #[cfg(feature = "jit")]
    pub(crate) fn put_grammar(
        &self,
        key: &[u8],
        grammar: &CachedGrammar,
    ) -> Result<(), redb::Error> {
        let body = rkyv::to_bytes::<rkyv::rancor::Error>(grammar).expect("serializable grammar");
        let mut bytes = blake3::hash(&body).as_bytes().to_vec();
        bytes.extend_from_slice(&body);
        let txn = self.db.begin_write()?;
        txn.open_table(GRAMMAR_TABLE)?
            .insert(key, bytes.as_slice())?;
        txn.commit()?;
        Ok(())
    }

    pub fn put_l1_header(&self, key: L1CoreKey, header: &L1FileHeader) -> Result<(), redb::Error> {
        let kb = key.to_bytes();
        let vb = rkyv::to_bytes::<rkyv::rancor::Error>(header).expect("rkyv encode L1FileHeader");
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(L1_CORE_TABLE)?;
            tbl.insert(kb.as_slice(), vb.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Writes a batch of `L1FileHeader` records in one transaction to avoid an `fsync` per file.
    pub fn put_l1_headers_batch(
        &self,
        items: &[(L1CoreKey, L1FileHeader)],
    ) -> Result<(), redb::Error> {
        if items.is_empty() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(L1_CORE_TABLE)?;
            for (key, header) in items {
                let kb = key.to_bytes();
                let vb = rkyv::to_bytes::<rkyv::rancor::Error>(header)
                    .expect("rkyv encode L1FileHeader");
                tbl.insert(kb.as_slice(), vb.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_l1_header(&self, key: L1CoreKey) -> Result<Option<L1FileHeader>, redb::Error> {
        let kb = key.to_bytes();
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(L1_CORE_TABLE)?;
        Ok(tbl.get(kb.as_slice())?.and_then(|g| decode_rkyv(g.value())))
    }

    fn put_packs<'a, const N: usize>(
        &self,
        table: TableDefinition<&[u8], &[u8]>,
        items: impl ExactSizeIterator<Item = ([u8; N], &'a CachedArtifactEnvelope<FileFactSlicePack>)>,
    ) -> Result<(), redb::Error> {
        if items.len() == 0 {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(table)?;
            for (key, env) in items {
                let bytes =
                    rkyv::to_bytes::<rkyv::rancor::Error>(env).expect("rkyv encode fact pack");
                table.insert(key.as_slice(), bytes.as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }
    pub fn put_l1_fact_pack(
        &self,
        key: L1FactSliceKey,
        env: &CachedArtifactEnvelope<FileFactSlicePack>,
    ) -> Result<(), redb::Error> {
        self.put_packs(L1_SLICE_TABLE, std::iter::once((key.to_bytes(), env)))
    }

    pub fn put_l1_packs(
        &self,
        items: &[(L1FactSliceKey, CachedArtifactEnvelope<FileFactSlicePack>)],
    ) -> Result<(), redb::Error> {
        self.put_packs(
            L1_SLICE_TABLE,
            items.iter().map(|(key, env)| (key.to_bytes(), env)),
        )
    }

    pub fn get_l1_fact_pack(
        &self,
        key: L1FactSliceKey,
    ) -> Result<Option<CachedArtifactEnvelope<FileFactSlicePack>>, redb::Error> {
        let kb = key.to_bytes();
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(L1_SLICE_TABLE)?;
        Ok(tbl.get(kb.as_slice())?.and_then(|g| decode_rkyv(g.value())))
    }

    pub fn put_l2_scc_interface(
        &self,
        key: L2SccInterfaceKey,
        iface: &SerializedSccInterface,
    ) -> Result<(), redb::Error> {
        let kb = key.to_bytes();
        let vb = rkyv::to_bytes::<rkyv::rancor::Error>(iface).expect("rkyv encode L2 SCC iface");
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(L2_SCC_TABLE)?;
            tbl.insert(kb.as_slice(), vb.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_l2_scc_interface(
        &self,
        key: L2SccInterfaceKey,
    ) -> Result<Option<SerializedSccInterface>, redb::Error> {
        let kb = key.to_bytes();
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(L2_SCC_TABLE)?;
        Ok(tbl.get(kb.as_slice())?.and_then(|g| decode_rkyv(g.value())))
    }

    pub fn put_l2_body_fact_pack(
        &self,
        key: L2BodyFactsKey,
        env: &CachedArtifactEnvelope<FileFactSlicePack>,
    ) -> Result<(), redb::Error> {
        self.put_packs(L2_BODY_TABLE, std::iter::once((key.to_bytes(), env)))
    }
    pub fn put_l2_packs(
        &self,
        items: &[(L2BodyFactsKey, CachedArtifactEnvelope<FileFactSlicePack>)],
    ) -> Result<(), redb::Error> {
        self.put_packs(
            L2_BODY_TABLE,
            items.iter().map(|(key, env)| (key.to_bytes(), env)),
        )
    }

    pub fn get_l2_body_fact_pack(
        &self,
        key: L2BodyFactsKey,
    ) -> Result<Option<CachedArtifactEnvelope<FileFactSlicePack>>, redb::Error> {
        let kb = key.to_bytes();
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(L2_BODY_TABLE)?;
        Ok(tbl.get(kb.as_slice())?.and_then(|g| decode_rkyv(g.value())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{RootKind, Vfs};
    use lignin_base::{FileId, LanguageKey, LanguageRegistry};
    use smallvec::smallvec;

    #[test]
    fn redb_rkyv_all_four_tables_and_relocation() {
        let dir = std::env::temp_dir().join("lignin_test_cache_rkyv");
        let path = dir.join("cache.redb");
        let _ = std::fs::remove_file(&path);
        let cache = DiskCache::open(&path).unwrap();

        let a = LanguageKey::frontend("a");
        let b = LanguageKey::plugin("b");
        let mut languages = LanguageRegistry::default();
        let a1 = languages.register(a.clone(), &[], ()).unwrap();
        let b1 = languages.register(b.clone(), &[], ()).unwrap();
        let key = L1CoreKey {
            language_digest: a.digest(),
            lignin_version: 1,
            grammar_digest: Digest32([1; 32]),
            syntax_target_hash: 0,
            file_content_hash: Digest32([2; 32]),
        };
        let hdr = L1FileHeader {
            signatures: Vec::new(),
            imports: vec![],
            diagnostics: vec![],
            skeleton_digest: [3; 16],
            interface_digest: [4; 32],
            exports: vec![],
            boundaries: vec![L1BoundaryMeta::new(
                BoundaryId(42),
                RuleId(7),
                StructuralDigest128([4; 16]),
                false,
            )],
        };
        cache.put_l1_header(key, &hdr).unwrap();
        assert_eq!(cache.get_l1_header(key).unwrap(), Some(hdr));

        // Relocate across two workspaces with reversed FileId order
        let mut vfs1 = Vfs::new();
        let fa1 = vfs1.set_file_str(VfsPath::new("a.go"), RootKind::Workspace, "package a");
        let _fb1 = vfs1.set_file_str(VfsPath::new("b.go"), RootKind::Workspace, "package b");
        let snap1 = vfs1.snapshot();
        let interner1 = ConcurrentInterner::new();
        let sym1 = interner1.intern("hello");
        let types1 = TypeInterner::new();

        let unit_c = CanonicalUnitKey("pkg.c".into());
        let old_c = Digest32([9; 32]);
        let new_c = Digest32([10; 32]);
        let pred = CanonicalPredicateKey::compute("std", "node_kind", 2, 1);
        let slice_b1 = Arc::new(SessionAgnosticFactSlice {
            predicate: pred,
            rows: vec![SessionAgnosticRow(smallvec![
                SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                    fa1,
                    BoundaryId(1),
                    LocalNodeIndex(5),
                )),
                SessionAgnosticValue::Sym(sym1),
                SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                    FileId::builtins(a1),
                    BoundaryId::ROOT,
                    LocalNodeIndex(5)
                )),
                SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                    FileId::builtins(b1),
                    BoundaryId::ROOT,
                    LocalNodeIndex(5)
                )),
            ])]
            .into(),
        });
        let slice_b2 = Arc::new(SessionAgnosticFactSlice {
            predicate: pred,
            rows: Default::default(),
        });
        let unknown = LanguageRegistry::<()>::default();
        assert!(
            pack_fact_slice_envelope(
                &snap1,
                &unknown,
                &interner1,
                &types1,
                &[],
                &[(BoundaryId(1), vec![], slice_b1.clone())],
            )
            .is_none()
        );

        let env = pack_fact_slice_envelope(
            &snap1,
            &languages,
            &interner1,
            &types1,
            &[(unit_c.clone(), old_c)],
            &[
                (BoundaryId(1), vec![0], slice_b1),
                (BoundaryId(2), vec![], slice_b2),
            ],
        )
        .unwrap();
        let l2_key = L2BodyFactsKey {
            file_l1_core_hash: key.hash32(),
            own_scc_interface_hash: Digest32([0; 32]),
            body_imported_interfaces_hash: Digest32([0; 32]),
            unit_layout_hash: 0,
            tier_b_plugin_digest: Digest32([0; 32]),
            macro_context_hash: Digest32([0; 32]),
            predicate_key: pred,
        };
        cache.put_l2_body_fact_pack(l2_key, &env).unwrap();

        let got_env = cache.get_l2_body_fact_pack(l2_key).unwrap().unwrap();
        let mut vfs2 = Vfs::new();
        let _fb2 = vfs2.set_file_str(VfsPath::new("b.go"), RootKind::Workspace, "package b");
        let fa2 = vfs2.set_file_str(VfsPath::new("a.go"), RootKind::Workspace, "package a");
        assert_ne!(fa1, fa2);
        let snap2 = vfs2.snapshot();
        let interner2 = ConcurrentInterner::new();
        let _dummy = interner2.intern("other");
        let mut other = LanguageRegistry::default();
        let b2 = other.register(b, &[], ()).unwrap();
        // The old first slot now resolves to b. Unknown a must be a cache miss.
        assert_eq!(a1, b2);
        assert!(
            relocate_fact_slice_envelope(&got_env, &snap2, &other, &interner2, &types1).is_none()
        );
        let a2 = other.register(a, &[], ()).unwrap();
        assert_ne!(a1, a2);
        let relocated =
            relocate_fact_slice_envelope(&got_env, &snap2, &other, &interner2, &types1).unwrap();

        // Block 1 invalidated when C changes; Block 2 unaffected!
        assert!(!relocated.validate_block(BoundaryId(1), |u| (u == &unit_c).then_some(new_c)));
        assert!(relocated.validate_block(BoundaryId(2), |u| (u == &unit_c).then_some(new_c)));
        let valid_b1 = relocated
            .get_validated_block(BoundaryId(1), |u| (u == &unit_c).then_some(old_c))
            .unwrap();
        match &valid_b1.rows.iter().next().unwrap()[0] {
            SessionAgnosticValue::CanonicalAst(cid) => assert_eq!(cid.file, fa2),
            other => panic!("unexpected value: {other:?}"),
        }
        for (i, file) in [FileId::builtins(a2), FileId::builtins(b2)]
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                valid_b1.rows.iter().next().unwrap()[i + 2],
                SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                    file,
                    BoundaryId::ROOT,
                    LocalNodeIndex(5)
                ))
            );
        }
        match &valid_b1.rows.iter().next().unwrap()[1] {
            SessionAgnosticValue::Sym(s) => assert_eq!(interner2.resolve(*s).as_ref(), "hello"),
            other => panic!("unexpected value: {other:?}"),
        }

        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
