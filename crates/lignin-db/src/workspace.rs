//! Workspace / SyntaxIngestionLayer / WorkspaceSnapshot / DatalogBridge / DatalogSession（规格 06 §1–4）

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use lignin_base::{
    BoundaryId, CanonicalAstId, CanonicalPredicateKey, Digest32, FileId, LanguageId, LineCol,
    LineIndex, NodeId, SessionAstId, TextRange,
};
use lignin_ql::{
    BoundaryInternTable, CanonicalPredicateSet, DatalogEngine, DirtySliceBatch, FactTuple,
    IncrementalFactSource, RematerializeError, RevisionToken, SessionAgnosticFactSlice,
};
use lignin_syntax::{DecodedSlot, GreenArena, GreenSubtree, LigninFileTree, LocalAstIdMap};
use salsa::{Durability, Setter};

use crate::cache::{DiskCache, L1BoundaryMeta, L1CoreKey, L1FileHeader};
use crate::db::{
    BoundaryBlockInput, DbSharedState, FileSkeletonInput, LanguageBundle, LigninDatabase,
    LigninDb, RawImportSpec, SkeletonBoundaryMeta, body_scope_graph_query,
    boundary_edb_facts_query, materialize_green, module_interface_query,
};
use crate::handle::{EvictableAstIdMapHandle, EvictableGreenHandle};
use crate::vfs::{RootKind, Vfs, VfsPath, VfsSnapshot};

/// 零拷贝 Pull↔Push 桥接器（按块 Arc::ptr_eq 短路 + 临时打包 O(k) 归并 Diff）
#[derive(Default)]
pub struct DatalogBridge {
    pub interns: BoundaryInternTable,
    applied: BTreeMap<
        (FileId, BoundaryId, CanonicalPredicateKey),
        (RevisionToken, Arc<SessionAgnosticFactSlice>),
    >,
}

impl DatalogBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sync_slice(
        &mut self,
        rev: RevisionToken,
        file: FileId,
        boundary: BoundaryId,
        pred: CanonicalPredicateKey,
        new_slice: Arc<SessionAgnosticFactSlice>,
    ) -> Option<(Vec<FactTuple>, Vec<FactTuple>)> {
        let key = (file, boundary, pred);
        if let Some((_, prev)) = self.applied.get(&key)
            && Arc::ptr_eq(prev, &new_slice)
        {
            return None;
        }
        let old_packed = self
            .applied
            .get(&key)
            .map(|(_, prev)| self.interns.pack_slice(file, boundary, prev))
            .unwrap_or_default();
        let new_packed = self.interns.pack_slice(file, boundary, &new_slice);

        // O(k) 双指针有序归并 Diff
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let (mut i, mut j) = (0usize, 0usize);
        while i < old_packed.len() && j < new_packed.len() {
            match old_packed[i].cmp(&new_packed[j]) {
                std::cmp::Ordering::Less => {
                    removed.push(old_packed[i].clone());
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    added.push(new_packed[j].clone());
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    i += 1;
                    j += 1;
                }
            }
        }
        removed.extend_from_slice(&old_packed[i..]);
        added.extend_from_slice(&new_packed[j..]);

        self.applied.insert(key, (rev, new_slice));
        Some((added, removed))
    }
    /// 撤回当前快照中已消失的 `(file, boundary, pred)` 切片（防止删文件/删函数后残留脏元组）
    pub fn retract_absent_keys(
        &mut self,
        present: &std::collections::BTreeSet<(FileId, BoundaryId, CanonicalPredicateKey)>,
    ) -> Vec<(CanonicalPredicateKey, Vec<FactTuple>)> {
        let stale: Vec<(FileId, BoundaryId, CanonicalPredicateKey)> = self
            .applied
            .keys()
            .filter(|k| !present.contains(k))
            .copied()
            .collect();
        let mut retracted = Vec::new();
        for key in stale {
            if let Some((_, old_slice)) = self.applied.remove(&key) {
                let old_packed = self.interns.pack_slice(key.0, key.1, &old_slice);
                if !old_packed.is_empty() {
                    retracted.push((key.2, old_packed));
                }
            }
        }
        retracted
    }
}

/// 独立 Datalog 会话（多会话可共享同一 Salsa 实例）
pub struct DatalogSession {
    pub bridge: DatalogBridge,
    pub engine: DatalogEngine,
    pub last_revision: RevisionToken,
}

impl Default for DatalogSession {
    fn default() -> Self {
        Self::new()
    }
}

impl DatalogSession {
    pub fn new() -> Self {
        Self {
            bridge: DatalogBridge::new(),
            engine: DatalogEngine::new(),
            last_revision: RevisionToken(0),
        }
    }

