//! Workspace updates, syntax ingestion, immutable snapshots and incremental Datalog sessions.

mod interfaces;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use lignin_base::{
    BoundaryId, CanonicalAstId, CanonicalPredicateKey, Diagnostic, DiagnosticCode, Digest32,
    FileId, LanguageId, LineCol, LineIndex, NodeId, Severity, TextRange, TextSize,
};
use lignin_ql::{
    BoundaryInternTable, CanonicalPredicateSet, DatalogEngine, DirtySliceBatch, FactTuple,
    IncrementalFactSource, RematerializeError, RevisionToken, SessionAgnosticFactSlice,
};
use lignin_syntax::{DecodedSlot, GreenSubtree, LigninFileTree, LocalAstIdMap};
use salsa::{Durability, Setter};

use crate::cache::{
    DiskCache, L1BoundaryMeta, L1CoreKey, L1FactSliceKey, L1FileHeader, pack_fact_slice_envelope,
    relocate_fact_slice_envelope,
};
use crate::db::{
    BoundaryBlockInput, DbSharedState, FileSkeletonInput, LanguageBundle, LigninDatabase, LigninDb,
    RawImportSpec, SkeletonBoundaryMeta, body_scope_graph_query, boundary_edb_facts_query,
    materialize_green, module_interface_query,
};
use crate::handle::{EvictableAstIdMapHandle, EvictableGreenHandle};
use crate::vfs::{RootKind, Vfs, VfsPath, VfsSnapshot};

/// Bridges demand-driven Salsa queries and incremental Datalog updates. Shared slices skip
/// diffing via `Arc::ptr_eq`. Changed slices are packed and compared in linear time.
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

        if old_packed.is_empty() {
            if !new_slice.rows.is_empty() {
                self.applied.insert(key, (rev, new_slice));
            }
            return Some((new_packed, Vec::new()));
        }

        // Merge the two sorted slices in one pass to find additions and removals.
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

        if new_slice.rows.is_empty() {
            self.applied.remove(&key);
        } else {
            self.applied.insert(key, (rev, new_slice));
        }
        Some((added, removed))
    }
    /// Retracts `(file, boundary, predicate)` slices missing from this snapshot so deleting a
    /// file or function leaves no stale tuples.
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

