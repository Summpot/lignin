//! Incremental Salsa database with Layer 1 inputs, tracked queries in Layers 2a through 4 and
//! cooperative cancellation.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arc_swap::ArcSwap;
use lignin_base::{
    BoundaryId, CanonicalPredicateKey, ConcurrentInterner, Digest32, FileId, LanguageId,
    StructuralDigest128, UnitId,
};
use lignin_ql::{
    FactProjector, RematerializeError, SessionAgnosticFactSink, SessionAgnosticFactSlice,
};
use lignin_sem::{
    BodyCfg, BodyScopeGraph, BoundaryInterfaceSummary, CfgSyntaxKinds, MacroExpansionHook,
    MemberResolutionHook, ModuleInterfaceGraph, PreprocessSourceHook, RawModuleInterface,
    ResolvedBody, ScopeGraph, SemanticBuildCtx, SemanticDriver, TypeReductionHook,
};
use lignin_std::SyntaxDriver;
use lignin_syntax::{GreenSubtree, LigninFileTree, LocalAstIdMap, RawImportSpec};

use crate::cache::{DiskCache, HydratedPackCache};
use crate::handle::{
    ArenaBudgetLru, EvictableAstIdMapHandle, EvictableBodySemHandle, EvictableGreenHandle,
    FileHandleRegistry,
};
use crate::project::{ImportRequest, ImportResolution, WorkspaceLayout};
use crate::scc::{CanonicalSccKey, SccInterfaceResult, condense_sccs};
use crate::vfs::VfsSnapshot;

/// Block metadata in the top-level skeleton. Body lengths and hashes stay local to each block.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkeletonBoundaryMeta {
    pub boundary_id: BoundaryId,
    /// True when the grammar flags a member write that may change the interface.
    pub has_member_write: bool,
}

#[derive(Clone)]
pub struct LanguageBundle {
    pub syntax: Arc<dyn SyntaxDriver>,
    pub semantic: Option<Arc<dyn SemanticDriver>>,
    pub facts: Option<Arc<dyn FactProjector>>,
    pub cfg_kinds: CfgSyntaxKinds,
    pub project: &'static dyn crate::ProjectLanguage,
    pub typing: Option<&'static dyn crate::typing::TypeLanguage>,
}

impl LanguageBundle {
    /// Register just the parser, e.g. for syntax-only workspace measurements.
    pub fn syntax_only<L: lignin_std::StaticSyntaxLanguage>() -> Self {
        Self {
            syntax: Arc::new(lignin_std::StaticSyntaxAdapter::<L>::default()),
            semantic: None,
            facts: None,
            cfg_kinds: Default::default(),
            project: &crate::SingleFileProject,
            typing: None,
        }
    }

    pub fn of<L: crate::StaticWorkspaceLanguage>() -> Self {
        let facts = L::fact_projector();
        Self {
            semantic: Some(Arc::new(lignin_sem::TableDrivenSemanticDriver::new(
                facts.tables.clone(),
                L::SCOPE,
                lignin_std::TokenText::Static(L::static_token_text),
            ))),
            facts: Some(Arc::new(facts)),
            cfg_kinds: L::cfg_kinds(),
            project: L::PROJECT,
            typing: L::TYPING,
            ..Self::syntax_only::<L>()
        }
    }
}

pub type WorkspaceLanguages = lignin_base::LanguageRegistry<Arc<LanguageBundle>>;

pub struct DbSharedState {
    pub vfs: ArcSwap<VfsSnapshot>,
    pub file_languages: parking_lot::RwLock<BTreeMap<FileId, LanguageId>>,
    pub types: Arc<lignin_sem::TypeInterner>,
    pub(crate) languages: ArcSwap<WorkspaceLanguages>,
    pub registry: Arc<FileHandleRegistry>,
    materialization: [parking_lot::Mutex<()>; 64],
    pub lru: Arc<ArenaBudgetLru>,
    pub interner: Arc<ConcurrentInterner>,
    pub disk_cache: parking_lot::RwLock<Option<Arc<DiskCache>>>,
    pub hydrated_cache: Arc<HydratedPackCache>,
    pub parse_counter: Arc<AtomicUsize>,
    /// Combined SHA-256 digest of Tier B plugins used in Layer 2 cache keys.
    pub tier_b_plugin_digest: parking_lot::RwLock<Digest32>,
    /// Tier B member resolution hooks.
    pub member_hooks: parking_lot::RwLock<Vec<Arc<dyn MemberResolutionHook>>>,
    pub type_hooks: parking_lot::RwLock<Vec<Arc<dyn TypeReductionHook>>>,
    pub macro_hooks: parking_lot::RwLock<Vec<Arc<dyn MacroExpansionHook>>>,
    pub preprocess_hooks: parking_lot::RwLock<Vec<Arc<dyn PreprocessSourceHook>>>,
}

impl DbSharedState {
    /// A consistent view of all registered frontends. Only the workspace can publish a new one.
    pub fn languages(&self) -> arc_swap::Guard<Arc<WorkspaceLanguages>> {
        self.languages.load()
    }