    pub fn sync_from_snapshot(
        &mut self,
        snap: &WorkspaceSnapshot,
        pred_names: &BTreeMap<CanonicalPredicateKey, String>,
        active_preds: &CanonicalPredicateSet,
    ) -> Result<(), lignin_ql::DatalogError> {
        let batch = snap.pull_dirty_slices(self.last_revision, active_preds);
        let mut added_all = Vec::new();
        let mut removed_all = Vec::new();
        let mut present = std::collections::BTreeSet::new();
        for (fid, bid, slice) in batch.slices {
            present.insert((fid, bid, slice.predicate));
            if let Some(pname) = pred_names.get(&slice.predicate)
                && let Some((add, rem)) =
                    self.bridge
                        .sync_slice(batch.revision, fid, bid, slice.predicate, slice)
            {
                for t in add {
                    added_all.push((pname.clone(), t));
                }
                for t in rem {
                    removed_all.push((pname.clone(), t));
                }
            }
        }
        for (pk, stale_tuples) in self.bridge.retract_absent_keys(&present) {
            if let Some(pname) = pred_names.get(&pk) {
                for t in stale_tuples {
                    removed_all.push((pname.clone(), t));
                }
            }
        }
        self.last_revision = batch.revision;
        if !added_all.is_empty() || !removed_all.is_empty() {
            self.engine.apply_delta(&added_all, &removed_all)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSpan {
    pub file: FileId,
    pub path: VfsPath,
    pub line_col: LineCol,
}

fn byte_offset_of_node<'a, F>(
    arena: &'a GreenArena,
    root: NodeId,
    target: NodeId,
    static_text: &F,
) -> Option<u32>
where
    F: Fn(u16) -> Option<&'a str>,
{
    fn walk<'a, F>(
        arena: &'a GreenArena,
        nid: NodeId,
        target: NodeId,
        offset: &mut u32,
        static_text: &F,
    ) -> Option<u32>
    where
        F: Fn(u16) -> Option<&'a str>,
    {
        if nid == target {
            return Some(*offset);
        }
        for slot in arena.node_slots(nid) {
            match slot.decode() {
                DecodedSlot::LocalNode(c) => {
                    if let Some(found) = walk(arena, NodeId(c), target, offset, static_text) {
                        return Some(found);
                    }
                }
                DecodedSlot::External(ext_idx) => {
                    let ext = &arena.externals[ext_idx as usize];
                    *offset += ext.arena.nodes[ext.node.0 as usize].text_len;
                }
                DecodedSlot::LocalToken(tok_idx) => {
                    let (lead, trail) = arena.split_token_trivia(tok_idx);
                    for i in lead {
                        *offset += arena.trivia_str(i).len() as u32;
                    }
                    *offset += arena.token_str(tok_idx, static_text).len() as u32;
                    for i in trail {
                        *offset += arena.trivia_str(i).len() as u32;
                    }
                }
                _ => {}
            }
        }
        None
    }
    let mut off = 0u32;
    walk(arena, root, target, &mut off, static_text)
}

#[derive(Clone)]
pub struct WorkspaceSnapshot {
    pub vfs: VfsSnapshot,
    pub db: LigninDatabase,
    pub revision: RevisionToken,
    trees: Arc<BTreeMap<FileId, LigninFileTree>>,
    skeletons: Arc<BTreeMap<FileId, EvictableGreenHandle>>,
    file_skeleton_inputs: Arc<BTreeMap<FileId, FileSkeletonInput>>,
    boundary_block_inputs: Arc<BTreeMap<(FileId, BoundaryId), BoundaryBlockInput>>,
}

impl WorkspaceSnapshot {
    pub fn tree(&self, file_id: FileId) -> Option<&LigninFileTree> {
        self.trees.get(&file_id)
    }

    pub fn skeleton_handle(&self, file_id: FileId) -> Option<&EvictableGreenHandle> {
        self.skeletons.get(&file_id)
    }

    pub fn file_skeleton_input(&self, file_id: FileId) -> Option<FileSkeletonInput> {
        self.file_skeleton_inputs.get(&file_id).copied()
    }

    pub fn boundary_block_input(
        &self,
        file_id: FileId,
        boundary_id: BoundaryId,
    ) -> Option<BoundaryBlockInput> {
        self.boundary_block_inputs
            .get(&(file_id, boundary_id))
            .copied()
    }

    pub fn boundary_ids_for_file(&self, file_id: FileId) -> Vec<BoundaryId> {
        self.boundary_block_inputs
            .keys()
            .filter(|(f, _)| *f == file_id)
            .map(|(_, b)| *b)
            .collect()
    }

    pub fn module_interface(
        &self,
        file_id: FileId,
    ) -> Option<Arc<lignin_sem::RawModuleInterface>> {
        let input = self.file_skeleton_input(file_id)?;
        Some(module_interface_query(&self.db, input).clone())
    }

    pub fn body_scope_graph(
        &self,
        file_id: FileId,
        boundary_id: BoundaryId,
    ) -> Option<crate::handle::EvictableBodySemHandle<lignin_sem::BodyScopeGraph>> {
        let input = self.boundary_block_input(file_id, boundary_id)?;
        Some(body_scope_graph_query(&self.db, input).clone())
    }

