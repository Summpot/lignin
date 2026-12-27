//! Real Salsa 0.29 增量管线数据库（Layer 1 Inputs + Layer 2a/2b/3/4 Tracked Queries + 协同取消，规格 06 §1, §3）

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
use lignin_syntax::{GreenSubtree, LocalAstIdMap};

use crate::cache::{DiskCache, HydratedPackCache};
use crate::handle::{
    ArenaBudgetLru, EvictableAstIdMapHandle, EvictableBodySemHandle, EvictableGreenHandle,
    FileHandleRegistry,
};
use crate::project::{ImportKind, ImportRequest, ImportResolution, WorkspaceLayout};
use crate::scc::{CanonicalSccKey, SccInterfaceResult, condense_sccs, resolve_scc_interfaces};
use crate::vfs::VfsSnapshot;

/// 顶层骨架中的轻量块元信息（不含块体长度与哈希）
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SkeletonBoundaryMeta {
    pub boundary_id: BoundaryId,
    /// 仅当 `@contributes_interface` 块内实际含 `self.*` 赋值形态时为 true
    pub has_self_attr_write: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RawImportSpec {
    pub specifier: Box<str>,
    pub relative_level: u8,
}

#[derive(Clone)]
pub struct LanguageBundle {
    pub language_id: LanguageId,
    pub syntax: Arc<dyn SyntaxDriver>,
    pub semantic: Option<Arc<dyn SemanticDriver>>,
    pub facts: Option<Arc<dyn FactProjector>>,
    pub cfg_kinds: CfgSyntaxKinds,
}

pub struct DbSharedState {
    pub vfs: ArcSwap<VfsSnapshot>,
    pub languages: parking_lot::RwLock<BTreeMap<LanguageId, LanguageBundle>>,
    pub registry: Arc<FileHandleRegistry>,
    pub lru: Arc<ArenaBudgetLru>,
    pub interner: Arc<ConcurrentInterner>,
    pub disk_cache: parking_lot::RwLock<Option<Arc<DiskCache>>>,
    pub hydrated_cache: Arc<HydratedPackCache>,
    pub parse_counter: Arc<AtomicUsize>,
    /// Tier B 插件聚合 SHA-256 摘要（穿透 L2 缓存键，规格 09 §4）
    pub tier_b_plugin_digest: parking_lot::RwLock<Digest32>,
    /// Tier B 四类受控纯函数扩展槽（规格 09 §2）
    pub member_hooks: parking_lot::RwLock<Vec<Arc<dyn MemberResolutionHook>>>,
    pub type_hooks: parking_lot::RwLock<Vec<Arc<dyn TypeReductionHook>>>,
    pub macro_hooks: parking_lot::RwLock<Vec<Arc<dyn MacroExpansionHook>>>,
    pub preprocess_hooks: parking_lot::RwLock<Vec<Arc<dyn PreprocessSourceHook>>>,
}

impl DbSharedState {
    pub fn new(vfs: VfsSnapshot, lru_budget_bytes: usize) -> Self {
        Self {
            vfs: ArcSwap::from_pointee(vfs),
            languages: parking_lot::RwLock::new(BTreeMap::new()),
            registry: Arc::new(FileHandleRegistry::new()),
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
    fn shared(&self) -> &Arc<DbSharedState>;

    /// 单块驱逐重物化：执行 1 次整文件重解析并经 FileHandleRegistry 批量回填同文件全部匹配句柄（O(N)）
    fn rematerialize_file_coalesced(
        &self,
        file_id: FileId,
        target_boundary: BoundaryId,
        expected_digest: StructuralDigest128,
    ) -> Result<(GreenSubtree, LocalAstIdMap), RematerializeError>;
}

#[salsa::db]
#[derive(Clone)]
pub struct LigninDatabase {
    storage: salsa::Storage<Self>,
    shared: Arc<DbSharedState>,
}

impl LigninDatabase {
    pub fn new(shared: Arc<DbSharedState>) -> Self {
        Self {
            storage: salsa::Storage::default(),
            shared,
        }
    }
}

#[salsa::db]
impl salsa::Database for LigninDatabase {}

#[salsa::db]
impl LigninDb for LigninDatabase {
    fn shared(&self) -> &Arc<DbSharedState> {
        &self.shared
    }

    fn rematerialize_file_coalesced(
        &self,
        file_id: FileId,
        target_boundary: BoundaryId,
        expected_digest: StructuralDigest128,
    ) -> Result<(GreenSubtree, LocalAstIdMap), RematerializeError> {
        let vfs = self.shared.vfs.load_full();
        let text = vfs.load_or_verify_text(file_id)?;

        // 确定语言（从已有文件扩展名路由或回退到已注册的第一个语言）
        let entry = vfs.entry(file_id).ok_or_else(|| {
            RematerializeError::IoError(format!("missing vfs entry for {file_id:?}").into())
        })?;
        let ext = entry.path.as_str().rsplit('.').next().unwrap_or("");
        let lang_id = match ext {
            "py" | "pyi" => LanguageId(1),
            "go" => LanguageId(2),
            _ => LanguageId(0),
        };
        let bundle = self
            .shared
            .languages
            .read()
            .get(&lang_id)
            .cloned()
            .ok_or_else(|| {
                RematerializeError::IoError(
                    format!("language {lang_id:?} not registered for rematerialize").into(),
                )
            })?;

        self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
        let tree = bundle.syntax.parse_file(&text, None);

        // 收集根节点 + 全部边界块（一次性 O(N) 回填）
        let mut rebuilt: Vec<(BoundaryId, GreenSubtree, LocalAstIdMap)> =
            Vec::with_capacity(1 + tree.boundaries.entries.len());
        let root_ids = LocalAstIdMap::build(BoundaryId::ROOT, &tree.erased_skeleton);
        rebuilt.push((BoundaryId::ROOT, tree.erased_skeleton.clone(), root_ids));
        for be in tree.boundaries.entries.iter() {
            rebuilt.push((be.id, be.subtree.clone(), (*be.ast_ids).clone()));
        }
        // 也支持用完整 live_root 匹配 BoundaryId::ROOT
        if rebuilt[0].1.arena.structural_digest != expected_digest
            && target_boundary == BoundaryId::ROOT
            && tree.live_root.arena.structural_digest == expected_digest
        {
            let live_ids = LocalAstIdMap::build(BoundaryId::ROOT, &tree.live_root);
            rebuilt[0] = (BoundaryId::ROOT, tree.live_root.clone(), live_ids);
        }

        self.shared.registry.backfill_file_full(file_id, &rebuilt);

        for (bid, sub, ids) in rebuilt {
            if bid == target_boundary && sub.arena.structural_digest == expected_digest {
                return Ok((sub, ids));
            }
        }
        // 回退：若单边界 digest 匹配则返回
        if target_boundary == BoundaryId::ROOT {
            let live_ids = LocalAstIdMap::build(BoundaryId::ROOT, &tree.live_root);
            return Ok((tree.live_root, live_ids));
        }
        Err(RematerializeError::IoError(
            format!(
                "boundary {target_boundary:?} digest mismatch on rematerialize for {file_id:?}"
            )
            .into(),
        ))
    }
}

/// 透明物化 `EvictableGreenHandle`；冷盘外漂移/IO 错误经 Salsa 原生协同取消 unwind 逃逸（零脏 Memo）
pub fn materialize_green(db: &dyn LigninDb, handle: &EvictableGreenHandle) -> GreenSubtree {
    if let Some(tree) = handle.load() {
        db.shared()
            .lru
            .touch((handle.file_id, handle.boundary_id, 0));
        return (*tree).clone();
    }
    match db.rematerialize_file_coalesced(handle.file_id, handle.boundary_id, handle.digest) {
        Ok((rebuilt, _)) => {
            assert_eq!(
                rebuilt.arena.structural_digest, handle.digest,
                "determinism invariant violated on rematerialize: file={:?}, boundary={:?}",
                handle.file_id, handle.boundary_id
            );
            let approx = rebuilt.arena.nodes.len() * 12 + rebuilt.arena.token_text.len();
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

/// 透明物化 `EvictableAstIdMapHandle`
pub fn materialize_ast_ids(
    db: &dyn LigninDb,
    handle: &EvictableAstIdMapHandle,
) -> LocalAstIdMap {
    if let Some(ids) = handle.load() {
        db.shared()
            .lru
            .touch((handle.file_id, handle.boundary_id, 1));
        return (*ids).clone();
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
}

#[salsa::input]
pub struct WorkspaceLayoutInput {
    #[returns(ref)]
    pub layout: Arc<WorkspaceLayout>,
}

// ---------------------------------------------------------------------------
// Layer 2a / 2b / 3 / 4: Salsa Tracked Queries
// ---------------------------------------------------------------------------

/// Layer 2a: 稀疏过滤的局部未决议块级接口贡献摘要
#[salsa::tracked]
pub fn boundary_interface_summary(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
) -> Option<BoundaryInterfaceSummary> {
    let lang = *block.language(db);
    let sem = db
        .shared()
        .languages
        .read()
        .get(&lang)
        .and_then(|b| b.semantic.clone())?;
    let sub = materialize_green(db, block.subtree(db));
    let ids = materialize_ast_ids(db, block.ast_ids(db));
    let ctx = SemanticBuildCtx {
        file_id: *block.file_id(db),
        boundary_id: *block.boundary_id(db),
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    sem.extract_boundary_summary(&ctx, &sub)
}

/// Layer 2b: 模块顶层接口图（仅读取 FileSkeletonInput，隔离函数体修改）
#[salsa::tracked]
pub fn module_interface_query(
    db: &dyn LigninDb,
    skel: FileSkeletonInput,
) -> Arc<RawModuleInterface> {
    let lang = *skel.language(db);
    let sem = db
        .shared()
        .languages
        .read()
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

/// 透明物化 Layer 3 `EvictableBodySemHandle<BodyScopeGraph>`（若被 LRU 驱逐则原地重算回填，零 Revision 推进）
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
        .languages
        .read()
        .get(&lang)
        .and_then(|b| b.semantic.clone())
    else {
        return Arc::new(BodyScopeGraph::default());
    };
    let sub = materialize_green(db, block.subtree(db));
    let ids = materialize_ast_ids(db, block.ast_ids(db));
    let ctx = SemanticBuildCtx {
        file_id: fid,
        boundary_id: bid,
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    let body = sem.build_body_scope_graph(&ctx, &sub);
    let approx = body.graph.decls.len() * 64 + body.graph.refs.len() * 48 + 64;
    handle.store(body);
    db.shared()
        .lru
        .record((fid, bid, 2), Arc::new(handle.clone()), approx);
    handle.load().unwrap_or_else(|| Arc::new(BodyScopeGraph::default()))
}

/// 透明物化 Layer 3 `EvictableBodySemHandle<ResolvedBody>`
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
        .languages
        .read()
        .get(&lang)
        .and_then(|b| b.semantic.clone())
    else {
        return Arc::new(ResolvedBody::default());
    };
    let sg_h = body_scope_graph_query(db, block);
    let sg = materialize_body_scope_graph(db, block, &sg_h);
    let mut resolutions = BTreeMap::new();
    for r in &sg.graph.refs {
        let res = sg.graph.resolve_ref(r, sem.scope_config());
        resolutions.insert(r.canonical_ast_id, res);
    }
    let approx = resolutions.len() * 32 + 32;
    handle.store(ResolvedBody {
        boundary_id: bid,
        resolutions,
    });
    db.shared()
        .lru
        .record((fid, bid, 3), Arc::new(handle.clone()), approx);
    handle.load().unwrap_or_else(|| Arc::new(ResolvedBody::default()))
}

/// Layer 2b: 单文件纯语法导入解析边查询（规格 06 §1）
#[salsa::tracked]
pub fn file_import_edges_query(
    db: &dyn LigninDb,
    skel: FileSkeletonInput,
    layout: WorkspaceLayoutInput,
) -> Arc<[ImportResolution]> {
    let fid = *skel.file_id(db);
    let wl = layout.layout(db);
    let origin_unit = wl
        .units
        .values()
        .find(|u| u.files.contains(&fid) || u.test_overlay_files.contains(&fid))
        .map(|u| u.id)
        .unwrap_or(UnitId(0));
    let mut out = Vec::new();
    for raw in skel.raw_imports(db).iter() {
        let req = ImportRequest {
            origin_file: fid,
            origin_unit,
            specifier: raw.specifier.to_string(),
            specifier_sym: db.shared().interner.intern(&raw.specifier),
            relative_level: raw.relative_level,
            kind: ImportKind::Module,
        };
        out.push(wl.resolve_import(&req));
    }
    out.into()
}

/// Layer 2b: 工作区 Tarjan SCC 分区凝聚查询（入口顺序无关，规格 06 §1.1）
#[salsa::tracked]
pub fn workspace_scc_graph_query(
    db: &dyn LigninDb,
    layout: WorkspaceLayoutInput,
    unit_edges: Arc<BTreeMap<UnitId, BTreeSet<UnitId>>>,
) -> Arc<[CanonicalSccKey]> {
    let units: Vec<UnitId> = layout.layout(db).units.keys().copied().collect();
    condense_sccs(&units, &unit_edges).into()
}

/// Layer 2b: 查询单个编译单元所属的规范升序 `CanonicalSccKey`
#[salsa::tracked]
pub fn unit_scc_key_query(
    db: &dyn LigninDb,
    layout: WorkspaceLayoutInput,
    unit_edges: Arc<BTreeMap<UnitId, BTreeSet<UnitId>>>,
    unit_id: UnitId,
) -> CanonicalSccKey {
    let sccs = workspace_scc_graph_query(db, layout, unit_edges);
    for k in sccs.iter() {
        if k.0.contains(&unit_id) {
            return k.clone();
        }
    }
    CanonicalSccKey::from_units(vec![unit_id])
}

/// Layer 2b: 规范序 SCC 不动点接口求解查询（`MAX_CYCLE_ITERS = 8`，规格 06 §1.1）
#[salsa::tracked]
pub fn resolve_scc_interfaces_query(
    db: &dyn LigninDb,
    layout: WorkspaceLayoutInput,
    scc_key: CanonicalSccKey,
) -> Arc<SccInterfaceResult> {
    let wl = layout.layout(db);
    let res = resolve_scc_interfaces(&scc_key, |uid, prev| {
        let mut h = blake3::Hasher::new();
        h.update(&uid.0.to_le_bytes());
        if let Some(u) = wl.units.get(&uid) {
            h.update(u.canonical_name.0.as_bytes());
            h.update(&u.unit_layout_hash.to_le_bytes());
        }
        for (other_u, d) in prev {
            h.update(&other_u.0.to_le_bytes());
            h.update(&d.0);
        }
        Digest32(*h.finalize().as_bytes())
    });
    Arc::new(res)
}

/// Layer 2b: 完整模块接口作用域图（含 `stub_entry_scopes` 与内置 UNIVERSE/BUILTIN，规格 04 §5）
#[salsa::tracked]
pub fn module_interface_graph_query(
    db: &dyn LigninDb,
    skel: FileSkeletonInput,
) -> Arc<ModuleInterfaceGraph> {
    let lang = *skel.language(db);
    let sem = db
        .shared()
        .languages
        .read()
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
    Arc::new(sem.build_module_interface_graph(&ctx, &erased))
}

/// Layer 2b: Go 同包多文件共享 `PKG` 作用域图合并查询（规格 04 §2.3 & 06 §1）
#[salsa::tracked]
pub fn package_scope_graph_query(
    db: &dyn LigninDb,
    _layout: WorkspaceLayoutInput,
    skels: Arc<[FileSkeletonInput]>,
) -> Arc<ScopeGraph> {
    let mut merged = ScopeGraph::new();
    let uni = merged.populate_go_universe(&db.shared().interner);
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
    let _pkg = merged.merge_go_package_files(&file_roots, Some(uni));
    Arc::new(merged)
}

/// Layer 3: 块级局部 Scope Graph（纳入 ArenaBudgetLru 统一预算驱逐）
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
        .languages
        .read()
        .get(&lang)
        .and_then(|b| b.semantic.clone());
    let Some(sem) = sem else {
        return EvictableBodySemHandle::new_evicted(fid, bid, digest);
    };
    let sub = materialize_green(db, block.subtree(db));
    let ids = materialize_ast_ids(db, block.ast_ids(db));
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

/// Layer 3: 块级局部引用决议（纳入 ArenaBudgetLru 统一预算驱逐）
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
        .languages
        .read()
        .get(&lang)
        .and_then(|b| b.semantic.clone());
    let Some(sem) = sem else {
        return EvictableBodySemHandle::new_evicted(fid, bid, digest);
    };
    let sg_handle = body_scope_graph_query(db, block);
    let sg = match sg_handle.load() {
        Some(g) => g,
        None => {
            let sub = materialize_green(db, block.subtree(db));
            let ids = materialize_ast_ids(db, block.ast_ids(db));
            let ctx = SemanticBuildCtx {
                file_id: fid,
                boundary_id: bid,
                ast_ids: &ids,
                interner: &db.shared().interner,
            };
            Arc::new(sem.build_body_scope_graph(&ctx, &sub))
        }
    };
    let mut resolutions = BTreeMap::new();
    for r in &sg.graph.refs {
        let res = sg.graph.resolve_ref(r, sem.scope_config());
        resolutions.insert(r.canonical_ast_id, res);
    }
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

/// Layer 4: 按需块级轻量 CFG（O(N) Cooper-Harvey-Kennedy 支配树与 Euler 区间）
#[salsa::tracked]
pub fn boundary_cfg_query(db: &dyn LigninDb, block: BoundaryBlockInput) -> Arc<BodyCfg> {
    let lang = *block.language(db);
    let kinds = db
        .shared()
        .languages
        .read()
        .get(&lang)
        .map(|b| b.cfg_kinds.clone())
        .unwrap_or_default();
    let sub = materialize_green(db, block.subtree(db));
    let ids = materialize_ast_ids(db, block.ast_ids(db));
    Arc::new(BodyCfg::build_from_green(
        *block.boundary_id(db),
        &sub,
        &ids,
        &kinds,
    ))
}

/// Layer 4: 会话无关按需 EDB 事实切片投影
#[salsa::tracked]
pub fn boundary_edb_facts_query(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
    pred_key: CanonicalPredicateKey,
) -> Arc<SessionAgnosticFactSlice> {
    let lang = *block.language(db);
    let projector = db
        .shared()
        .languages
        .read()
        .get(&lang)
        .and_then(|b| b.facts.clone());
    let Some(projector) = projector else {
        return Arc::new(SessionAgnosticFactSlice {
            predicate: pred_key,
            rows: Box::new([]),
        });
    };
    let sub = materialize_green(db, block.subtree(db));
    let ids = materialize_ast_ids(db, block.ast_ids(db));
    let ctx = SemanticBuildCtx {
        file_id: *block.file_id(db),
        boundary_id: *block.boundary_id(db),
        ast_ids: &ids,
        interner: &db.shared().interner,
    };
    let mut active = lignin_ql::CanonicalPredicateSet::default();
    active.insert(pred_key);
    let mut sink = SessionAgnosticFactSink::default();
    projector.project_boundary_facts(&ctx, &sub, &active, &mut sink);
    sink.finalize()
        .remove(&pred_key)
        .unwrap_or_else(|| {
            Arc::new(SessionAgnosticFactSlice {
                predicate: pred_key,
                rows: Box::new([]),
            })
        })
}