    pub(crate) fn project(&self, language: LanguageId) -> &'static dyn crate::ProjectLanguage {
        self.languages()[&language].project
    }

    pub(crate) fn resolve_import(
        &self,
        layout: &WorkspaceLayout,
        req: &ImportRequest<'_>,
    ) -> ImportResolution {
        let Some(origin) = layout.units.get(&req.origin_unit) else {
            return ImportResolution::Unresolved(crate::UnresolvedReason::NotFound);
        };
        layout.resolve_import(self.project(origin.language), req)
    }

    pub fn new(vfs: VfsSnapshot, lru_budget_bytes: usize) -> Self {
        Self {
            vfs: ArcSwap::from_pointee(vfs),
            file_languages: parking_lot::RwLock::new(BTreeMap::new()),
            types: Arc::new(lignin_sem::TypeInterner::new()),
            languages: ArcSwap::from_pointee(WorkspaceLanguages::default()),
            registry: Arc::new(FileHandleRegistry::new()),
            materialization: std::array::from_fn(|_| parking_lot::Mutex::new(())),
            lru: Arc::new(ArenaBudgetLru::new(lru_budget_bytes)),
            interner: Arc::new(ConcurrentInterner::new()),
            disk_cache: parking_lot::RwLock::new(None),
            hydrated_cache: Arc::new(HydratedPackCache::default()),
            parse_counter: Arc::new(AtomicUsize::new(0)),
            tier_b_plugin_digest: parking_lot::RwLock::new(Digest32([0u8; 32])),
            member_hooks: parking_lot::RwLock::new(Vec::new()),
            type_hooks: parking_lot::RwLock::new(Vec::new()),
            macro_hooks: parking_lot::RwLock::new(Vec::new()),
            preprocess_hooks: parking_lot::RwLock::new(Vec::new()),
        }
    }

    pub fn parse_count(&self) -> usize {
        self.parse_counter.load(Ordering::Relaxed)
    }

    pub fn reset_parse_count(&self) {
        self.parse_counter.store(0, Ordering::Relaxed);
    }
}

#[salsa::db]
pub trait LigninDb: salsa::Database {
    fn hook_control(&self) -> &lignin_sem::HookControl;
    fn shared(&self) -> &Arc<DbSharedState>;

    /// Reparses the file once after eviction and uses `FileHandleRegistry` to refill every
    /// matching handle in that file.
    fn rematerialize_file_coalesced(
        &self,
        file_id: FileId,
        target_boundary: BoundaryId,
        expected_digest: StructuralDigest128,
    ) -> Result<(GreenSubtree, LocalAstIdMap), RematerializeError>;
}

struct SnapshotInputs {
    vfs: VfsSnapshot,
    languages: BTreeMap<FileId, LanguageId>,
    trees: Arc<BTreeMap<FileId, LigninFileTree>>,
}

#[salsa::db]
pub struct LigninDatabase {
    control: std::sync::OnceLock<lignin_sem::HookControl>,
    storage: salsa::Storage<Self>,
    readers: Arc<()>,
    pinned: Option<Arc<SnapshotInputs>>,
    shared: Arc<DbSharedState>,
}

impl Clone for LigninDatabase {
    fn clone(&self) -> Self {
        Self {
            storage: self.storage.clone(),
            readers: self.readers.clone(),
            pinned: self.pinned.clone(),
            shared: self.shared.clone(),
            control: Default::default(),
        }
    }
}

impl LigninDatabase {
    pub(crate) fn snapshot(
        &self,
        vfs: VfsSnapshot,
        languages: &BTreeMap<FileId, LanguageId>,
        trees: Arc<BTreeMap<FileId, LigninFileTree>>,
    ) -> Self {
        let mut snapshot = self.clone();
        snapshot.pinned = Some(Arc::new(SnapshotInputs {
            vfs,
            languages: languages.clone(),
            trees,
        }));
        snapshot
    }

    pub(crate) fn has_readers(&self) -> bool {
        Arc::strong_count(&self.readers) > 1
    }

    pub fn new(shared: Arc<DbSharedState>) -> Self {
        Self {
            storage: salsa::Storage::default(),
            control: Default::default(),
            readers: Arc::new(()),
            pinned: None,
            shared,
        }
    }
}

#[salsa::db]
impl salsa::Database for LigninDatabase {}

#[salsa::db]
impl LigninDb for LigninDatabase {
    fn hook_control(&self) -> &lignin_sem::HookControl {
        self.control.get_or_init(|| {
            let token = salsa::Database::cancellation_token(self);
            let signal = token.clone();
            lignin_sem::HookControl::new(move || token.is_cancelled(), move || signal.cancel())
        })
    }

    fn shared(&self) -> &Arc<DbSharedState> {
        &self.shared
    }