    /// 展现层延迟坐标解析：使用真实语言 `static_token_text`、支持 Warm 驱逐态回盘重算并按文件缓存 `LineIndex`
    pub fn resolve_spans(&self, ids: &[CanonicalAstId]) -> Vec<ResolvedSpan> {
        let mut out = Vec::with_capacity(ids.len());
        let mut line_index_cache: BTreeMap<FileId, (Arc<str>, LineIndex)> = BTreeMap::new();
        let langs = self.db.shared().languages.read().clone();

        for cid in ids {
            let Some(entry) = self.vfs.entry(cid.file) else {
                continue;
            };
            let lang_id = self
                .file_skeleton_input(cid.file)
                .map(|sk| *sk.language(&self.db));
            let syntax_drv = lang_id.and_then(|lid| langs.get(&lid).map(|b| b.syntax.clone()));
            let static_lookup = |k: u16| -> Option<&str> {
                syntax_drv.as_ref().and_then(|d| d.static_token_text(k))
            };

            let byte_off = if let Some(tree) = self.trees.get(&cid.file) {
                if cid.boundary == BoundaryId::ROOT {
                    let ast_ids = LocalAstIdMap::build(BoundaryId::ROOT, &tree.live_root);
                    ast_ids
                        .local_to_node
                        .get(cid.local.0 as usize)
                        .and_then(|&nid| {
                            byte_offset_of_node(
                                &tree.live_root.arena,
                                tree.live_root.node,
                                nid,
                                &static_lookup,
                            )
                        })
                        .unwrap_or(0)
                } else if let Some(be) = tree
                    .boundaries
                    .entries
                    .iter()
                    .find(|e| e.id == cid.boundary)
                {
                    let local_off = be
                        .ast_ids
                        .local_to_node
                        .get(cid.local.0 as usize)
                        .and_then(|&nid| {
                            byte_offset_of_node(
                                &be.subtree.arena,
                                be.subtree.node,
                                nid,
                                &static_lookup,
                            )
                        })
                        .unwrap_or(0);
                    be.tight_range.start.0 + local_off
                } else {
                    0
                }
            } else if let Some(blk) = self.boundary_block_input(cid.file, cid.boundary) {
                let sub = materialize_green(&self.db, blk.subtree(&self.db));
                let ast_ids = LocalAstIdMap::build(cid.boundary, &sub);
                ast_ids
                    .local_to_node
                    .get(cid.local.0 as usize)
                    .and_then(|&nid| byte_offset_of_node(&sub.arena, sub.node, nid, &static_lookup))
                    .unwrap_or(0)
            } else {
                0
            };

            if !line_index_cache.contains_key(&cid.file)
                && let Ok(text) = self.vfs.load_or_verify_text(cid.file)
            {
                let idx = LineIndex::new(&text);
                line_index_cache.insert(cid.file, (text, idx));
            }
            let line_col = line_index_cache
                .get(&cid.file)
                .map(|(text, idx)| {
                    idx.line_col_utf8(lignin_base::TextSize(byte_off.min(text.len() as u32)))
                })
                .unwrap_or_default();
            out.push(ResolvedSpan {
                file: cid.file,
                path: entry.path.clone(),
                line_col,
            });
        }
        out
    }
}

impl IncrementalFactSource for WorkspaceSnapshot {
    fn pull_dirty_slices(
        &self,
        _since_rev: RevisionToken,
        active_preds: &CanonicalPredicateSet,
    ) -> DirtySliceBatch {
        let mut slices = Vec::new();
        for (&(fid, bid), &block_in) in self.boundary_block_inputs.iter() {
            for &pk in active_preds.0.iter() {
                let slice = boundary_edb_facts_query(&self.db, block_in, pk).clone();
                if !slice.rows.is_empty() {
                    slices.push((fid, bid, slice));
                }
            }
        }
        DirtySliceBatch {
            revision: self.revision,
            slices,
        }
    }

    fn resolve_canonical_id(&self, id: SessionAstId) -> CanonicalAstId {
        CanonicalAstId::new(
            FileId(id.boundary_intern().0),
            BoundaryId::ROOT,
            id.local_index(),
        )
    }

    fn materialize_boundary(
        &self,
        file: FileId,
        boundary: BoundaryId,
    ) -> Result<GreenSubtree, RematerializeError> {
        let Some(blk) = self.boundary_block_input(file, boundary) else {
            return Err(RematerializeError::IoError(
                format!("unknown boundary {file:?}/{boundary:?}").into(),
            ));
        };
        let handle = blk.subtree(&self.db);
        if let Some(t) = handle.load() {
            return Ok((*t).clone());
        }
        let res = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| {
            materialize_green(&self.db, handle)
        }));
        res.map_err(|_| RematerializeError::ExternalDrift { file })
    }
}

/// 批量原子事务上下文（规格 06 §4.1）
pub struct WorkspaceTransaction<'a> {
    ws: &'a mut Workspace,
    pending: Vec<(VfsPath, RootKind, LanguageId, String)>,
}

impl<'a> WorkspaceTransaction<'a> {
    pub fn set_file(
        &mut self,
        path: VfsPath,
        root_kind: RootKind,
        language_id: LanguageId,
        content: impl Into<String>,
    ) {
        self.pending.push((path, root_kind, language_id, content.into()));
    }

    pub fn commit(self) -> Vec<FileId> {
        let mut ids = Vec::with_capacity(self.pending.len());
        for (path, rk, lang, content) in self.pending {
            let fid = self.ws.add_file_inner(path, None, rk, lang, &content, false);
            ids.push(fid);
        }
        self.ws.revision += 1;
        self.ws.shared.vfs.store(Arc::new(self.ws.vfs.snapshot()));
        ids
    }
}

pub struct Workspace {
    vfs: Vfs,
    shared: Arc<DbSharedState>,
    db: LigninDatabase,
    languages: BTreeMap<LanguageId, LanguageBundle>,
    trees: BTreeMap<FileId, LigninFileTree>,
    file_langs: BTreeMap<FileId, LanguageId>,
    skeletons: BTreeMap<FileId, EvictableGreenHandle>,
    file_skeleton_inputs: BTreeMap<FileId, FileSkeletonInput>,
    boundary_block_inputs: BTreeMap<(FileId, BoundaryId), BoundaryBlockInput>,
    workspace_layout_input: Option<crate::db::WorkspaceLayoutInput>,
    disk_cache: Option<Arc<DiskCache>>,
    revision: u64,
    /// 可观测计数器：用于验证防火墙 1（函数体内编辑零写入 `FileSkeletonInput`）
    pub skeleton_write_count: usize,
    pub block_write_counts: BTreeMap<(FileId, BoundaryId), usize>,
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}