/// An independent Datalog session. Multiple sessions can share one Salsa database.
pub struct DatalogSession {
    pub bridge: DatalogBridge,
    pub engine: DatalogEngine,
    pub last_revision: RevisionToken,
    names: BTreeMap<CanonicalPredicateKey, String>,
    active: CanonicalPredicateSet,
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
            names: BTreeMap::new(),
            active: CanonicalPredicateSet::default(),
        }
    }

    pub fn run_program(
        snap: &WorkspaceSnapshot,
        program: &lignin_ql::LigqProgram,
    ) -> Result<Self, lignin_ql::DatalogError> {
        let mut session = Self::new();
        for r in program
            .rules
            .iter()
            .chain(program.queries.iter().map(|q| &q.rule))
            .chain(program.rewrites.iter().map(|r| &r.when_rule))
        {
            session.engine.add_rule(r.clone());
        }
        session.engine.register_sem_type_functors(
            snap.db.shared().types.clone(),
            Arc::default(),
            Arc::default(),
        );
        let names = lignin_ql::active_predicate_names(program);
        let active = CanonicalPredicateSet(names.keys().copied().collect());
        session.sync_from_snapshot(snap, &names, &active)?;
        Ok(session)
    }

    pub fn sync_from_snapshot(
        &mut self,
        snap: &WorkspaceSnapshot,
        pred_names: &BTreeMap<CanonicalPredicateKey, String>,
        active_preds: &CanonicalPredicateSet,
    ) -> Result<(), lignin_ql::DatalogError> {
        if self.names.is_empty() {
            self.engine.stratify()?;
        }
        let since = if &self.active == active_preds && &self.names == pred_names {
            self.last_revision
        } else {
            RevisionToken(0)
        };
        let batch = snap.pull_dirty_slices(since, active_preds);
        let mut added_all = Vec::new();
        let mut removed_all = Vec::new();
        let mut present = std::collections::BTreeSet::new();
        let initial = self.names.is_empty() && self.bridge.applied.is_empty();
        for (fid, bid, slice) in batch.slices {
            if batch.full && !initial {
                present.insert((fid, bid, slice.predicate));
            }
            if let Some(pname) = pred_names.get(&slice.predicate)
                && let Some((add, rem)) =
                    self.bridge
                        .sync_slice(batch.revision, fid, bid, slice.predicate, slice)
            {
                for t in add {
                    if initial {
                        self.engine.insert_edb(pname, t);
                    } else {
                        added_all.push((pname.clone(), t));
                    }
                }
                for t in rem {
                    removed_all.push((pname.clone(), t));
                }
            }
        }
        if batch.full && !initial {
            for (pk, stale_tuples) in self.bridge.retract_absent_keys(&present) {
                if let Some(pname) = self.names.get(&pk) {
                    for t in stale_tuples {
                        removed_all.push((pname.clone(), t));
                    }
                }
            }
        }
        if self.names.is_empty() {
            for (name, tuple) in added_all {
                self.engine.insert_edb(&name, tuple);
            }
            self.engine.evaluate_all()?;
        } else if !added_all.is_empty() || !removed_all.is_empty() {
            self.engine.apply_delta(&added_all, &removed_all)?;
        }
        self.names = pred_names.clone();
        self.active = active_preds.clone();
        self.last_revision = batch.revision;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSpan {
    pub file: FileId,
    pub path: VfsPath,
    pub line_col: LineCol,
}

/// Use each node's first nonvirtual token. Advance past erased stubs by the actual block length
/// to preserve subsequent offsets.
pub(crate) fn node_offsets(
    tree: &GreenSubtree,
    base: u32,
    syntax: &dyn lignin_std::SyntaxDriver,
    stub_len: impl Fn(BoundaryId) -> u32,
) -> (Vec<u32>, Vec<u32>) {
    let arena = &tree.arena;
    let mut tokens = vec![0; arena.tokens.len()];
    let mut offsets = vec![0; arena.nodes.len()];
    let mut cursor = base;
    let mut pending = Vec::new();
    let mut stack = vec![(tree.node, 0usize)];
    pending.push(tree.node);
    offsets[tree.node.0 as usize] = cursor;
    while let Some((node, slot_index)) = stack.pop() {
        let Some(slot) = arena.node_slots(node).get(slot_index) else {
            if pending.last() == Some(&node) {
                pending.pop();
            }
            continue;
        };
        stack.push((node, slot_index + 1));
        match slot.decode() {
            DecodedSlot::LocalNode(raw) => {
                offsets[raw as usize] = cursor;
                pending.push(NodeId(raw));
                stack.push((NodeId(raw), 0));
            }
            DecodedSlot::LocalToken(t) => {
                let (leading, trailing) = arena.split_token_trivia(t);
                for i in leading {
                    cursor += arena.trivia_str(i).len() as u32;
                }
                tokens[t as usize] = cursor;
                let token = arena.token_str(t, |k| syntax.static_token_text(k));
                if !token.is_empty() {
                    for id in pending.drain(..) {
                        offsets[id.0 as usize] = cursor;
                    }
                    cursor += token.len() as u32;
                }
                for i in trailing {
                    cursor += arena.trivia_str(i).len() as u32;
                }
            }
            DecodedSlot::External(i) => cursor += arena.externals[i as usize].text_len().0,
            DecodedSlot::BoundaryStub(i) => {
                cursor += stub_len(arena.boundary_stubs[i as usize].boundary_id)
            }
            _ => {}
        }
    }
    (offsets, tokens)
}

/// Changes published by one workspace transaction. Snapshots share the history,
/// including removed keys so readers can retract rows without scanning the EDB.
#[derive(Default)]
struct RevisionDelta {
    blocks: BTreeSet<(FileId, BoundaryId)>,
    interfaces: BTreeSet<FileId>,
    layout: bool,
}

type RevisionHistory = VecDeque<Arc<RevisionDelta>>;

#[derive(Clone)]
pub struct WorkspaceSnapshot {
    history: Arc<RevisionHistory>,
    interfaces: Arc<OnceLock<interfaces::Interfaces>>,
    pub vfs: VfsSnapshot,
    pub db: LigninDatabase,
    pub revision: RevisionToken,
    trees: Arc<BTreeMap<FileId, LigninFileTree>>,
    skeletons: Arc<BTreeMap<FileId, EvictableGreenHandle>>,
    file_skeleton_inputs: Arc<BTreeMap<FileId, FileSkeletonInput>>,
    boundary_block_inputs: Arc<BTreeMap<(FileId, BoundaryId), BoundaryBlockInput>>,
    ranges: Arc<BTreeMap<(FileId, BoundaryId), TextRange>>,
    diagnostics: Arc<BTreeMap<FileId, Arc<[Diagnostic]>>>,
    core_keys: Arc<BTreeMap<FileId, L1CoreKey>>,
    layout: Option<crate::db::WorkspaceLayoutInput>,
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
            .range((file_id, BoundaryId::ROOT)..=(file_id, BoundaryId(u64::MAX)))
            .map(|((_, b), _)| *b)
            .collect()
    }

    pub fn module_interface(&self, file_id: FileId) -> Option<Arc<lignin_sem::RawModuleInterface>> {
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

    pub fn diagnostics(&self, file: FileId) -> &[Diagnostic] {
        self.diagnostics.get(&file).map_or(&[], Arc::as_ref)
    }

    pub fn layout(&self) -> Option<&crate::project::WorkspaceLayout> {
        self.layout.map(|input| input.layout(&self.db).as_ref())
    }

    /// Resolves spans in input order, building one line index per file and visiting each
    /// requested block once.
    pub fn resolve_spans(&self, ids: &[CanonicalAstId]) -> Vec<ResolvedSpan> {
        let mut grouped = BTreeMap::<FileId, BTreeMap<BoundaryId, Vec<_>>>::new();
        for (index, id) in ids.iter().enumerate() {
            grouped
                .entry(id.file)
                .or_default()
                .entry(id.boundary)
                .or_default()
                .push((index, id.local));
        }
        let mut spans = vec![None; ids.len()];
        for (file, groups) in grouped {
            let Some(entry) = self.vfs.entry(file) else {
                continue;
            };
            let Some(sk) = self.file_skeleton_input(file) else {
                continue;
            };
            let Some(lang) = self
                .db
                .shared()
                .languages
                .read()
                .get(sk.language(&self.db))
                .cloned()
            else {
                continue;
            };
            let text = self
                .vfs
                .load_analysis_text(file)
                .unwrap_or_else(|_| std::panic::resume_unwind(Box::new(salsa::Cancelled::Local)));
            let index = LineIndex::new(&text);
            for (bid, hits) in groups {
                let Some(block) = self.boundary_block_input(file, bid) else {
                    continue;
                };
                let sub = materialize_green(&self.db, block.subtree(&self.db));
                let local = crate::db::materialize_ast_ids(&self.db, block.ast_ids(&self.db));
                let base = self.ranges.get(&(file, bid)).map_or(0, |r| r.start.0);
                let (offsets, tokens) = node_offsets(&sub, base, lang.syntax.as_ref(), |id| {
                    self.ranges.get(&(file, id)).map_or(0, |r| r.len().0)
                });
                let expansion = self.expansion(file, bid);
                for (i, key) in hits {
                    let id = CanonicalAstId::new(file, bid, key);
                    let key = expansion
                        .as_ref()
                        .and_then(|e| e.origins.get(&id))
                        .map_or(key, |source| source.local);
                    let start = if key.0 & 0x4000_0000 != 0 {
                        tokens.get((key.0 & !0x4000_0000) as usize)
                    } else {
                        local.node_of(key).and_then(|n| offsets.get(n.0 as usize))
                    };
                    let Some(&offset) = start else { continue };
                    let offset = offset.min(text.len() as u32);
                    spans[i] = Some(ResolvedSpan {
                        file,
                        path: entry.path.clone(),
                        line_col: entry.original_position(index.line_col_utf8(TextSize(offset))),
                    });
                }
            }
        }
        spans.into_iter().flatten().collect()
    }
}

impl IncrementalFactSource for WorkspaceSnapshot {
    fn pull_dirty_slices(
        &self,
        since_rev: RevisionToken,
        active_preds: &CanonicalPredicateSet,
    ) -> DirtySliceBatch {
        let n = self.revision.0.checked_sub(since_rev.0).unwrap_or(u64::MAX);
        let full = since_rev.0 == 0 || n > self.history.len() as u64;
        let mut delta = RevisionDelta::default();
        let mut slices = Vec::new();
        if !full {
            for step in self.history.iter().rev().take(n as usize) {
                delta.blocks.extend(&step.blocks);
                delta.interfaces.extend(&step.interfaces);
                delta.layout |= step.layout;
            }
            if delta.blocks.is_empty() && !delta.layout && delta.interfaces.is_empty() {
                return DirtySliceBatch {
                    revision: self.revision,
                    full,
                    slices,
                };
            }
            for &(fid, bid) in &delta.blocks {
                if self.boundary_block_inputs.contains_key(&(fid, bid)) {
                    continue;
                }
                for &predicate in &active_preds.0 {
                    slices.push((
                        fid,
                        bid,
                        Arc::new(SessionAgnosticFactSlice {
                            predicate,
                            rows: Default::default(),
                        }),
                    ));
                }
            }
        }
        let shared = self.db.shared();
        let cache = shared.disk_cache.read().clone();
        let mut writes = Vec::new();
        let mut semantic_writes = Vec::new();
        let has_macros = !shared.macro_hooks.read().is_empty();
        let sem = has_macros
            || !shared.preprocess_hooks.read().is_empty()
            || active_preds
                .0
                .iter()
                .any(|&p| lignin_ql::is_sem_predicate(p));
        let empty = interfaces::Interfaces::default();
        let interfaces = if sem { self.interfaces() } else { &empty };
        let affected = interfaces.dependents_of(&delta.interfaces);
        let affected_names = affected
            .iter()
            .filter_map(|id| self.layout()?.units.get(id).map(|u| &u.canonical_name))
            .collect::<BTreeSet<_>>();
        let edited = delta
            .blocks
            .iter()
            .map(|&(file, _)| file)
            .collect::<BTreeSet<_>>();
        let global = full || sem && (delta.layout || !affected.is_empty());
        let files = if global {
            self.file_skeleton_inputs
                .keys()
                .copied()
                .collect::<Vec<_>>()
        } else {
            edited.iter().copied().collect()
        };
        let collect_file = |snap: &WorkspaceSnapshot, &fid: &FileId| {
            let mut slices = Vec::new();
            let mut writes = Vec::new();
            let mut semantic_writes = Vec::new();
            let blocks = snap.boundary_ids_for_file(fid);
            if blocks.is_empty() {
                return (slices, writes, semantic_writes);
            }
            let interface_changed = delta.layout
                || delta.interfaces.contains(&fid)
                || interfaces
                    .files
                    .get(&fid)
                    .is_some_and(|id| affected.contains(id));
            let mut local_deps = BTreeMap::new();
            if sem {
                for &bid in &blocks {
                    local_deps.insert(bid, interfaces.local_imports(snap, fid, bid));
                }
            }
            let units: Vec<_> = local_deps
                .values()
                .flat_map(|d| d.iter().map(|(n, h)| (n.clone(), *h)))
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect();
            let mut projected_blocks = BTreeMap::new();
            for &pk in &active_preds.0 {
                let semantic = has_macros
                    || lignin_ql::is_sem_predicate(pk)
                    || snap
                        .vfs
                        .entry(fid)
                        .is_some_and(|e| e.preprocessed.is_some());
                let changed = |bid: &BoundaryId| {
                    full || delta.blocks.contains(&(fid, *bid))
                        || semantic
                            && (interface_changed
                                || local_deps.get(bid).is_some_and(|d| {
                                    d.keys().any(|name| affected_names.contains(name))
                                }))
                };
                if !blocks.iter().any(changed) {
                    continue;
                }
                let core = snap
                    .core_keys
                    .get(&fid)
                    .filter(|_| full && cache.is_some())
                    .map(|k| k.hash32());
                let l1 = core.filter(|_| !semantic).map(|hash| L1FactSliceKey {
                    l1_core_hash: hash,
                    predicate_key: pk,
                });
                let l2 = core
                    .filter(|_| semantic && units.len() <= u16::MAX as usize)
                    .map(|hash| interfaces.body_key(snap, fid, hash, pk));
                let hydrated_key = l1
                    .map(|key| key.pack_key())
                    .or_else(|| l2.map(|key| key.pack_key()))
                    .map(|key| {
                        let mut h = blake3::Hasher::new();
                        h.update(&key);
                        h.update(&fid.0.to_le_bytes());
                        *h.finalize().as_bytes()
                    });
                let pack = hydrated_key.and_then(|k| {
                    shared.hydrated_cache.get(&k).or_else(|| {
                        let cache = cache.as_ref()?;
                        let mut env = if let Some(key) = l1 {
                            cache.get_l1_fact_pack(key).ok()??
                        } else {
                            cache.get_l2_body_fact_pack(l2?).ok()??
                        };
                        for path in &mut env.local_files {
                            if path.is_empty() {
                                *path = snap.vfs.entry(fid)?.path.as_str().to_string();
                            }
                        }
                        let pack = Arc::new(relocate_fact_slice_envelope(
                            &env,
                            &snap.vfs,
                            &shared.interner,
                            &shared.types,
                        )?);
                        shared.hydrated_cache.insert(k, pack.clone());
                        Some(pack)
                    })
                });
                let mut projected = Vec::new();
                let mut dirty = false;
                for &bid in &blocks {
                    if !changed(&bid) {
                        continue;
                    }
                    let deps = local_deps.get(&bid).filter(|_| semantic);
                    let slice = pack
                        .as_ref()
                        .and_then(|p| {
                            let idx = p.blocks.binary_search_by_key(&bid, |b| b.0).ok()?;
                            if p.blocks[idx].1.len() != deps.map_or(0, BTreeMap::len) {
                                return None;
                            }
                            p.get_validated_block(bid, |k| deps?.get(k).copied())
                        })
                        .filter(|s| s.predicate == pk)
                        .unwrap_or_else(|| {
                            dirty = true;
                            let block = snap.boundary_block_inputs[&(fid, bid)];
                            let slice = if full && core.is_some() && active_preds.0.len() > 1 {
                                projected_blocks
                                    .entry(bid)
                                    .or_insert_with(|| {
                                        crate::db::project_active_facts(
                                            &snap.db,
                                            block,
                                            active_preds,
                                        )
                                    })
                                    .remove(&pk)
                                    .unwrap_or_else(|| {
                                        Arc::new(SessionAgnosticFactSlice {
                                            predicate: pk,
                                            rows: Default::default(),
                                        })
                                    })
                            } else {
                                boundary_edb_facts_query(&snap.db, block, pk).clone()
                            };
                            if pk == lignin_ql::pred_key("resolves_to", 2)
                                || pk == lignin_ql::pred_key("call_target", 2)
                            {
                                interfaces.resolve_enclosing(snap, block, slice)
                            } else {
                                slice
                            }
                        });
                    if !full || !slice.rows.is_empty() {
                        slices.push((fid, bid, slice.clone()));
                    }
                    if l1.is_some() || l2.is_some() {
                        let indices = deps
                            .into_iter()
                            .flat_map(|d| d.iter())
                            .map(|(n, _)| {
                                units.binary_search_by(|(name, _)| name.cmp(n)).unwrap() as u16
                            })
                            .collect();
                        projected.push((bid, indices, slice));
                    }
                }
                if dirty && (l1.is_some() || l2.is_some()) {
                    let mut env = pack_fact_slice_envelope(
                        &snap.vfs,
                        &shared.interner,
                        &shared.types,
                        if semantic { &units } else { &[] },
                        &projected,
                    );
                    // The owner is implicit in a content-addressed pack, including identical source files.
                    for path in &mut env.local_files {
                        if snap.vfs.entry(fid).is_some_and(|e| e.path.as_str() == path) {
                            path.clear();
                        }
                    }
                    if let Some(k) = hydrated_key
                        && pack.is_some()
                    {
                        shared.hydrated_cache.insert(
                            k,
                            Arc::new(crate::cache::HydratedFileFactPack {
                                transitive_sccs: if semantic {
                                    units.clone().into_boxed_slice()
                                } else {
                                    Box::new([])
                                },
                                blocks: projected
                                    .into_iter()
                                    .map(|(bid, idx, s)| (bid, idx.into_boxed_slice(), s))
                                    .collect(),
                            }),
                        );
                    }
                    if let Some(key) = l1 {
                        writes.push((key, env));
                    } else if let Some(key) = l2 {
                        semantic_writes.push((key, env));
                    }
                }
            }
            (slices, writes, semantic_writes)
        };
        // Keep pack buffers bounded and write them in file order, outside worker reads.
        for batch in files.chunks(64) {
            let results = if batch.len() == 1 {
                vec![collect_file(self, &batch[0])]
            } else {
                lignin_base::par_map_with(self.clone(), batch, &collect_file)
            };
            for (file_slices, l1, l2) in results {
                slices.extend(file_slices);
                writes.extend(l1);
                semantic_writes.extend(l2);
            }
            if let Some(cache) = &cache {
                if writes.len() >= 256 {
                    let _ = cache.put_l1_packs(&writes);
                    writes.clear();
                }
                if semantic_writes.len() >= 256 {
                    let _ = cache.put_l2_packs(&semantic_writes);
                    semantic_writes.clear();
                }
            }
        }
        if let Some(cache) = cache {
            let _ = cache.put_l1_packs(&writes);
            let _ = cache.put_l2_packs(&semantic_writes);
        }
        DirtySliceBatch {
            revision: self.revision,
            full,
            slices,
        }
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

/// Groups workspace edits into an atomic transaction.
pub struct WorkspaceTransaction<'a> {
    ws: &'a mut Workspace,
    pending: Vec<(VfsPath, RootKind, LanguageId, String)>,
    removed: BTreeSet<FileId>,
}

impl<'a> WorkspaceTransaction<'a> {
    pub fn set_file(
        &mut self,
        path: VfsPath,
        root_kind: RootKind,
        language_id: LanguageId,
        content: impl Into<String>,
    ) {
        self.pending
            .push((path, root_kind, language_id, content.into()));
    }

    pub fn remove_file(&mut self, file: FileId) {
        self.removed.insert(file);
    }

    pub fn commit(self) -> Vec<FileId> {
        for file in self.removed {
            self.ws.forget(file);
        }
        let mut ids = Vec::with_capacity(self.pending.len());
        for (path, rk, lang, content) in self.pending {
            let fid = self.ws.vfs.set_file_str(path, rk, &content);
            self.ws.ingest(fid, lang, None, &mut Vec::new());
            ids.push(fid);
        }
        self.ws.publish();
        ids
    }
}

const CACHE_VERSION: u32 = 0x0001_0007;

enum PreparedSource {
    Cached(L1CoreKey, L1FileHeader),
    Parsed(Option<L1CoreKey>, LigninFileTree),
}

/// The interface includes token spelling, structure and boundary identities.
/// Trivia and byte offsets belong to source locations, not name resolution.
fn interface_digest(root: &GreenSubtree) -> [u8; 32] {
    let arena = &root.arena;
    let mut bytes =
        Vec::with_capacity(arena.nodes.len() * 8 + arena.slots.len() * 4 + arena.tokens.len() * 6);
    bytes.extend_from_slice(&root.node.0.to_le_bytes());
    for node in &arena.nodes {
        bytes.extend_from_slice(&node.kind.to_le_bytes());
        bytes.extend_from_slice(&node.flags.to_le_bytes());
        bytes.extend_from_slice(&node.slots_end.to_le_bytes());
    }
    let mut hash = blake3::Hasher::new();
    hash.update(b"lignin.interface.v1\0");
    hash.update(&(bytes.len() as u64).to_le_bytes());
    for slot in &arena.slots {
        bytes.extend_from_slice(&slot.0.to_le_bytes());
    }
    hash.update(&(bytes.len() as u64).to_le_bytes());
    for tok in &arena.tokens {
        bytes.extend_from_slice(&tok.kind().to_le_bytes());
        bytes.push(tok.flags());
        bytes.extend_from_slice(&tok.token_text_end().to_le_bytes());
    }
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(&bytes);
    hash.update(&(arena.token_text.len() as u64).to_le_bytes());
    hash.update(arena.token_text.as_bytes());
    for stub in &arena.boundary_stubs {
        hash.update(&stub.boundary_id.0.to_le_bytes());
        hash.update(&stub.rule_id.0.to_le_bytes());
    }
    for ext in &arena.externals {
        hash.update(&interface_digest(ext));
    }
    *hash.finalize().as_bytes()
}

fn prepare_source(
    bundle: &LanguageBundle,
    content: &str,
    hash: Digest32,
    cache: Option<&DiskCache>,
    version: Option<(Digest32, u32)>,
) -> PreparedSource {
    let key = version.map(|(grammar_digest, lignin_version)| L1CoreKey {
        lignin_version,
        grammar_digest,
        syntax_target_hash: 0,
        file_content_hash: hash,
    });
    if let Some(key) = key
        && let Some(cache) = cache
        && let Ok(Some(header)) = cache.get_l1_header(key)
        && header.boundaries.iter().all(|b| {
            b.lex_range.0 <= b.lex_range.1
                && content.is_char_boundary(b.lex_range.0 as usize)
                && content.is_char_boundary(b.lex_range.1 as usize)
        })
    {
        return PreparedSource::Cached(key, header);
    }
    PreparedSource::Parsed(key, bundle.syntax.parse_file(content, None))
}

fn raw_imports(items: &[(String, u8)]) -> Arc<[RawImportSpec]> {
    items
        .iter()
        .map(|(s, r)| RawImportSpec {
            specifier: s.as_str().into(),
            relative_level: *r,
        })
        .collect()
}

pub struct Workspace {
    project_hooks: Vec<Arc<dyn crate::ProjectDiscovererHook>>,
    history: Arc<RevisionHistory>,
    interfaces: Arc<OnceLock<interfaces::Interfaces>>,
    pending: RevisionDelta,
    live_digest: lignin_syntax::incremental::LiveDigestCache,
    vfs: Vfs,
    shared: Arc<DbSharedState>,
    db: LigninDatabase,
    languages: BTreeMap<LanguageId, LanguageBundle>,
    trees: Arc<BTreeMap<FileId, LigninFileTree>>,
    file_langs: BTreeMap<FileId, LanguageId>,
    skeletons: Arc<BTreeMap<FileId, EvictableGreenHandle>>,
    file_skeleton_inputs: Arc<BTreeMap<FileId, FileSkeletonInput>>,
    boundary_block_inputs: Arc<BTreeMap<(FileId, BoundaryId), BoundaryBlockInput>>,
    ranges: Arc<BTreeMap<(FileId, BoundaryId), TextRange>>,
    diagnostics: Arc<BTreeMap<FileId, Arc<[Diagnostic]>>>,
    core_keys: Arc<BTreeMap<FileId, L1CoreKey>>,
    workspace_layout_input: Option<crate::db::WorkspaceLayoutInput>,
    disk_cache: Option<Arc<DiskCache>>,
    revision: u64,
    /// Counts writes to `FileSkeletonInput` so tests can verify that body-only edits leave the
    /// skeleton untouched.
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
            project_hooks: Vec::new(),
            history: Default::default(),
            interfaces: Default::default(),
            pending: Default::default(),
            live_digest: Default::default(),
            vfs,
            shared,
            db,
            languages: BTreeMap::new(),
            trees: Default::default(),
            file_langs: BTreeMap::new(),
            skeletons: Default::default(),
            file_skeleton_inputs: Default::default(),
            boundary_block_inputs: Default::default(),
            ranges: Default::default(),
            diagnostics: Default::default(),
            core_keys: Default::default(),
            workspace_layout_input: None,
            disk_cache: None,
            revision: 0,
            skeleton_write_count: 0,
            block_write_counts: BTreeMap::new(),
        }
    }

    pub fn attach_disk_cache(&mut self, cache: Arc<DiskCache>) {
        self.interfaces = Default::default();
        *self.shared.disk_cache.write() = Some(Arc::clone(&cache));
        self.disk_cache = Some(cache);
    }

    /// Sets the `WorkspaceLayoutInput` at `Durability::MEDIUM` to isolate layout changes from
    /// ordinary source edits.
    pub fn set_workspace_layout(
        &mut self,
        layout: crate::project::WorkspaceLayout,
    ) -> crate::db::WorkspaceLayoutInput {
        let arc = Arc::new(layout);
        let input = if let Some(existing) = self.workspace_layout_input
            && !self.db.has_readers()
        {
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
        };
        self.pending.layout = true;
        self.publish();
        input
    }

    pub fn register_project_hook(&mut self, hook: Arc<dyn crate::ProjectDiscovererHook>) {
        self.project_hooks.push(hook);
    }

    pub fn discover_project(
        &mut self,
        root: &std::path::Path,
        metadata: &[std::path::PathBuf],
        profile: &crate::TargetProfile,
    ) -> std::io::Result<()> {
        for path in metadata {
            self.vfs.set_disk_file(path, RootKind::Workspace)?;
        }
        let vfs = self.vfs.snapshot().relative_to(root);
        let mut layout = crate::WorkspaceLayout::discover(&vfs, profile);
        let config = vfs
            .file_id(&VfsPath::new("lignin.toml"))
            .and_then(|id| vfs.text(id));
        let mut combined = crate::ProjectMapping::default();
        for hook in &self.project_hooks {
            let mapping = hook
                .discover_project(
                    &root.to_string_lossy(),
                    config.as_deref().unwrap_or_default(),
                    &vfs,
                )
                .map_err(std::io::Error::other)?;
            combined.members.extend(mapping.members);
            combined.imports.extend(mapping.imports);
        }
        if !combined.members.is_empty() || !combined.imports.is_empty() {
            layout
                .apply_project_mapping(&vfs, &self.file_langs, combined)
                .map_err(std::io::Error::other)?;
        }
        self.set_workspace_layout(layout);
        Ok(())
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

    /// Updates the combined Tier B plugin digest and invalidates cached interfaces.
    pub fn set_tier_b_plugin_digest(&mut self, digest: Digest32) {
        self.interfaces = Default::default();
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

    /// Compiles a Tier A `.lig` grammar to native code at runtime and registers it as a dynamic
    /// language package.
    #[cfg(all(feature = "jit", not(target_arch = "wasm32")))]
    pub fn register_dynamic_lig_grammar(
        &mut self,
        language_id: LanguageId,
        lig_source: &str,
    ) -> Result<(), String> {
        let surface = lignin_bootstrap_stage0::decode_stage0(lig_source)?;
        let lowered = lignin_grammar_lower::lower_grammar(lig_source.as_bytes(), &surface)
            .map_err(|e| format!("grammar lowering failed: {e}"))?;
        let jit = lignin_lir_cranelift::compile_lir_jit(&lowered.lir, Some(&lowered.compiled))
            .map_err(|e| format!("Cranelift JIT error: {e}"))?;
        let dyn_lang =
            lignin_lir_cranelift::DynamicLigLanguage::new(language_id, lig_source.as_bytes(), jit);
        let syntax = Arc::new(dyn_lang);
        let tables = syntax.sem_fact_tables().clone();
        let schema = lowered
            .compiled
            .node_schemas
            .iter()
            .map(|s| {
                (
                    s.syntax_kind,
                    (
                        s.name.clone(),
                        s.fields
                            .iter()
                            .map(|f| (f.name.clone(), f.slot_index))
                            .collect(),
                    ),
                )
            })
            .collect();
        self.register_table_language(syntax, tables, schema);
        Ok(())
    }

    pub fn register_table_language(
        &mut self,
        syntax: Arc<dyn lignin_std::SyntaxDriver>,
        tables: Arc<lignin_std::OwnedSemFactTables>,
        schema: BTreeMap<u16, (String, Vec<(String, usize)>)>,
    ) {
        let language_id = syntax.language_id();
        let config = match tables.language_name.as_str() {
            "python" => lignin_sem::ScopeLanguageConfig::python(),
            "go" => lignin_sem::ScopeLanguageConfig::go(),
            _ => lignin_sem::ScopeLanguageConfig::lig(),
        };
        self.register_language(LanguageBundle {
            language_id,
            syntax: syntax.clone(),
            semantic: Some(Arc::new(lignin_sem::TableDrivenSemanticDriver::from_owned(
                tables.clone(),
                config,
            ))),
            facts: Some(Arc::new(lignin_ql::TableDrivenFactProjector::from_owned(
                tables.clone(),
                syntax,
                schema,
            ))),
            cfg_kinds: lignin_sem::CfgSyntaxKinds::from_owned(&tables),
        });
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
        let fid = self.vfs.set_file_str(path, root_kind, content);
        self.ingest(fid, language_id, None, &mut Vec::new());
        self.publish();
        fid
    }

    fn publish(&mut self) {
        self.revision += 1;
        if self.pending.layout
            || !self.pending.interfaces.is_empty()
            || !self.shared.macro_hooks.read().is_empty()
            || !self.shared.preprocess_hooks.read().is_empty()
        {
            self.interfaces = Default::default();
        }
        let history = Arc::make_mut(&mut self.history);
        if history.len() == 128 {
            history.pop_front();
        }
        history.push_back(Arc::new(std::mem::take(&mut self.pending)));
        self.shared.vfs.store(Arc::new(self.vfs.snapshot()));
    }

    pub fn add_disk_file(
        &mut self,
        os_path: &std::path::Path,
        root_kind: RootKind,
        language_id: LanguageId,
    ) -> std::io::Result<FileId> {
        Ok(self.add_disk_files(&[(os_path.to_owned(), language_id)], root_kind)?[0])
    }

    /// Loads files in one batch with a single VFS snapshot and disk cache transaction.
    pub fn add_disk_files(
        &mut self,
        paths: &[(std::path::PathBuf, LanguageId)],
        root_kind: RootKind,
    ) -> std::io::Result<Vec<FileId>> {
        for (_, lang) in paths {
            if !self.languages.contains_key(lang) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unregistered language {lang:?}"),
                ));
            }
        }
        let sources = lignin_base::par_map(paths, |(path, lang)| {
            let canon = std::fs::canonicalize(path)?;
            let bytes = std::fs::read(&canon)?;
            Ok((VfsPath::from_os_path(&canon), canon, *lang, bytes))
        })
        .into_iter()
        .collect::<std::io::Result<Vec<_>>>()?;
        let mut ids = Vec::with_capacity(paths.len());
        let mut pending = Vec::with_capacity(paths.len());
        for (path, canon, lang, bytes) in sources {
            let fid = self
                .vfs
                .set_file_bytes_with_os_path(path, Some(canon), root_kind, &bytes);
            self.vfs
                .preprocess(fid, &self.shared.preprocess_hooks.read());
            let entry = self.vfs.entry(fid).unwrap();
            pending.push((
                fid,
                lang,
                entry.analysis_text().unwrap().clone(),
                entry.content_hash,
                entry.preprocessed.is_some(),
            ));
            ids.push(fid);
        }
        let mut headers = Vec::new();
        // Keep parsing parallel and publish Salsa inputs in the caller's deterministic order.
        for batch in pending.chunks(256) {
            let languages = &self.languages;
            let cache = self.disk_cache.as_deref();
            let results = lignin_base::par_map(batch, |(_, lang, content, hash, processed)| {
                let bundle = &languages[lang];
                prepare_source(
                    bundle,
                    content,
                    *hash,
                    cache.filter(|_| !*processed),
                    cache.map(|_| (bundle.syntax.digest(), CACHE_VERSION)),
                )
            });
            for ((fid, lang, _, _, _), prepared) in batch.iter().zip(results) {
                self.commit_source(*fid, *lang, prepared, &mut headers);
            }
        }
        if let Some(cache) = &self.disk_cache {
            let result = cache.put_l1_headers_batch(&headers);
            #[cfg(not(target_arch = "wasm32"))]
            let result = result.map_err(crate::cache::cache_io_error);
            result?;
        }
        self.publish();
        Ok(ids)
    }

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
        let mut headers = Vec::new();
        let hit = self.ingest(
            fid,
            language_id,
            Some((grammar_digest, lignin_version)),
            &mut headers,
        );
        if let Some(cache) = &self.disk_cache {
            let _ = cache.put_l1_headers_batch(&headers);
        }
        self.publish();
        (fid, hit)
    }

    fn ingest(
        &mut self,
        fid: FileId,
        lang: LanguageId,
        cache: Option<(Digest32, u32)>,
        headers: &mut Vec<(L1CoreKey, L1FileHeader)>,
    ) -> bool {
        let Some(bundle) = self.languages.get(&lang).cloned() else {
            return false;
        };
        self.vfs
            .preprocess(fid, &self.shared.preprocess_hooks.read());
        let entry = self.vfs.entry(fid).unwrap();
        let prepared = prepare_source(
            &bundle,
            entry.analysis_text().unwrap(),
            entry.content_hash,
            self.disk_cache
                .as_deref()
                .filter(|_| entry.preprocessed.is_none()),
            cache,
        );
        self.commit_source(fid, lang, prepared, headers)
    }

    fn commit_source(
        &mut self,
        fid: FileId,
        lang: LanguageId,
        prepared: PreparedSource,
        headers: &mut Vec<(L1CoreKey, L1FileHeader)>,
    ) -> bool {
        match prepared {
            PreparedSource::Cached(key, header) => {
                self.commit_tree(fid, lang, None, &header);
                Arc::make_mut(&mut self.core_keys).insert(fid, key);
                true
            }
            PreparedSource::Parsed(key, tree) => {
                self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
                let header = self.header(fid, &self.languages[&lang], &tree);
                self.commit_tree(fid, lang, Some(tree), &header);
                if let Some(key) = key {
                    let entry = self.vfs.entry(fid).unwrap();
                    if entry.preprocess_faults.is_empty() {
                        Arc::make_mut(&mut self.core_keys).insert(fid, key);
                    }
                    if entry.preprocessed.is_none() {
                        headers.push((key, header));
                    }
                }
                false
            }
        }
    }

    fn header(&self, fid: FileId, bundle: &LanguageBundle, tree: &LigninFileTree) -> L1FileHeader {
        let mut imports = Vec::new();
        let mut exports = Vec::new();
        if let Some(sem) = &bundle.semantic {
            let ctx = lignin_sem::SemanticBuildCtx {
                file_id: fid,
                boundary_id: BoundaryId::ROOT,
                ast_ids: &tree.skeleton_ast_ids,
                interner: &self.shared.interner,
            };
            let iface = sem.extract_module_interface(&ctx, &tree.erased_skeleton);
            for (sym, ns, _, id) in iface.exports {
                exports.push((
                    self.shared.interner.resolve(sym).to_string(),
                    ns as u8,
                    id.local.0,
                ));
            }
            for (sym, _) in iface.imports {
                let name = self.shared.interner.resolve(sym);
                let stripped = name.trim_start_matches('.');
                imports.push((
                    stripped.to_string(),
                    (name.len() - stripped.len()).min(255) as u8,
                ));
            }
        }
        let boundaries = tree
            .boundaries
            .entries
            .iter()
            .map(|be| {
                let mut meta = L1BoundaryMeta::new(
                    be.id,
                    be.rule_id,
                    be.subtree.arena.structural_digest,
                    be.has_self_attr_write,
                );
                meta.lex_range = (be.lex_range.start.0, be.lex_range.end.0);
                meta.local_imports = be
                    .local_imports
                    .iter()
                    .map(|i| (i.specifier.to_string(), i.relative_level))
                    .collect();
                meta
            })
            .collect();
        let diagnostics = tree
            .diagnostics
            .iter()
            .map(|d| {
                (
                    d.code.0,
                    d.severity as u8,
                    d.message.to_string(),
                    d.range.start.0,
                    d.range.end.0,
                )
            })
            .collect();
        L1FileHeader {
            skeleton_digest: tree.erased_skeleton.arena.structural_digest.0,
            interface_digest: interface_digest(&tree.erased_skeleton),
            exports,
            boundaries,
            imports,
            diagnostics,
        }
    }

    fn commit_tree(
        &mut self,
        fid: FileId,
        lang: LanguageId,
        tree: Option<LigninFileTree>,
        header: &L1FileHeader,
    ) {
        self.file_langs.insert(fid, lang);
        self.shared.file_languages.write().insert(fid, lang);
        Arc::make_mut(&mut self.core_keys).remove(&fid);
        let dur = Self::durability_for(self.vfs.entry(fid).unwrap().root_kind);
        let mut keep = BTreeSet::from([BoundaryId::ROOT]);
        keep.extend(header.boundaries.iter().map(L1BoundaryMeta::id));
        let stale = self
            .boundary_block_inputs
            .range((fid, BoundaryId::ROOT)..=(fid, BoundaryId(u64::MAX)))
            .filter_map(|(&(_, b), _)| (!keep.contains(&b)).then_some(b))
            .collect::<Vec<_>>();
        for bid in stale {
            self.pending.blocks.insert((fid, bid));
            Arc::make_mut(&mut self.boundary_block_inputs).remove(&(fid, bid));
            Arc::make_mut(&mut self.ranges).remove(&(fid, bid));
            self.shared.lru.evict_boundary(fid, bid);
        }
        let metas: Arc<[SkeletonBoundaryMeta]> = header
            .boundaries
            .iter()
            .map(|b| SkeletonBoundaryMeta {
                boundary_id: b.id(),
                has_self_attr_write: b.has_self_attr_write,
            })
            .collect();
        let imports = raw_imports(&header.imports);
        let interface = Digest32(header.interface_digest);
        let exported: Arc<[_]> = header
            .exports
            .iter()
            .map(|(name, ns, local)| {
                (
                    self.shared.interner.intern(name),
                    *ns,
                    CanonicalAstId::new(fid, BoundaryId::ROOT, lignin_base::LocalNodeIndex(*local)),
                )
            })
            .collect();
        let digest = lignin_base::StructuralDigest128(header.skeleton_digest);
        let (sk, ids) = self.install_block(
            fid,
            lang,
            BoundaryId::ROOT,
            dur,
            digest,
            tree.as_ref()
                .map(|t| (&t.erased_skeleton, &*t.skeleton_ast_ids)),
            imports.clone(),
        );
        let existing = self.file_skeleton_inputs.get(&fid).copied();
        if !existing.is_some_and(|s| {
            s.erased_skeleton(&self.db) == &sk
                && *s.language(&self.db) == lang
                && s.boundary_metas(&self.db) == &metas
                && s.raw_imports(&self.db) == &imports
        }) {
            if let Some(s) = existing
                && !self.db.has_readers()
                && *s.language(&self.db) == lang
            {
                s.set_erased_skeleton(&mut self.db)
                    .with_durability(dur)
                    .to(sk.clone());
                s.set_boundary_metas(&mut self.db)
                    .with_durability(dur)
                    .to(metas);
                s.set_skeleton_ast_ids(&mut self.db)
                    .with_durability(dur)
                    .to(ids);
                s.set_exported(&mut self.db)
                    .with_durability(dur)
                    .to(exported);
                s.set_interface_digest(&mut self.db)
                    .with_durability(dur)
                    .to(interface);
                s.set_raw_imports(&mut self.db)
                    .with_durability(dur)
                    .to(imports);
            } else {
                let skel = FileSkeletonInput::builder(
                    fid,
                    lang,
                    sk.clone(),
                    metas,
                    ids,
                    imports,
                    interface,
                    exported,
                )
                .durability(dur)
                .new(&self.db);
                Arc::make_mut(&mut self.file_skeleton_inputs).insert(fid, skel);
            }
            Arc::make_mut(&mut self.skeletons).insert(fid, sk);
            self.pending.interfaces.insert(fid);
            self.skeleton_write_count += 1;
        }
        for (i, bm) in header.boundaries.iter().enumerate() {
            let be = tree.as_ref().map(|t| &t.boundaries.entries[i]);
            Arc::make_mut(&mut self.ranges).insert(
                (fid, bm.id()),
                TextRange::new(TextSize(bm.lex_range.0), TextSize(bm.lex_range.1)),
            );
            self.install_block(
                fid,
                lang,
                bm.id(),
                dur,
                bm.structural_digest(),
                be.map(|e| (&e.subtree, &*e.ast_ids)),
                raw_imports(&bm.local_imports),
            );
            if bm.has_self_attr_write && self.pending.blocks.contains(&(fid, bm.id())) {
                self.pending.interfaces.insert(fid);
            }
        }
        if let Some(tree) = tree {
            Arc::make_mut(&mut self.diagnostics).insert(
                fid,
                self.vfs
                    .entry(fid)
                    .unwrap()
                    .original_diagnostics(&tree.diagnostics),
            );
            Arc::make_mut(&mut self.trees).insert(fid, tree);
        } else {
            Arc::make_mut(&mut self.trees).remove(&fid);
            Arc::make_mut(&mut self.diagnostics).insert(
                fid,
                header
                    .diagnostics
                    .iter()
                    .map(|(code, sev, msg, start, end)| Diagnostic {
                        code: DiagnosticCode(*code),
                        severity: match sev {
                            1 => Severity::Warning,
                            2 => Severity::Info,
                            _ => Severity::Error,
                        },
                        message: msg.as_str().into(),
                        range: TextRange::new(TextSize(*start), TextSize(*end)),
                        canonical_id: None,
                    })
                    .collect(),
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn install_block(
        &mut self,
        fid: FileId,
        lang: LanguageId,
        bid: BoundaryId,
        dur: Durability,
        digest: lignin_base::StructuralDigest128,
        resident: Option<(&GreenSubtree, &LocalAstIdMap)>,
        imports: Arc<[RawImportSpec]>,
    ) -> (EvictableGreenHandle, EvictableAstIdMapHandle) {
        let existing = self
            .boundary_block_inputs
            .get(&(fid, bid))
            .copied()
            .filter(|b| *b.language(&self.db) == lang);
        if let Some(b) = existing
            && b.subtree(&self.db).digest == digest
            && b.local_imports(&self.db) == &imports
        {
            return (b.subtree(&self.db).clone(), b.ast_ids(&self.db).clone());
        }
        let (green, ids) = if let Some((tree, map)) = resident {
            let g = EvictableGreenHandle::new_resident(fid, bid, tree.clone());
            let m = EvictableAstIdMapHandle::new_resident(fid, bid, digest, map.clone());
            self.shared.lru.record(
                (fid, bid, 0),
                Arc::new(g.clone()),
                tree.arena.allocated_bytes(),
            );
            self.shared.lru.record(
                (fid, bid, 1),
                Arc::new(m.clone()),
                (map.local_to_node.len() + map.node_to_local.len()) * 4,
            );
            (g, m)
        } else {
            (
                EvictableGreenHandle::new_evicted(fid, bid, digest),
                EvictableAstIdMapHandle::new_evicted(fid, bid, digest),
            )
        };
        self.shared.registry.register(&green);
        self.shared.registry.register_ast_ids(&ids);
        if let Some(b) = existing
            && !self.db.has_readers()
        {
            b.set_subtree(&mut self.db)
                .with_durability(dur)
                .to(green.clone());
            b.set_ast_ids(&mut self.db)
                .with_durability(dur)
                .to(ids.clone());
            b.set_local_imports(&mut self.db)
                .with_durability(dur)
                .to(imports);
        } else {
            let b =
                BoundaryBlockInput::builder(fid, bid, lang, green.clone(), ids.clone(), imports)
                    .durability(dur)
                    .new(&self.db);
            Arc::make_mut(&mut self.boundary_block_inputs).insert((fid, bid), b);
        }
        self.pending.blocks.insert((fid, bid));
        *self.block_write_counts.entry((fid, bid)).or_default() += 1;
        (green, ids)
    }

    pub fn remove_file(&mut self, fid: FileId) -> bool {
        if !self.forget(fid) {
            return false;
        }
        self.publish();
        true
    }

    fn forget(&mut self, fid: FileId) -> bool {
        if !self.vfs.remove(fid) {
            return false;
        }
        self.file_langs.remove(&fid);
        self.shared.file_languages.write().remove(&fid);
        self.shared.lru.evict_file(fid);
        Arc::make_mut(&mut self.core_keys).remove(&fid);
        Arc::make_mut(&mut self.file_skeleton_inputs).remove(&fid);
        Arc::make_mut(&mut self.skeletons).remove(&fid);
        Arc::make_mut(&mut self.trees).remove(&fid);
        Arc::make_mut(&mut self.diagnostics).remove(&fid);
        self.pending.interfaces.insert(fid);
        Arc::make_mut(&mut self.boundary_block_inputs).retain(|&key, _| {
            if key.0 == fid {
                self.pending.blocks.insert(key);
                false
            } else {
                true
            }
        });
        Arc::make_mut(&mut self.ranges).retain(|(file, _), _| *file != fid);
        true
    }

    pub fn edit_file(&mut self, file_id: FileId, range: TextRange, replacement: &str) {
        let Some(entry) = self.vfs.entry(file_id).cloned() else {
            return;
        };
        if !entry.allows_rewrite() {
            return;
        }
        let Some(old) = entry
            .text
            .or_else(|| self.shared.vfs.load().load_or_verify_text(file_id).ok())
        else {
            return;
        };
        let Some(old_range) = old.get(range.start.0 as usize..range.end.0 as usize) else {
            return;
        };
        if old_range == replacement {
            return;
        }
        let Some(&lang) = self.file_langs.get(&file_id) else {
            return;
        };
        let bundle = self.languages[&lang].clone();
        let edit = lignin_syntax::TextEdit {
            range,
            replacement: replacement.to_owned(),
        };
        let source = edit.apply(&old);
        self.vfs.edit_utf8(file_id, &source);
        if entry.preprocessed.is_some() {
            self.ingest(file_id, lang, None, &mut Vec::new());
            self.publish();
            return;
        }
        let old_tree = self
            .trees
            .get(&file_id)
            .filter(|t| t.diagnostics.is_empty());
        if let Some(tree) = old_tree
            && let Some(updated) = self.reparse_block(&bundle, tree, &source, &edit)
            && let Some(old) = tree
                .boundaries
                .find_by_id(updated.id)
                .map(|e| e.subtree.clone())
            && lignin_syntax::incremental::patch_live_root_external(
                &mut Arc::make_mut(&mut self.trees)
                    .get_mut(&file_id)
                    .unwrap()
                    .live_root,
                &old,
                updated.subtree.clone(),
                &mut self.live_digest,
            )
            .is_some()
        {
            let bid = updated.id;
            let local_imports = updated
                .local_imports
                .iter()
                .map(|i| RawImportSpec {
                    specifier: i.specifier.clone(),
                    relative_level: i.relative_level,
                })
                .collect();
            self.install_block(
                file_id,
                lang,
                bid,
                Self::durability_for(entry.root_kind),
                updated.subtree.arena.structural_digest,
                Some((&updated.subtree, &updated.ast_ids)),
                local_imports,
            );
            if updated.has_self_attr_write {
                self.pending.interfaces.insert(file_id);
            }
            Arc::make_mut(&mut self.core_keys).remove(&file_id);
            let hot = Arc::make_mut(&mut self.trees).get_mut(&file_id).unwrap();
            Arc::make_mut(&mut hot.boundaries).replace_leaf(updated);
            if edit.delta_bytes() != 0 {
                for e in &hot.boundaries.entries {
                    Arc::make_mut(&mut self.ranges).insert((file_id, e.id), e.lex_range);
                }
            }
        } else {
            let old_tree = self
                .trees
                .get(&file_id)
                .filter(|t| t.diagnostics.is_empty())
                .cloned();
            let reuse = old_tree.map(|t| lignin_std::DynBoundaryReuseCtx {
                prev_tree: Arc::new(t),
                edit_old_end: range.end.0,
                delta: edit.delta_bytes(),
            });
            self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
            let tree = bundle.syntax.parse_file(&source, reuse.as_ref());
            let header = self.header(file_id, &bundle, &tree);
            self.commit_tree(file_id, lang, Some(tree), &header);
        }
        self.publish();
    }

    fn reparse_block(
        &self,
        bundle: &LanguageBundle,
        tree: &LigninFileTree,
        source: &str,
        edit: &lignin_syntax::TextEdit,
    ) -> Option<lignin_syntax::BoundaryEntry> {
        let mut errors = false;
        let outcome = lignin_syntax::reparse_tier1(
            source,
            &tree.boundaries,
            edit,
            |rule, slice, entry, term| {
                self.shared.parse_counter.fetch_add(1, Ordering::Relaxed);
                let out = bundle
                    .syntax
                    .parse_boundary(rule, slice, &entry.encode(), term);
                errors = !out.diagnostics.is_empty()
                    || out.subtree.header().has_error()
                    || !out.subtree.arena.externals.is_empty();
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
        let lignin_syntax::Tier1Outcome::Applied {
            boundary_id,
            updated_entry,
            skeleton_dirty: false,
        } = outcome
        else {
            return None;
        };
        let old = tree.boundaries.find_by_id(boundary_id)?;
        if errors
            || updated_entry.subtree.text_len() != updated_entry.lex_range.len()
            || old.subtree.header().kind != updated_entry.subtree.header().kind
            || old.subtree.header().flags != updated_entry.subtree.header().flags
            || edit.range.start() <= old.tight_range.start()
            || edit.range.end() >= old.tight_range.end()
        {
            return None;
        }
        Some(updated_entry)
    }

    /// Evict all disk-backed source buffers and tree payloads in one VFS publication.
    pub fn evict_workspace_to_warm(&mut self) {
        Arc::make_mut(&mut self.trees).clear();
        self.shared.lru.evict_all();
        for file in self.file_langs.keys() {
            self.vfs.evict_text(*file);
        }
        self.shared.vfs.store(Arc::new(self.vfs.snapshot()));
    }

    /// Evicts one file's live tree and LRU handles, optionally dropping its text as well.
    pub fn evict_file_to_warm(&mut self, file_id: FileId, also_evict_text: bool) {
        Arc::make_mut(&mut self.trees).remove(&file_id);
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
            removed: BTreeSet::new(),
        };
        f(&mut tx);
        tx.commit()
    }

    pub fn snapshot(&self) -> WorkspaceSnapshot {
        let vfs = self.shared.vfs.load_full();
        let trees = self.trees.clone();
        WorkspaceSnapshot {
            history: self.history.clone(),
            interfaces: self.interfaces.clone(),
            vfs: (*vfs).clone(),
            db: self
                .db
                .snapshot((*vfs).clone(), &self.file_langs, trees.clone()),
            ranges: self.ranges.clone(),
            diagnostics: self.diagnostics.clone(),
            core_keys: self.core_keys.clone(),
            layout: self.workspace_layout_input,
            revision: RevisionToken(self.revision),
            trees,
            skeletons: self.skeletons.clone(),
            file_skeleton_inputs: self.file_skeleton_inputs.clone(),
            boundary_block_inputs: self.boundary_block_inputs.clone(),
        }
    }

    pub fn revision(&self) -> RevisionToken {
        RevisionToken(self.revision)
    }
}