    fn rematerialize_file_coalesced(
        &self,
        file_id: FileId,
        target_boundary: BoundaryId,
        expected_digest: StructuralDigest128,
    ) -> Result<(GreenSubtree, LocalAstIdMap), RematerializeError> {
        let current = self.shared.vfs.load_full();
        let (vfs, lang_id) = match &self.pinned {
            Some(snapshot) => {
                if let Some(tree) = snapshot.trees.get(&file_id) {
                    let block = if target_boundary == BoundaryId::ROOT {
                        Some((&tree.erased_skeleton, &tree.skeleton_ast_ids))
                    } else {
                        tree.boundaries
                            .find_by_id(target_boundary)
                            .map(|b| (&b.subtree, &b.ast_ids))
                    };
                    if let Some((sub, ids)) = block
                        && sub.arena.structural_digest == expected_digest
                    {
                        return Ok((sub.clone(), ids.as_ref().clone()));
                    }
                }
                (&snapshot.vfs, snapshot.languages.get(&file_id).copied())
            }
            None => (
                &*current,
                self.shared.file_languages.read().get(&file_id).copied(),
            ),
        };
        let text = vfs.load_analysis_text(file_id)?;
        let lang_id = lang_id.ok_or_else(|| {
            RematerializeError::IoError(format!("unknown language for {file_id:?}").into())
        })?;
        let bundle = self
            .shared
            .languages()
            .get(&lang_id)
            .cloned()
            .ok_or_else(|| {
                RematerializeError::IoError(
                    format!("language {lang_id:?} not registered for rematerialize").into(),
                )
            })?;

        self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
        let tree = if vfs.entry(file_id).is_some_and(|entry| entry.interface_only) {
            bundle.syntax.parse_interface(&text)
        } else {
            bundle.syntax.parse_file(&text, None)
        };

        // Collect the root and all boundary blocks for a single pass over the file's handles.
        let mut rebuilt: Vec<(BoundaryId, GreenSubtree, LocalAstIdMap)> =
            Vec::with_capacity(1 + tree.boundaries.entries.len());
        let root_ids = (*tree.skeleton_ast_ids).clone();
        rebuilt.push((BoundaryId::ROOT, tree.erased_skeleton.clone(), root_ids));
        for be in tree.boundaries.entries.iter() {
            rebuilt.push((be.id, be.subtree.clone(), (*be.ast_ids).clone()));
        }
        self.shared
            .registry
            .backfill_file_full(file_id, &rebuilt, &self.shared.lru);

        for (bid, sub, ids) in rebuilt {
            if bid == target_boundary && sub.arena.structural_digest == expected_digest {
                return Ok((sub, ids));
            }
        }
        Err(RematerializeError::IoError(
            format!(
                "boundary {target_boundary:?} digest mismatch on rematerialize for {file_id:?}"
            )
            .into(),
        ))
    }
}

/// Materializes an evictable green tree. External changes or I/O errors during a cold load cancel
/// the Salsa query before it can cache a stale result.
pub fn materialize_green(db: &dyn LigninDb, handle: &EvictableGreenHandle) -> GreenSubtree {
    if let Some(tree) = handle.load() {
        db.shared()
            .lru
            .touch((handle.file_id, handle.boundary_id, 0));
        return (*tree).clone();
    }
    let _guard = db.shared().materialization[handle.file_id.0 as usize % 64].lock();
    if let Some(value) = handle.load() {
        return (*value).clone();
    }
    match db.rematerialize_file_coalesced(handle.file_id, handle.boundary_id, handle.digest) {
        Ok((rebuilt, _)) => {
            assert_eq!(
                rebuilt.arena.structural_digest, handle.digest,
                "determinism invariant violated on rematerialize: file={:?}, boundary={:?}",
                handle.file_id, handle.boundary_id
            );
            let approx = rebuilt.arena.allocated_bytes();
            handle.store(rebuilt.clone());
            db.shared().lru.record(
                (handle.file_id, handle.boundary_id, 0),
                Arc::new(handle.clone()),
                approx,
            );
            rebuilt
        }
        Err(RematerializeError::ExternalDrift { .. }) | Err(RematerializeError::IoError(_)) => {
            std::panic::resume_unwind(Box::new(salsa::Cancelled::Local));
        }
    }
}

/// Materializes the local AST ID map held by an `EvictableAstIdMapHandle`.
pub fn materialize_ast_ids(db: &dyn LigninDb, handle: &EvictableAstIdMapHandle) -> LocalAstIdMap {
    if let Some(ids) = handle.load() {
        db.shared()
            .lru
            .touch((handle.file_id, handle.boundary_id, 1));
        return (*ids).clone();
    }
    let _guard = db.shared().materialization[handle.file_id.0 as usize % 64].lock();
    if let Some(value) = handle.load() {
        return (*value).clone();
    }
    match db.rematerialize_file_coalesced(handle.file_id, handle.boundary_id, handle.digest) {
        Ok((_, ids)) => {
            let approx = ids.local_to_node.len() * 8;
            handle.store(ids.clone());
            db.shared().lru.record(
                (handle.file_id, handle.boundary_id, 1),
                Arc::new(handle.clone()),
                approx,
            );
            ids
        }
        Err(RematerializeError::ExternalDrift { .. }) | Err(RematerializeError::IoError(_)) => {
            std::panic::resume_unwind(Box::new(salsa::Cancelled::Local));
        }
    }
}