impl Workspace {
    pub fn new() -> Self {
        Self::with_lru_budget(64 * 1024 * 1024)
    }

    pub fn with_lru_budget(budget_bytes: usize) -> Self {
        let vfs = Vfs::new();
        let shared = Arc::new(DbSharedState::new(vfs.snapshot(), budget_bytes));
        let db = LigninDatabase::new(shared.clone());
        Self {
            vfs,
            shared,
            db,
            languages: BTreeMap::new(),
            trees: BTreeMap::new(),
            file_langs: BTreeMap::new(),
            skeletons: BTreeMap::new(),
            file_skeleton_inputs: BTreeMap::new(),
            boundary_block_inputs: BTreeMap::new(),
            workspace_layout_input: None,
            disk_cache: None,
            revision: 0,
            skeleton_write_count: 0,
            block_write_counts: BTreeMap::new(),
        }
    }

    pub fn attach_disk_cache(&mut self, cache: Arc<DiskCache>) {
        *self.shared.disk_cache.write() = Some(Arc::clone(&cache));
        self.disk_cache = Some(cache);
    }

    /// 写入/更新 `WorkspaceLayoutInput`（固定 `Durability::MEDIUM`，隔离普通源码编辑，规格 06 §1）
    pub fn set_workspace_layout(&mut self, layout: crate::project::WorkspaceLayout) -> crate::db::WorkspaceLayoutInput {
        let arc = Arc::new(layout);
        if let Some(existing) = self.workspace_layout_input {
            existing
                .set_layout(&mut self.db)
                .with_durability(Durability::MEDIUM)
                .to(arc);
            existing
        } else {
            let input = crate::db::WorkspaceLayoutInput::builder(arc)
                .durability(Durability::MEDIUM)
                .new(&self.db);
            self.workspace_layout_input = Some(input);
            input
        }
    }

    pub fn workspace_layout_input(&self) -> Option<crate::db::WorkspaceLayoutInput> {
        self.workspace_layout_input
    }

    pub fn register_language(&mut self, bundle: LanguageBundle) {
        self.languages.insert(bundle.language_id, bundle.clone());
        self.shared
            .languages
            .write()
            .insert(bundle.language_id, bundle);
    }

    /// 注册 Tier B 扩展 Hook 与聚合插件摘要（规格 09 §2, §4）
    pub fn set_tier_b_plugin_digest(&mut self, digest: Digest32) {
        *self.shared.tier_b_plugin_digest.write() = digest;
    }

    pub fn register_member_hook(&mut self, hook: Arc<dyn lignin_sem::MemberResolutionHook>) {
        self.shared.member_hooks.write().push(hook);
    }

    pub fn register_type_hook(&mut self, hook: Arc<dyn lignin_sem::TypeReductionHook>) {
        self.shared.type_hooks.write().push(hook);
    }

    pub fn register_macro_hook(&mut self, hook: Arc<dyn lignin_sem::MacroExpansionHook>) {
        self.shared.macro_hooks.write().push(hook);
    }

    pub fn register_preprocess_hook(&mut self, hook: Arc<dyn lignin_sem::PreprocessSourceHook>) {
        self.shared.preprocess_hooks.write().push(hook);
    }

    /// Tier A：运行时直接编译第三方 `.lig` 文法为原生机器码并注册为动态语言包（规格 09 §1）
    #[cfg(all(feature = "jit", not(target_arch = "wasm32")))]
    pub fn register_dynamic_lig_grammar(
        &mut self,
        language_id: LanguageId,
        lig_source: &str,
    ) -> Result<(), String> {
        let surface = lignin_bootstrap_stage0::decode_stage0(lig_source)?;
        let lowered = lignin_grammar_lower::lower_grammar(lig_source.as_bytes(), &surface)
            .map_err(|e| format!("lower error: {e:?}"))?;
        let jit = lignin_lir_cranelift::compile_lir_jit(&lowered.lir, Some(&lowered.compiled))
            .map_err(|e| format!("cranelift jit error: {e:?}"))?;
        let dyn_lang = lignin_lir_cranelift::DynamicLigLanguage::new(
            language_id,
            lig_source.as_bytes(),
            jit,
        );
        self.register_language(LanguageBundle {
            language_id,
            syntax: Arc::new(dyn_lang),
            semantic: None,
            facts: None,
            cfg_kinds: lignin_sem::CfgSyntaxKinds::default(),
        });
        Ok(())
    }

    pub fn shared(&self) -> &Arc<DbSharedState> {
        &self.shared
    }

    pub fn db(&self) -> &LigninDatabase {
        &self.db
    }

    pub fn parse_count(&self) -> usize {
        self.shared.parse_count()
    }

    pub fn reset_parse_count(&self) {
        self.shared.reset_parse_count();
    }

    fn durability_for(root_kind: RootKind) -> Durability {
        match root_kind {
            RootKind::Stdlib | RootKind::Library => Durability::HIGH,
            RootKind::Workspace | RootKind::Generated => Durability::LOW,
        }
    }

    pub fn add_file(
        &mut self,
        path: VfsPath,
        root_kind: RootKind,
        language_id: LanguageId,
        content: &str,
    ) -> FileId {
        let fid = self.add_file_inner(path, None, root_kind, language_id, content, true);
        self.revision += 1;
        fid
    }

