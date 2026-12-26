//! 会话无关/会话内双层事实切片与桥接契约（规格 05 §2.1 & 07 §2.1/2.3）

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{
    BoundaryId, BoundaryInternId, CanonicalAstId, CanonicalPredicateKey, FileId, LocalNodeIndex,
    SessionAstId, SymbolId, TypeTermId,
};
use lignin_sem::SemanticBuildCtx;
use lignin_std::StaticSemFactTables;
use lignin_syntax::GreenSubtree;
use smallvec::SmallVec;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FactValue {
    Ast(SessionAstId),
    Sym(SymbolId),
    Type(TypeTermId),
    Int(i64),
    Str(Box<str>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FactTuple(pub SmallVec<[FactValue; 4]>);

impl FactTuple {
    pub fn new(vals: impl Into<SmallVec<[FactValue; 4]>>) -> Self {
        Self(vals.into())
    }
}

/// 会话无关事实值（Salsa Layer 4 与磁盘缓存层使用）
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SessionAgnosticValue {
    LocalNode(LocalNodeIndex),
    CanonicalAst(CanonicalAstId),
    Sym(SymbolId),
    Type(TypeTermId),
    Int(i64),
    Str(Box<str>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionAgnosticRow(pub SmallVec<[SessionAgnosticValue; 4]>);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionAgnosticFactSlice {
    pub predicate: CanonicalPredicateKey,
    pub rows: Box<[SessionAgnosticRow]>,
}

#[derive(Clone, Debug, Default)]
pub struct SessionAgnosticFactSink {
    pub by_predicate: BTreeMap<CanonicalPredicateKey, Vec<SessionAgnosticRow>>,
}

impl SessionAgnosticFactSink {
    pub fn push(&mut self, predicate: CanonicalPredicateKey, row: SessionAgnosticRow) {
        self.by_predicate.entry(predicate).or_default().push(row);
    }

    pub fn finalize(self) -> BTreeMap<CanonicalPredicateKey, Arc<SessionAgnosticFactSlice>> {
        self.by_predicate
            .into_iter()
            .map(|(pred, mut rows)| {
                rows.sort();
                rows.dedup();
                (
                    pred,
                    Arc::new(SessionAgnosticFactSlice {
                        predicate: pred,
                        rows: rows.into_boxed_slice(),
                    }),
                )
            })
            .collect()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CanonicalPredicateSet(pub BTreeSet<CanonicalPredicateKey>);

impl CanonicalPredicateSet {
    pub fn contains(&self, key: CanonicalPredicateKey) -> bool {
        self.0.contains(&key)
    }

    pub fn insert(&mut self, key: CanonicalPredicateKey) {
        self.0.insert(key);
    }
}

/// 会话私有双向表：(FileId, BoundaryId) <-> BoundaryInternId(u32)
#[derive(Clone, Debug, Default)]
pub struct BoundaryInternTable {
    forward: BTreeMap<(FileId, BoundaryId), BoundaryInternId>,
    reverse: Vec<(FileId, BoundaryId)>,
}

impl BoundaryInternTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn intern(&mut self, file: FileId, boundary: BoundaryId) -> BoundaryInternId {
        if let Some(&id) = self.forward.get(&(file, boundary)) {
            return id;
        }
        let id = BoundaryInternId(self.reverse.len() as u32);
        self.reverse.push((file, boundary));
        self.forward.insert((file, boundary), id);
        id
    }

    pub fn resolve(&self, id: BoundaryInternId) -> Option<(FileId, BoundaryId)> {
        self.reverse.get(id.0 as usize).copied()
    }

    pub fn pack_slice(
        &mut self,
        file: FileId,
        boundary: BoundaryId,
        slice: &SessionAgnosticFactSlice,
    ) -> Vec<FactTuple> {
        let local_b = self.intern(file, boundary);
        let mut out = Vec::with_capacity(slice.rows.len());
        for row in slice.rows.iter() {
            let mut vals = SmallVec::with_capacity(row.0.len());
            for v in row.0.iter() {
                vals.push(match v {
                    SessionAgnosticValue::LocalNode(ln) => {
                        FactValue::Ast(SessionAstId::pack(local_b, *ln))
                    }
                    SessionAgnosticValue::CanonicalAst(cid) => {
                        let b = self.intern(cid.file, cid.boundary);
                        FactValue::Ast(SessionAstId::pack(b, cid.local))
                    }
                    SessionAgnosticValue::Sym(s) => FactValue::Sym(*s),
                    SessionAgnosticValue::Type(t) => FactValue::Type(*t),
                    SessionAgnosticValue::Int(i) => FactValue::Int(*i),
                    SessionAgnosticValue::Str(s) => FactValue::Str(s.clone()),
                });
            }
            out.push(FactTuple(vals));
        }
        out.sort();
        out.dedup();
        out
    }

    pub fn resolve_canonical(&self, id: SessionAstId) -> Option<CanonicalAstId> {
        let (file, boundary) = self.resolve(id.boundary_intern())?;
        Some(CanonicalAstId::new(file, boundary, id.local_index()))
    }
}

pub trait FactProjector: Send + Sync + 'static {
    fn project_boundary_facts(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
        active_preds: &CanonicalPredicateSet,
        out: &mut SessionAgnosticFactSink,
    );
}

pub struct TableDrivenFactProjector {
    pub tables: Arc<StaticSemFactTables>,
}

impl FactProjector for TableDrivenFactProjector {
    fn project_boundary_facts(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
        active_preds: &CanonicalPredicateSet,
        out: &mut SessionAgnosticFactSink,
    ) {
        let node_kind_pred = CanonicalPredicateKey::compute("std", "node_kind", 2, 1);
        if active_preds.contains(node_kind_pred) {
            for (i, hdr) in boundary.arena.nodes.iter().enumerate() {
                let nid = lignin_base::NodeId(i as u32);
                if let Some(local) = ctx.ast_ids.local_of(nid) {
                    out.push(
                        node_kind_pred,
                        SessionAgnosticRow(smallvec::smallvec![
                            SessionAgnosticValue::LocalNode(local),
                            SessionAgnosticValue::Int(hdr.kind as i64),
                        ]),
                    );
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct RevisionToken(pub u64);

#[derive(Clone, Debug)]
pub struct DirtySliceBatch {
    pub revision: RevisionToken,
    pub slices: Vec<(FileId, BoundaryId, Arc<SessionAgnosticFactSlice>)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RematerializeError {
    ExternalDrift { file: FileId },
    IoError(Box<str>),
}

/// 规格 07 §2.3：lignin-ql ↔ lignin-db 桥接 Trait
pub trait IncrementalFactSource {
    fn pull_dirty_slices(
        &self,
        since_rev: RevisionToken,
        active_preds: &CanonicalPredicateSet,
    ) -> DirtySliceBatch;
    fn resolve_canonical_id(&self, id: SessionAstId) -> CanonicalAstId;
    fn materialize_boundary(
        &self,
        file: FileId,
        boundary: BoundaryId,
    ) -> Result<GreenSubtree, RematerializeError>;
}