// ---------------------------------------------------------------------------
// Layer 1: Salsa Inputs
// ---------------------------------------------------------------------------

#[salsa::input]
pub struct FileSkeletonInput {
    pub file_id: FileId,
    pub language: LanguageId,
    #[returns(ref)]
    pub erased_skeleton: EvictableGreenHandle,
    #[returns(ref)]
    pub boundary_metas: Arc<[SkeletonBoundaryMeta]>,
    #[returns(ref)]
    pub skeleton_ast_ids: EvictableAstIdMapHandle,
    #[returns(ref)]
    pub raw_imports: Arc<[RawImportSpec]>,
    pub interface_digest: Digest32,
    #[returns(ref)]
    pub exported: Arc<[(lignin_base::SymbolId, u8, lignin_base::CanonicalAstId)]>,
    #[returns(ref)]
    pub signatures: Arc<[crate::signature::Signature]>,
}

#[salsa::input]
pub struct BoundaryBlockInput {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub language: LanguageId,
    #[returns(ref)]
    pub subtree: EvictableGreenHandle,
    #[returns(ref)]
    pub ast_ids: EvictableAstIdMapHandle,
    #[returns(ref)]
    pub local_imports: Arc<[RawImportSpec]>,
    #[returns(ref)]
    pub contributions: Arc<[crate::portable::Contribution]>,
}

#[salsa::input]
pub struct WorkspaceLayoutInput {
    #[returns(ref)]
    pub layout: Arc<WorkspaceLayout>,
}

// ---------------------------------------------------------------------------
// Layer 2a / 2b / 3 / 4: Salsa Tracked Queries
// ---------------------------------------------------------------------------

/// Layer 2a collects unresolved local interface contributions from eligible blocks only.
#[salsa::tracked]
pub fn boundary_interface_summary(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
) -> Option<BoundaryInterfaceSummary> {
    if db.shared().macro_hooks.read().is_empty() {
        return crate::portable::summary(
            block.contributions(db),
            *block.file_id(db),
            *block.boundary_id(db),
            &db.shared().interner,
        );
    }
    let lang = *block.language(db);
    let sem = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.semantic.clone())?;
    let (sub, ids) = crate::expansion::analysis_block(db, block);
    let ctx = SemanticBuildCtx {
        file_id: *block.file_id(db),
        boundary_id: *block.boundary_id(db),
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    sem.extract_boundary_summary(&ctx, &sub)
}

/// Layer 2b builds the module interface from `FileSkeletonInput` so edits confined to function
/// bodies leave it unchanged.
#[salsa::tracked]
pub fn module_interface_query(
    db: &dyn LigninDb,
    skel: FileSkeletonInput,
) -> Arc<RawModuleInterface> {
    let lang = *skel.language(db);
    let sem = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.semantic.clone());
    let Some(sem) = sem else {
        return Arc::new(RawModuleInterface::default());
    };
    let erased = materialize_green(db, skel.erased_skeleton(db));
    let ids = materialize_ast_ids(db, skel.skeleton_ast_ids(db));
    let ctx = SemanticBuildCtx {
        file_id: *skel.file_id(db),
        boundary_id: BoundaryId::ROOT,
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    Arc::new(sem.extract_module_interface(&ctx, &erased))
}

/// Restores an evicted Layer 3 body scope graph in place without advancing the Salsa revision.
pub fn materialize_body_scope_graph(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
    handle: &EvictableBodySemHandle<BodyScopeGraph>,
) -> Arc<BodyScopeGraph> {
    if let Some(g) = handle.load() {
        db.shared()
            .lru
            .touch((handle.file_id, handle.boundary_id, 2));
        return g;
    }
    let fid = *block.file_id(db);
    let bid = *block.boundary_id(db);
    let lang = *block.language(db);
    let Some(sem) = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.semantic.clone())
    else {
        return Arc::new(BodyScopeGraph::default());
    };
    let (sub, ids) = crate::expansion::analysis_block(db, block);
    let ctx = SemanticBuildCtx {
        file_id: fid,
        boundary_id: bid,
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    let body = sem.build_body_scope_graph(&ctx, &sub);
    let approx = body.graph.decls.len() * 64 + body.graph.refs.len() * 48 + 64;
    handle.store(body.clone());
    db.shared()
        .lru
        .record((fid, bid, 2), Arc::new(handle.clone()), approx);
    handle.load().unwrap_or_else(|| Arc::new(body))
}

fn resolve_references(
    body: &BodyScopeGraph,
    cfg: &lignin_sem::ScopeLanguageConfig,
) -> BTreeMap<lignin_base::CanonicalAstId, lignin_sem::Resolution> {
    use lignin_sem::Resolution;
    let graph = &body.graph;
    let mut resolved: BTreeMap<_, _> = graph
        .refs
        .iter()
        .map(|r| (r.canonical_ast_id, graph.resolve_ref(r, cfg)))
        .collect();
    for (&node, &(receiver, name)) in body.members.iter().rev() {
        let resolution = match resolved.get(&receiver) {
            Some(Resolution::Exact(id)) => lignin_sem::resolve_member_access(graph, *id, name, cfg),
            _ => Resolution::Unresolved,
        };
        resolved.insert(node, resolution);
    }
    resolved
}