    pub fn add_disk_file(
        &mut self,
        os_path: &std::path::Path,
        root_kind: RootKind,
        language_id: LanguageId,
    ) -> std::io::Result<FileId> {
        let canon = std::fs::canonicalize(os_path)?;
        let content = std::fs::read_to_string(&canon)?;
        let vpath = VfsPath::from_os_path(&canon);
        let fid = self.add_file_inner(vpath, Some(canon), root_kind, language_id, &content, true);
        self.revision += 1;
        Ok(fid)
    }

    /// CI 热启动水合：命中 `DiskCache` 的 `L1CoreKey` 时跳过 `parse_file`（`parse_count == 0`），直接构造预驱逐态 Salsa Inputs
    pub fn add_file_hydrated(
        &mut self,
        path: VfsPath,
        root_kind: RootKind,
        language_id: LanguageId,
        content: &str,
        grammar_digest: Digest32,
        lignin_version: u32,
    ) -> (FileId, bool) {
        let fid = self.vfs.set_file_str(path, root_kind, content);
        self.file_langs.insert(fid, language_id);
        let content_hash = self.vfs.snapshot().entry(fid).unwrap().content_hash;
        let l1_key = L1CoreKey {
            lignin_version,
            grammar_digest,
            syntax_target_hash: 0,
            file_content_hash: content_hash,
        };
        if let Some(ref cache) = self.disk_cache
            && let Ok(Some(hdr)) = cache.get_l1_header(l1_key)
        {
            let dur = Self::durability_for(root_kind);
            let sk_dig = lignin_base::StructuralDigest128(hdr.skeleton_digest);
            let sk_handle = EvictableGreenHandle::new_evicted(fid, BoundaryId::ROOT, sk_dig);
            let sk_ids = EvictableAstIdMapHandle::new_evicted(fid, BoundaryId::ROOT, sk_dig);
            self.shared.registry.register(&sk_handle);
            self.shared.registry.register_ast_ids(&sk_ids);

            let metas: Arc<[SkeletonBoundaryMeta]> = hdr
                .boundaries
                .iter()
                .map(|b| SkeletonBoundaryMeta {
                    boundary_id: b.id(),
                    has_self_attr_write: b.has_self_attr_write,
                })
                .collect();
            let sk_in = FileSkeletonInput::builder(
                fid,
                language_id,
                sk_handle.clone(),
                metas,
                sk_ids,
                Arc::from([]),
            )
            .durability(dur)
            .new(&self.db);
            self.file_skeleton_inputs.insert(fid, sk_in);
            self.skeletons.insert(fid, sk_handle);

            for bm in &hdr.boundaries {
                let bid = bm.id();
                let bdig = bm.structural_digest();
                let bh = EvictableGreenHandle::new_evicted(fid, bid, bdig);
                let bids = EvictableAstIdMapHandle::new_evicted(fid, bid, bdig);
                self.shared.registry.register(&bh);
                self.shared.registry.register_ast_ids(&bids);
                let local_imports: Arc<[RawImportSpec]> = bm
                    .local_imports
                    .iter()
                    .map(|s| RawImportSpec {
                        specifier: s.clone().into_boxed_str(),
                        relative_level: 0,
                    })
                    .collect();
                let bin = BoundaryBlockInput::builder(fid, bid, language_id, bh, bids, local_imports)
                    .durability(dur)
                    .new(&self.db);
                self.boundary_block_inputs.insert((fid, bid), bin);
            }

            self.shared.vfs.store(Arc::new(self.vfs.snapshot()));
            self.revision += 1;
            return (fid, true);
        }

        // 未命中磁盘缓存：正常解析并写入 L1FileHeader 供下次热启动复用
        let fid = self.add_file_inner(
            self.vfs.snapshot().entry(fid).unwrap().path.clone(),
            None,
            root_kind,
            language_id,
            content,
            true,
        );
        if let Some(ref cache) = self.disk_cache
            && let Some(tree) = self.trees.get(&fid)
        {
            let boundaries = tree
                .boundaries
                .entries
                .iter()
                .map(|be| {
                    L1BoundaryMeta::new(
                        be.id,
                        be.rule_id,
                        be.subtree.arena.structural_digest,
                        be.has_self_attr_write,
                    )
                })
                .collect();
            let hdr = L1FileHeader {
                skeleton_digest: tree.erased_skeleton.arena.structural_digest.0,
                boundaries,
            };
            let _ = cache.put_l1_header(l1_key, &hdr);
        }
        self.revision += 1;
        (fid, false)
    }