/// Materializes the resolved Layer 3 body from its evictable handle.
pub fn materialize_body_resolution(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
    handle: &EvictableBodySemHandle<ResolvedBody>,
) -> Arc<ResolvedBody> {
    if let Some(r) = handle.load() {
        db.shared()
            .lru
            .touch((handle.file_id, handle.boundary_id, 3));
        return r;
    }
    let fid = *block.file_id(db);
    let bid = *block.boundary_id(db);
    let lang = *block.language(db);
    let Some(sem) = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.semantic.clone())
    else {
        return Arc::new(ResolvedBody::default());
    };
    let sg_h = body_scope_graph_query(db, block);
    let sg = materialize_body_scope_graph(db, block, &sg_h);
    let resolutions = resolve_references(&sg, sem.scope_config());
    let approx = resolutions.len() * 32 + 32;
    let resolved = ResolvedBody {
        boundary_id: bid,
        resolutions,
    };
    handle.store(resolved.clone());
    db.shared()
        .lru
        .record((fid, bid, 3), Arc::new(handle.clone()), approx);
    handle.load().unwrap_or_else(|| Arc::new(resolved))
}

/// Layer 2b resolves the syntactic import edges of one file.
#[salsa::tracked]
pub fn file_import_edges_query(
    db: &dyn LigninDb,
    skel: FileSkeletonInput,
    layout: WorkspaceLayoutInput,
) -> Arc<[ImportResolution]> {
    let fid = *skel.file_id(db);
    let wl = layout.layout(db);
    let Some(origin_unit) = wl
        .units
        .values()
        .find(|u| u.files.contains(&fid) || u.overlay_files.contains(&fid))
        .map(|u| u.id)
    else {
        return Arc::from([]);
    };
    let project = db.shared().project(*skel.language(db));
    let mut out = Vec::new();
    for raw in skel.raw_imports(db).iter() {
        let req = ImportRequest {
            origin_unit,
            specifier: &raw.specifier,
            relative_level: raw.relative_level,
        };
        out.push(wl.resolve_import(project, &req));
    }
    for import in skel
        .signatures(db)
        .iter()
        .filter_map(|row| row.import.as_ref())
    {
        let Some(module) = import
            .item
            .as_deref()
            .and_then(|item| project.child_module(&import.module, item))
        else {
            continue;
        };
        let edge = wl.resolve_import(
            project,
            &ImportRequest {
                origin_unit,
                specifier: &module,
                relative_level: import.relative_level,
            },
        );
        if matches!(
            edge,
            ImportResolution::Unit(_) | ImportResolution::StubShadowed { .. }
        ) && !out.contains(&edge)
        {
            out.push(edge);
        }
    }
    out.into()
}

/// Partition the graph by source durability. Only the partition's internal
/// edges participate in Tarjan. Cross-partition imports are upstream inputs.
#[salsa::tracked]
fn partition_sccs(
    _db: &dyn LigninDb,
    _layout: WorkspaceLayoutInput,
    edges: Arc<BTreeMap<UnitId, BTreeSet<UnitId>>>,
) -> Arc<[CanonicalSccKey]> {
    condense_sccs(&edges.keys().copied().collect::<Vec<_>>(), &edges).into()
}

#[salsa::tracked]
pub fn workspace_scc_graph_query(
    db: &dyn LigninDb,
    layout: WorkspaceLayoutInput,
    unit_edges: Arc<BTreeMap<UnitId, BTreeSet<UnitId>>>,
) -> Arc<crate::scc::SccIndex> {
    let wl = layout.layout(db);
    let mut groups = Vec::new();
    for high in [true, false] {
        let partition = wl
            .units
            .iter()
            .filter(|(_, u)| u.root_kind.is_external() == high)
            .map(|(&id, _)| {
                (
                    id,
                    unit_edges
                        .get(&id)
                        .into_iter()
                        .flatten()
                        .copied()
                        .filter(|to| {
                            wl.units
                                .get(to)
                                .is_some_and(|u| u.root_kind.is_external() == high)
                        })
                        .collect(),
                )
            })
            .collect();
        groups.extend(
            partition_sccs(db, layout, Arc::new(partition))
                .iter()
                .cloned(),
        );
    }
    let by_unit = groups
        .iter()
        .enumerate()
        .flat_map(|(i, g)| g.0.iter().map(move |&u| (u, i)))
        .collect();
    Arc::new(crate::scc::SccIndex { groups, by_unit })
}

#[salsa::tracked]
pub fn unit_scc_key_query(
    db: &dyn LigninDb,
    layout: WorkspaceLayoutInput,
    unit_edges: Arc<BTreeMap<UnitId, BTreeSet<UnitId>>>,
    unit_id: UnitId,
) -> CanonicalSccKey {
    let index = workspace_scc_graph_query(db, layout, unit_edges);
    index.groups[index.by_unit[&unit_id]].clone()
}

/// Layer 2b resolves SCC interfaces in canonical order for up to `MAX_CYCLE_ITERS` rounds.
#[salsa::tracked]
pub fn resolve_scc_interfaces_query(
    db: &dyn LigninDb,
    layout: WorkspaceLayoutInput,
    scc_key: CanonicalSccKey,
    inputs: Arc<BTreeMap<UnitId, (Digest32, BTreeSet<UnitId>)>>,
    files: Arc<[(FileSkeletonInput, Vec<BoundaryBlockInput>)]>,
) -> Arc<SccInterfaceResult> {
    let wl = layout.layout(db);
    let mut modules = BTreeMap::new();
    for (sk, blocks) in files.iter() {
        let mut m = module_interface_graph_query(db, *sk).clone();
        for &block in blocks {
            if let Some(summary) = boundary_interface_summary(db, block) {
                apply_contributions(Arc::make_mut(&mut m), *block.boundary_id(db), &summary);
            }
        }
        modules.insert(*sk.file_id(db), m);
    }
    let mut visible: BTreeMap<_, _> = scc_key
        .0
        .iter()
        .map(|&u| (u, BTreeSet::from([u])))
        .collect();
    let mut iterations = 0;
    let mut converged = false;
    for _ in 0..crate::MAX_CYCLE_ITERS {
        iterations += 1;
        let mut next = visible.clone();
        for (&unit, (_, deps)) in inputs.iter() {
            for dep in deps {
                if let Some(exports) = visible.get(dep) {
                    next.get_mut(&unit).unwrap().extend(exports);
                }
            }
        }
        if next == visible {
            converged = true;
            break;
        }
        visible = next;
    }
    let languages = db.shared().languages();
    let mut rows: Vec<_> = visible
        .iter()
        .map(|(id, deps)| {
            let unit = &wl.units[id];
            (
                &unit.canonical_name,
                languages.key(unit.language),
                inputs[id].0,
                deps.iter().map(|u| inputs[u].0).collect::<BTreeSet<_>>(),
            )
        })
        .collect();
    rows.sort();
    let mut h = blake3::Hasher::new();
    h.update(b"lignin.interface.v3\0");
    for (name, language, digest, deps) in rows {
        h.update(name.0.as_bytes());
        h.update(&language.digest().0);
        h.update(&digest.0);
        h.update(&(deps.len() as u64).to_le_bytes());
        for dep in deps {
            h.update(&dep.0);
        }
    }
    for (&from, (_, edges)) in inputs.iter() {
        for &file in wl.units[&from].files.iter() {
            let Some(mut module) = modules.remove(&file) else {
                continue;
            };
            for to in edges.iter().filter(|u| visible[&from].contains(u)) {
                let Some(name) = wl.units[to].canonical_name.0.rsplit(['/', '.']).next() else {
                    continue;
                };
                let sym = db.shared().interner.intern(name);
                let scopes: Vec<_> = module
                    .graph
                    .decls
                    .values()
                    .filter(|d| {
                        d.name == sym && d.meta.entity_kind == lignin_sem::EntityKind::Module
                    })
                    .filter_map(|d| d.meta.assoc_scope)
                    .collect();
                for &target in wl.units[to].files.iter() {
                    let Some(dep) = modules.get(&target) else {
                        continue;
                    };
                    for d in dep
                        .graph
                        .decls
                        .values()
                        .filter(|d| d.scope == dep.export_scope)
                    {
                        let mut meta = d.meta.clone();
                        meta.assoc_scope = None;
                        for &scope in &scopes {
                            Arc::make_mut(&mut module).graph.add_decl(
                                scope,
                                d.namespace,
                                d.name,
                                d.canonical_ast_id,
                                meta.clone(),
                            );
                        }
                    }
                }
            }
            modules.insert(file, module);
        }
    }
    let interface_digest = Digest32(*h.finalize().as_bytes());
    for module in modules.values_mut() {
        Arc::make_mut(module).interface_digest = interface_digest;
    }
    Arc::new(SccInterfaceResult {
        modules,
        key: scc_key,
        iterations,
        converged,
        interface_digest,
    })
}

fn apply_contributions(
    module: &mut ModuleInterfaceGraph,
    boundary: BoundaryId,
    summary: &BoundaryInterfaceSummary,
) {
    let Some(&scope) = module.stub_entry_scopes.get(&boundary) else {
        return;
    };
    let Some(&owner) = module.function_owners.get(&scope) else {
        return;
    };
    for c in &summary.contributions {
        let meta = lignin_sem::DeclMeta {
            visibility: lignin_sem::Visibility::Public,
            entity_kind: lignin_sem::EntityKind::Value,
            assoc_scope: None,
            type_term: None,
        };
        module.graph.inject_open_member_decl(
            owner,
            lignin_sem::EdgeLabel::Field,
            c.attr_name,
            c.site,
            meta,
        );
    }
}