    fn add_file_inner(
        &mut self,
        path: VfsPath,
        os_path: Option<std::path::PathBuf>,
        root_kind: RootKind,
        language_id: LanguageId,
        content: &str,
        update_shared_vfs: bool,
    ) -> FileId {
        let fid =
            self.vfs
                .set_file_bytes_with_os_path(path, os_path, root_kind, content.as_bytes());
        self.file_langs.insert(fid, language_id);
        if update_shared_vfs {
            self.shared.vfs.store(Arc::new(self.vfs.snapshot()));
        }

        if let Some(bundle) = self.languages.get(&language_id) {
            self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
            let tree = bundle.syntax.parse_file(content, None);
            let dur = Self::durability_for(root_kind);

            let sk_handle = EvictableGreenHandle::new_resident(
                fid,
                BoundaryId::ROOT,
                tree.erased_skeleton.clone(),
            );
            let sk_ids_map = LocalAstIdMap::build(BoundaryId::ROOT, &tree.erased_skeleton);
            let raw_imports: Arc<[RawImportSpec]> = if let Some(ref sem) = bundle.semantic {
                let ctx = lignin_sem::SemanticBuildCtx {
                    file_id: fid,
                    boundary_id: BoundaryId::ROOT,
                    ast_ids: &sk_ids_map,
                    interner: &self.shared.interner,
                };
                let iface = sem.extract_module_interface(&ctx, &tree.erased_skeleton);
                iface
                    .imports
                    .into_iter()
                    .map(|(sym, _)| {
                        let s = self.shared.interner.resolve(sym);
                        let rel = s.bytes().take_while(|&b| b == b'.').count() as u8;
                        RawImportSpec {
                            specifier: s.as_ref().into(),
                            relative_level: rel,
                        }
                    })
                    .collect()
            } else {
                Arc::from([])
            };
            let sk_ids_handle = EvictableAstIdMapHandle::new_resident(
                fid,
                BoundaryId::ROOT,
                tree.erased_skeleton.arena.structural_digest,
                sk_ids_map,
            );
            self.shared.registry.register(&sk_handle);
            self.shared.registry.register_ast_ids(&sk_ids_handle);
            let sk_approx = tree.erased_skeleton.arena.nodes.len() * 12
                + tree.erased_skeleton.arena.token_text.len();
            self.shared
                .lru
                .record((fid, BoundaryId::ROOT, 0), Arc::new(sk_handle.clone()), sk_approx);

            let metas: Arc<[SkeletonBoundaryMeta]> = tree
                .boundaries
                .entries
                .iter()
                .map(|be| SkeletonBoundaryMeta {
                    boundary_id: be.id,
                    has_self_attr_write: be.has_self_attr_write,
                })
                .collect();

            if let Some(&existing) = self.file_skeleton_inputs.get(&fid) {
                existing
                    .set_erased_skeleton(&mut self.db)
                    .with_durability(dur)
                    .to(sk_handle.clone());
                existing
                    .set_boundary_metas(&mut self.db)
                    .with_durability(dur)
                    .to(metas);
                existing
                    .set_skeleton_ast_ids(&mut self.db)
                    .with_durability(dur)
                    .to(sk_ids_handle);
                existing
                    .set_raw_imports(&mut self.db)
                    .with_durability(dur)
                    .to(raw_imports);
            } else {
                let sk_in = FileSkeletonInput::builder(
                    fid,
                    language_id,
                    sk_handle.clone(),
                    metas,
                    sk_ids_handle,
                    raw_imports,
                )
                .durability(dur)
                .new(&self.db);
                self.file_skeleton_inputs.insert(fid, sk_in);
            }
            self.skeleton_write_count += 1;
            self.skeletons.insert(fid, sk_handle);

            // 注册各 @boundary 块级输入（含纯语法 `local_imports` 与正确 Durability）
            for be in tree.boundaries.entries.iter() {
                let bh = EvictableGreenHandle::new_resident(fid, be.id, be.subtree.clone());
                let bih = EvictableAstIdMapHandle::new_resident(
                    fid,
                    be.id,
                    be.subtree.arena.structural_digest,
                    (*be.ast_ids).clone(),
                );
                self.shared.registry.register(&bh);
                self.shared.registry.register_ast_ids(&bih);
                let b_approx = be.subtree.arena.nodes.len() * 12 + 32;
                self.shared
                    .lru
                    .record((fid, be.id, 0), Arc::new(bh.clone()), b_approx);
                let local_imports: Arc<[RawImportSpec]> = be
                    .local_imports
                    .iter()
                    .map(|li| RawImportSpec {
                        specifier: li.specifier.clone(),
                        relative_level: li.relative_level,
                    })
                    .collect();

                if let Some(&existing_blk) = self.boundary_block_inputs.get(&(fid, be.id)) {
                    existing_blk
                        .set_subtree(&mut self.db)
                        .with_durability(dur)
                        .to(bh);
                    existing_blk
                        .set_ast_ids(&mut self.db)
                        .with_durability(dur)
                        .to(bih);
                    existing_blk
                        .set_local_imports(&mut self.db)
                        .with_durability(dur)
                        .to(local_imports);
                } else {
                    let blk_in = BoundaryBlockInput::builder(
                        fid,
                        be.id,
                        language_id,
                        bh,
                        bih,
                        local_imports,
                    )
                    .durability(dur)
                    .new(&self.db);
                    self.boundary_block_inputs.insert((fid, be.id), blk_in);
                }
                *self.block_write_counts.entry((fid, be.id)).or_insert(0) += 1;
            }

            // 如果文件没有边界，为 ROOT 建一个默认块供按需查询统一访问
            if tree.boundaries.entries.is_empty() {
                let root_ids = LocalAstIdMap::build(BoundaryId::ROOT, &tree.live_root);
                let bh = EvictableGreenHandle::new_resident(
                    fid,
                    BoundaryId::ROOT,
                    tree.live_root.clone(),
                );
                let bih = EvictableAstIdMapHandle::new_resident(
                    fid,
                    BoundaryId::ROOT,
                    tree.live_root.arena.structural_digest,
                    root_ids,
                );
                let blk_in = BoundaryBlockInput::builder(
                    fid,
                    BoundaryId::ROOT,
                    language_id,
                    bh,
                    bih,
                    Arc::from([]),
                )
                .durability(dur)
                .new(&self.db);
                self.boundary_block_inputs.insert((fid, BoundaryId::ROOT), blk_in);
            }

            self.trees.insert(fid, tree);
        }
        fid
    }