/// Layer 2b builds the module interface graph with `stub_entry_scopes` and the language's
/// `UNIVERSE` or `BUILTIN` scope.
#[salsa::tracked]
pub fn module_interface_graph_query(
    db: &dyn LigninDb,
    skel: FileSkeletonInput,
) -> Arc<ModuleInterfaceGraph> {
    let lang = *skel.language(db);
    let sem = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.semantic.clone());
    let Some(sem) = sem else {
        return Arc::new(ModuleInterfaceGraph::empty());
    };
    let erased = materialize_green(db, skel.erased_skeleton(db));
    let ids = materialize_ast_ids(db, skel.skeleton_ast_ids(db));
    let ctx = SemanticBuildCtx {
        file_id: *skel.file_id(db),
        boundary_id: BoundaryId::ROOT,
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    Arc::new(sem.build_module_interface_graph(*skel.language(db), &ctx, &erased))
}

/// Layer 2b merges the file scopes of a Go package into a shared `PKG` scope.
#[salsa::tracked]
pub fn package_scope_graph_query(
    db: &dyn LigninDb,
    _layout: WorkspaceLayoutInput,
    skels: Arc<[FileSkeletonInput]>,
) -> Arc<ScopeGraph> {
    let mut merged = ScopeGraph::new();
    let builtins = skels.first().and_then(|sk| {
        let languages = db.shared().languages();
        let sem = languages.get(sk.language(db))?.semantic.as_ref()?;
        merged.populate_builtins(*sk.language(db), &db.shared().interner, sem.scope_config())
    });
    let mut file_roots = Vec::with_capacity(skels.len());
    for &sk in skels.iter() {
        let iface = module_interface_query(db, sk);
        let froot = merged.new_tagged_scope(lignin_sem::ScopeTag::Package);
        for (sym, ns, ek, cid) in &iface.exports {
            let assoc = if *ek == lignin_sem::EntityKind::Type {
                Some(merged.new_tagged_scope(lignin_sem::ScopeTag::MemberScope))
            } else {
                None
            };
            merged.add_decl(
                froot,
                *ns,
                *sym,
                *cid,
                lignin_sem::DeclMeta {
                    visibility: lignin_sem::Visibility::Public,
                    entity_kind: *ek,
                    assoc_scope: assoc,
                    type_term: None,
                },
            );
        }
        file_roots.push(froot);
    }
    let _pkg = merged.merge_package_files(&file_roots, builtins);
    Arc::new(merged)
}

/// Layer 3 builds a local scope graph for one block under the shared `ArenaBudgetLru` budget.
#[salsa::tracked]
pub fn body_scope_graph_query(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
) -> EvictableBodySemHandle<BodyScopeGraph> {
    let fid = *block.file_id(db);
    let bid = *block.boundary_id(db);
    let digest = block.subtree(db).digest;
    let lang = *block.language(db);
    let sem = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.semantic.clone());
    let Some(sem) = sem else {
        return EvictableBodySemHandle::new_evicted(fid, bid, digest);
    };
    let (sub, ids) = crate::expansion::analysis_block(db, block);
    let ctx = SemanticBuildCtx {
        file_id: fid,
        boundary_id: bid,
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    let body = sem.build_body_scope_graph(&ctx, &sub);
    let approx = body.graph.decls.len() * 64 + body.graph.refs.len() * 48 + 64;
    let handle = EvictableBodySemHandle::new_resident(fid, bid, digest, body);
    db.shared()
        .lru
        .record((fid, bid, 2), Arc::new(handle.clone()), approx);
    handle
}

/// Layer 3 resolves references within one block under the shared `ArenaBudgetLru` budget.
#[salsa::tracked]
pub fn body_semantic_resolution_query(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
) -> EvictableBodySemHandle<ResolvedBody> {
    let fid = *block.file_id(db);
    let bid = *block.boundary_id(db);
    let digest = block.subtree(db).digest;
    let lang = *block.language(db);
    let sem = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.semantic.clone());
    let Some(sem) = sem else {
        return EvictableBodySemHandle::new_evicted(fid, bid, digest);
    };
    let sg_handle = body_scope_graph_query(db, block);
    let sg = match sg_handle.load() {
        Some(g) => g,
        None => {
            let (sub, ids) = crate::expansion::analysis_block(db, block);
            let ctx = SemanticBuildCtx {
                file_id: fid,
                boundary_id: bid,
                ast_ids: &ids,
                interner: &db.shared().interner,
            };
            Arc::new(sem.build_body_scope_graph(&ctx, &sub))
        }
    };
    let resolutions = resolve_references(&sg, sem.scope_config());
    let approx = resolutions.len() * 32 + 32;
    let resolved = ResolvedBody {
        boundary_id: bid,
        resolutions,
    };
    let handle = EvictableBodySemHandle::new_resident(fid, bid, digest, resolved);
    db.shared()
        .lru
        .record((fid, bid, 3), Arc::new(handle.clone()), approx);
    handle
}

/// Layer 4 builds a block's control-flow graph on demand, including dominator trees and Euler
/// tour intervals.
#[salsa::tracked]
pub fn boundary_cfg_query(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
    context: Arc<lignin_sem::CfgContext>,
) -> Arc<BodyCfg> {
    let lang = *block.language(db);
    let mut kinds = db
        .shared()
        .languages()
        .get(&lang)
        .map(|b| b.cfg_kinds.clone())
        .unwrap_or_default();
    kinds.context = context;
    let (sub, ids) = crate::expansion::analysis_block(db, block);
    Arc::new(BodyCfg::build_from_green(
        *block.boundary_id(db),
        &sub,
        &ids,
        &kinds,
    ))
}

/// Layer 4 projects the requested EDB facts into a session-independent slice.
#[salsa::tracked]
pub fn boundary_edb_facts_query(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
    pred_key: CanonicalPredicateKey,
) -> Arc<SessionAgnosticFactSlice> {
    let mut active = lignin_ql::CanonicalPredicateSet::default();
    active.insert(pred_key);
    project_active_facts(db, block, &active)
        .remove(&pred_key)
        .unwrap_or_else(|| {
            Arc::new(SessionAgnosticFactSlice {
                predicate: pred_key,
                rows: Default::default(),
            })
        })
}

/// Batch projection shares one materialization of syntax, semantics and CFG for each block.
pub(crate) fn project_active_facts(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
    active: &lignin_ql::CanonicalPredicateSet,
) -> BTreeMap<CanonicalPredicateKey, Arc<SessionAgnosticFactSlice>> {
    let lang = *block.language(db);
    let projector = db
        .shared()
        .languages()
        .get(&lang)
        .and_then(|b| b.facts.clone());
    let Some(projector) = projector else {
        return BTreeMap::new();
    };
    let (sub, ids) = crate::expansion::analysis_block(db, block);
    let ctx = SemanticBuildCtx {
        file_id: *block.file_id(db),
        boundary_id: *block.boundary_id(db),
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    let mut sink = SessionAgnosticFactSink::default();
    let fault = lignin_ql::pred_key("plugin_fault", 2);
    if active.contains(fault) && !db.shared().macro_hooks.read().is_empty() {
        for (&id, detail) in &crate::expansion::expand(db, block).faults {
            sink.push(
                fault,
                lignin_ql::SessionAgnosticRow(smallvec::smallvec![
                    lignin_ql::SessionAgnosticValue::CanonicalAst(id),
                    lignin_ql::SessionAgnosticValue::Str(detail.as_ref().into())
                ]),
            );
        }
    }
    if active.0.iter().any(|&p| lignin_ql::is_cfg_predicate(p)) {
        let cfg = boundary_cfg_query(db, block, Arc::default());
        lignin_ql::project_cfg_facts(cfg, active, &mut sink);
        if let Some(lang) = db.shared().languages().get(&lang)
            && let Some(rule) = lang
                .facts
                .as_ref()
                .and_then(|f| f.projection_config().resources)
        {
            lignin_ql::resource::ResourceProjection {
                syntax: lang.syntax.as_ref(),
                kinds: &lang.cfg_kinds,
                rule,
            }
            .project(cfg, &sub, &ids, active, &mut sink);
        }
    }
    if active.0.iter().any(|&p| lignin_ql::is_sem_predicate(p)) {
        let graph = materialize_body_scope_graph(db, block, &body_scope_graph_query(db, block));
        let resolved =
            materialize_body_resolution(db, block, &body_semantic_resolution_query(db, block));
        let types = &db.shared().types;
        let ids = graph
            .graph
            .decls
            .values()
            .filter_map(|d| d.meta.type_term.clone().map(|t| types.intern(t)))
            .collect::<Vec<_>>();
        let unknown: Vec<_> = graph
            .members
            .iter()
            .filter(|(id, _)| {
                matches!(
                    resolved.resolutions.get(id),
                    Some(
                        lignin_sem::Resolution::Unresolved | lignin_sem::Resolution::DynamicUnknown
                    )
                )
            })
            .map(|(&id, &(recv, name))| (id, recv, name))
            .collect();
        let effective = db
            .shared()
            .languages()
            .get(&lang)
            .and_then(|b| b.semantic.as_ref())
            .map(|sem| lignin_sem::build_effective_type_members(&graph.graph, sem.scope_config()))
            .unwrap_or_default();
        lignin_ql::project_sem_facts(
            &resolved,
            &graph.graph,
            types,
            &ids,
            &effective,
            &unknown,
            &db.shared().interner,
            active,
            &mut sink,
        );
        for (&site, &callee) in &graph.calls {
            use lignin_ql::SessionAgnosticValue::CanonicalAst;
            for (name, target) in [
                ("call_callee", Some(callee)),
                (
                    "call_receiver",
                    graph.members.get(&callee).map(|&(recv, _)| recv),
                ),
            ] {
                let key = lignin_ql::pred_key(name, 2);
                if active.contains(key)
                    && let Some(target) = target
                {
                    sink.push(
                        key,
                        lignin_ql::SessionAgnosticRow(smallvec::smallvec![
                            CanonicalAst(site),
                            CanonicalAst(target)
                        ]),
                    );
                }
            }
        }
    }
    if active
        .0
        .iter()
        .any(|&p| !lignin_ql::is_sem_predicate(p) && !lignin_ql::is_cfg_predicate(p))
    {
        projector.project_boundary_facts(&ctx, &sub, active, &mut sink);
    }
    sink.finalize()
}