    /// 增量文本编辑入口（`SyntaxIngestionLayer`）：
    /// 命中单一 `@boundary` 且骨架摘要/边界清单不变时仅写入该 `BoundaryBlockInput`，
    /// 对 `FileSkeletonInput` 与其余块零写入（防火墙 1）！
    pub fn edit_file(&mut self, file_id: FileId, range: TextRange, replacement: &str) {
        let Some(entry) = self.vfs.snapshot().entry(file_id).cloned() else {
            return;
        };
        let Some(old_text) = entry.text.as_deref() else {
            return;
        };
        let start = (range.start.0 as usize).min(old_text.len());
        let end = (range.end.0 as usize).min(old_text.len()).max(start);
        let mut new_text = String::with_capacity(old_text.len() - (end - start) + replacement.len());
        new_text.push_str(&old_text[..start]);
        new_text.push_str(replacement);
        new_text.push_str(&old_text[end..]);

        self.vfs
            .set_file_bytes_with_os_path(entry.path.clone(), entry.os_path, entry.root_kind, new_text.as_bytes());
        self.shared.vfs.store(Arc::new(self.vfs.snapshot()));

        let Some(&lang_id) = self.file_langs.get(&file_id) else {
            self.revision += 1;
            return;
        };
        let Some(bundle) = self.languages.get(&lang_id).cloned() else {
            self.revision += 1;
            return;
        };

        let edit = lignin_syntax::TextEdit {
            range,
            replacement: replacement.to_string(),
        };

        // Tier 1：尝试原位单块增量重解析（零全量重解析、零骨架写入、零兄弟块写入）
        if let Some(old_tree) = self.trees.get(&file_id)
            && !old_tree.boundaries.entries.is_empty()
        {
            let outcome = lignin_syntax::reparse_tier1(
                &new_text,
                &old_tree.boundaries,
                &edit,
                |rule_id, slice, entry_state, term| {
                    self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
                    let enc = entry_state.encode();
                    let out = bundle.syntax.parse_boundary(rule_id, slice, &enc, term);
                    lignin_syntax::BoundaryReparseResult {
                        subtree: out.subtree,
                        ast_ids: out.ast_ids,
                        new_end: out.new_end,
                        exit_state: lignin_syntax::ParseBoundaryState::decode(&out.exit_state),
                        termination: out.termination,
                        popped_col: out.popped_col,
                        has_self_attr_write: out.has_self_attr_write,
                        local_imports: out.local_imports,
                    }
                },
            );
            if let lignin_syntax::Tier1Outcome::Applied {
                boundary_id,
                skeleton_dirty,
                updated_table,
                updated_entry,
            } = outcome
                && !skeleton_dirty
            {
                let bh = EvictableGreenHandle::new_resident(
                    file_id,
                    boundary_id,
                    updated_entry.subtree.clone(),
                );
                let bih = EvictableAstIdMapHandle::new_resident(
                    file_id,
                    boundary_id,
                    updated_entry.subtree.arena.structural_digest,
                    (*updated_entry.ast_ids).clone(),
                );
                self.shared.registry.register(&bh);
                self.shared.registry.register_ast_ids(&bih);
                let dur = Self::durability_for(entry.root_kind);
                let local_imports: Arc<[RawImportSpec]> = updated_entry
                    .local_imports
                    .iter()
                    .map(|li| RawImportSpec {
                        specifier: li.specifier.clone(),
                        relative_level: li.relative_level,
                    })
                    .collect();
                if let Some(&blk_in) = self.boundary_block_inputs.get(&(file_id, boundary_id)) {
                    blk_in.set_subtree(&mut self.db).with_durability(dur).to(bh);
                    blk_in.set_ast_ids(&mut self.db).with_durability(dur).to(bih);
                    blk_in
                        .set_local_imports(&mut self.db)
                        .with_durability(dur)
                        .to(local_imports);
                    *self
                        .block_write_counts
                        .entry((file_id, boundary_id))
                        .or_insert(0) += 1;
                }
                if let Some(t) = self.trees.get_mut(&file_id) {
                    t.boundaries = updated_table;
                }
                self.revision += 1;
                return;
            }
        }

        // Tier 2：传入既有边界表做结构化跳块复用（零重复解析未改动函数体）
        let reuse_ctx = self.trees.get(&file_id).map(|old_tree| {
            lignin_std::DynBoundaryReuseCtx {
                prev_tree: Arc::new(old_tree.clone()),
                edit_old_end: range.end.0,
                delta: edit.delta_bytes(),
            }
        });
        self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
        let new_tree = bundle.syntax.parse_file(&new_text, reuse_ctx.as_ref());

        let old_digests: std::collections::HashMap<BoundaryId, lignin_base::StructuralDigest128> = self
            .trees
            .get(&file_id)
            .map(|t| {
                t.boundaries
                    .entries
                    .iter()
                    .map(|e| (e.id, e.subtree.arena.structural_digest))
                    .collect()
            })
            .unwrap_or_default();

        let same_skeleton = self.trees.get(&file_id).is_some_and(|old_tree| {
            old_tree.erased_skeleton.arena.structural_digest
                == new_tree.erased_skeleton.arena.structural_digest
                && old_tree.boundaries.entries.len() == new_tree.boundaries.entries.len()
                && old_tree
                    .boundaries
                    .entries
                    .iter()
                    .zip(new_tree.boundaries.entries.iter())
                    .all(|(a, b)| a.id == b.id && a.has_self_attr_write == b.has_self_attr_write)
        });

        let dur = Self::durability_for(entry.root_kind);
        if !same_skeleton {
            let sk_handle = EvictableGreenHandle::new_resident(
                file_id,
                BoundaryId::ROOT,
                new_tree.erased_skeleton.clone(),
            );
            let sk_ids_map = LocalAstIdMap::build(BoundaryId::ROOT, &new_tree.erased_skeleton);
            let sk_ids_handle = EvictableAstIdMapHandle::new_resident(
                file_id,
                BoundaryId::ROOT,
                new_tree.erased_skeleton.arena.structural_digest,
                sk_ids_map,
            );
            self.shared.registry.register(&sk_handle);
            self.shared.registry.register_ast_ids(&sk_ids_handle);
            let metas: Arc<[SkeletonBoundaryMeta]> = new_tree
                .boundaries
                .entries
                .iter()
                .map(|be| SkeletonBoundaryMeta {
                    boundary_id: be.id,
                    has_self_attr_write: be.has_self_attr_write,
                })
                .collect();
            if let Some(&existing) = self.file_skeleton_inputs.get(&file_id) {
                existing
                    .set_erased_skeleton(&mut self.db)
                    .with_durability(dur)
                    .to(sk_handle.clone());
                existing
                    .set_boundary_metas(&mut self.db)
                    .with_durability(dur)
                    .to(metas);
                existing
                    .set_skeleton_ast_ids(&mut self.db)
                    .with_durability(dur)
                    .to(sk_ids_handle);
            } else {
                let sk_in = FileSkeletonInput::builder(
                    file_id,
                    lang_id,
                    sk_handle.clone(),
                    metas,
                    sk_ids_handle,
                    Arc::from([]),
                )
                .durability(dur)
                .new(&self.db);
                self.file_skeleton_inputs.insert(file_id, sk_in);
            }
            self.skeleton_write_count += 1;
            self.skeletons.insert(file_id, sk_handle);
        }

        // 防火墙 1：仅写入新增或结构摘要变化的 BoundaryBlockInput（零写入未改动块）
        for new_be in new_tree.boundaries.entries.iter() {
            if old_digests.get(&new_be.id) == Some(&new_be.subtree.arena.structural_digest) {
                continue;
            }
            let bh = EvictableGreenHandle::new_resident(
                file_id,
                new_be.id,
                new_be.subtree.clone(),
            );
            let bih = EvictableAstIdMapHandle::new_resident(
                file_id,
                new_be.id,
                new_be.subtree.arena.structural_digest,
                (*new_be.ast_ids).clone(),
            );
            self.shared.registry.register(&bh);
            self.shared.registry.register_ast_ids(&bih);
            let local_imports: Arc<[RawImportSpec]> = new_be
                .local_imports
                .iter()
                .map(|li| RawImportSpec {
                    specifier: li.specifier.clone(),
                    relative_level: li.relative_level,
                })
                .collect();
            if let Some(&blk_in) = self.boundary_block_inputs.get(&(file_id, new_be.id)) {
                blk_in.set_subtree(&mut self.db).with_durability(dur).to(bh);
                blk_in.set_ast_ids(&mut self.db).with_durability(dur).to(bih);
                blk_in
                    .set_local_imports(&mut self.db)
                    .with_durability(dur)
                    .to(local_imports);
            } else {
                let blk_in = BoundaryBlockInput::builder(
                    file_id,
                    new_be.id,
                    lang_id,
                    bh,
                    bih,
                    local_imports,
                )
                .durability(dur)
                .new(&self.db);
                self.boundary_block_inputs.insert((file_id, new_be.id), blk_in);
            }
            *self
                .block_write_counts
                .entry((file_id, new_be.id))
                .or_insert(0) += 1;
        }
        self.trees.insert(file_id, new_tree);
        self.revision += 1;
    }

    /// 仅驱逐指定文件的 Hot 文本、Live Tree 与该文件在 LRU 中的句柄（不误伤其余文件，模拟单文件 Warm/Cold 状态）
    pub fn evict_file_to_warm(&mut self, file_id: FileId, also_evict_text: bool) {
        self.trees.remove(&file_id);
        self.shared.lru.evict_file(file_id);
        if also_evict_text {
            self.vfs.evict_text(file_id);
            self.shared.vfs.store(Arc::new(self.vfs.snapshot()));
        }
    }

    pub fn transaction<F>(&mut self, f: F) -> Vec<FileId>
    where
        F: FnOnce(&mut WorkspaceTransaction<'_>),
    {
        let mut tx = WorkspaceTransaction {
            ws: self,
            pending: Vec::new(),
        };
        f(&mut tx);
        tx.commit()
    }

    pub fn snapshot(&self) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            vfs: self.vfs.snapshot(),
            db: self.db.clone(),
            revision: RevisionToken(self.revision),
            trees: Arc::new(self.trees.clone()),
            skeletons: Arc::new(self.skeletons.clone()),
            file_skeleton_inputs: Arc::new(self.file_skeleton_inputs.clone()),
            boundary_block_inputs: Arc::new(self.boundary_block_inputs.clone()),
        }
    }

    pub fn revision(&self) -> RevisionToken {
        RevisionToken(self.revision)
    }
}
