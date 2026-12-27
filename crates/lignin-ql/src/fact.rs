//! 会话无关/会话内双层事实切片与按需 EDB 投影契约（规格 05 §2.1–2.4 & 07 §2.1/2.3）

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{
    BoundaryId, BoundaryInternId, CanonicalAstId, CanonicalPredicateKey, ConcurrentInterner,
    FileId, LocalNodeIndex, NodeId, SessionAstId, SymbolId, TypeTermId,
};
use lignin_sem::{
    BodyCfg, CfgBranchKind, CfgEdgeKind, EffectiveTypeMember, EntityKind, Resolution, ResolvedBody,
    ScopeGraph, SemanticBuildCtx, TypeInterner, TypeTerm, WrapperKind,
};
use lignin_std::StaticSemFactTables;
use lignin_syntax::{DecodedSlot, GreenSubtree};
use smallvec::{SmallVec, smallvec};

use crate::engine::DatalogEngine;
use crate::lang::LigqProgram;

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

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// 统一的规范谓词键映射（保证规划器与所有投影器生成完全一致的 `CanonicalPredicateKey`）
pub fn pred_key(name: &str, arity: u16) -> CanonicalPredicateKey {
    let ns = if name.starts_with("cfg_") {
        "cfg"
    } else if matches!(
        name,
        "resolves_to"
            | "entity_kind"
            | "local_type_of"
            | "unresolved_member_access"
            | "effective_type_member"
            | "type_nominal"
            | "type_arg"
            | "type_wrapper"
            | "type_union_member"
    ) {
        "sem"
    } else {
        "std"
    };
    CanonicalPredicateKey::compute(ns, name, arity.min(u8::MAX as u16) as u8, 1)
}

/// 将 PascalCase Universal Trait 名称转为 `u_<snake_case>` 谓词名
pub fn trait_pred_name(trait_name: &str) -> String {
    let mut out = String::with_capacity(trait_name.len() + 4);
    out.push_str("u_");
    let chars: Vec<char> = trait_name.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_uppercase() {
            let prev_lower_or_digit =
                i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
            let next_lower = chars.get(i + 1).is_some_and(|c| c.is_ascii_lowercase());
            let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
            if i > 0 && (prev_lower_or_digit || (prev_upper && next_lower)) {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

/// 静态规划活跃规则集实际引用的 EDB 谓词集合（规格 05 §2.2）
pub fn plan_active_predicates(program: &LigqProgram) -> CanonicalPredicateSet {
    let mut set = CanonicalPredicateSet::default();
    let mut collect_rule = |rule: &crate::engine::CoreRule| {
        for atom in &rule.positive_body {
            set.insert(pred_key(&atom.predicate, atom.terms.len() as u16));
        }
        for neg in &rule.negated_body {
            if !neg.is_ne_constraint {
                set.insert(pred_key(&neg.predicate, neg.terms.len() as u16));
            }
        }
    };
    for r in &program.rules {
        collect_rule(r);
    }
    for q in &program.queries {
        collect_rule(&q.rule);
    }
    for rw in &program.rewrites {
        collect_rule(&rw.when_rule);
    }
    set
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

/// 将已投影的会话无关切片直接装载入 `DatalogEngine`
pub fn load_slice_into_engine(
    engine: &mut DatalogEngine,
    interns: &mut BoundaryInternTable,
    file: FileId,
    boundary: BoundaryId,
    pred_name: &str,
    slice: &SessionAgnosticFactSlice,
) {
    let tuples = interns.pack_slice(file, boundary, slice);
    for t in tuples {
        engine.insert_edb(pred_name, t);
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
    pub static_text: Option<fn(u16) -> Option<&'static str>>,
}

impl TableDrivenFactProjector {
    pub fn new(
        tables: Arc<StaticSemFactTables>,
        static_text: Option<fn(u16) -> Option<&'static str>>,
    ) -> Self {
        Self {
            tables,
            static_text,
        }
    }
}

fn no_static_text(_: u16) -> Option<&'static str> {
    None
}

impl FactProjector for TableDrivenFactProjector {
    fn project_boundary_facts(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
        active_preds: &CanonicalPredicateSet,
        out: &mut SessionAgnosticFactSink,
    ) {
        let arena = &boundary.arena;
        let static_text = self.static_text.unwrap_or(no_static_text);

        let k_node_kind = pred_key("node_kind", 2);
        let k_node_kind_name = pred_key("node_kind_name", 2);
        let k_is_incomplete = pred_key("is_incomplete", 1);
        let k_syntax_error = pred_key("syntax_error", 2);
        let k_u_slot = pred_key("u_slot", 3);
        let k_slot = pred_key("slot", 3);
        let k_list_len = pred_key("list_len", 2);
        let k_list_elem = pred_key("list_elem", 3);
        let k_token_text = pred_key("token_text", 2);

        let want_node_kind = active_preds.contains(k_node_kind);
        let want_node_kind_name = active_preds.contains(k_node_kind_name);
        let want_is_incomplete = active_preds.contains(k_is_incomplete);
        let want_syntax_error = active_preds.contains(k_syntax_error);
        let want_u_slot = active_preds.contains(k_u_slot);
        let want_slot = active_preds.contains(k_slot);
        let want_list_len = active_preds.contains(k_list_len);
        let want_list_elem = active_preds.contains(k_list_elem);
        let want_token_text = active_preds.contains(k_token_text);

        // Precompute trait predicate keys for this language's trait impls
        let mut active_traits_by_kind: BTreeMap<
            u16,
            Vec<(&lignin_std::StaticTraitImpl, CanonicalPredicateKey)>,
        > = BTreeMap::new();
        for ti in self.tables.trait_impls {
            let tpred = trait_pred_name(ti.trait_name);
            let tkey = pred_key(&tpred, 1);
            if active_preds.contains(tkey) || want_u_slot || want_node_kind_name {
                active_traits_by_kind
                    .entry(ti.node_kind)
                    .or_default()
                    .push((ti, tkey));
            }
        }

        let mut list_buf: Vec<SessionAgnosticValue> = Vec::new();

        for (i, hdr) in arena.nodes.iter().enumerate() {
            let nid = NodeId(i as u32);
            let Some(local) = ctx.ast_ids.local_of(nid) else {
                continue;
            };
            let slots = arena.node_slots(nid);

            if want_node_kind {
                out.push(
                    k_node_kind,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::LocalNode(local),
                        SessionAgnosticValue::Int(hdr.kind as i64),
                    ]),
                );
            }

            let is_err = hdr.has_error() || hdr.is_bogus();
            let has_missing = slots
                .iter()
                .any(|s| matches!(s.decode(), DecodedSlot::MissingRequired));

            if want_is_incomplete && (is_err || has_missing) {
                out.push(
                    k_is_incomplete,
                    SessionAgnosticRow(smallvec![SessionAgnosticValue::LocalNode(local)]),
                );
            }

            if want_syntax_error && (is_err || has_missing) {
                let err_code = if hdr.is_bogus() {
                    1i64
                } else if has_missing {
                    2i64
                } else {
                    3i64
                };
                out.push(
                    k_syntax_error,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::LocalNode(local),
                        SessionAgnosticValue::Int(err_code),
                    ]),
                );
            }

            if let Some(impls) = active_traits_by_kind.get(&hdr.kind) {
                for (ti, tkey) in impls {
                    if active_preds.contains(*tkey) {
                        out.push(
                            *tkey,
                            SessionAgnosticRow(smallvec![SessionAgnosticValue::LocalNode(local)]),
                        );
                    }
                    if want_node_kind_name {
                        let qualified = format!("{}::{}", self.tables.language_name, ti.node_name);
                        out.push(
                            k_node_kind_name,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::LocalNode(local),
                                SessionAgnosticValue::Str(qualified.into_boxed_str()),
                            ]),
                        );
                    }
                    if want_u_slot {
                        for m in ti.methods {
                            let Some(sidx) = m.slot_index else {
                                continue;
                            };
                            let Some(slot) = slots.get(sidx as usize) else {
                                continue;
                            };
                            let val = match slot.decode() {
                                DecodedSlot::LocalNode(c) => {
                                    ctx.ast_ids.local_of(NodeId(c)).map(SessionAgnosticValue::LocalNode)
                                }
                                DecodedSlot::LocalToken(t) => Some(SessionAgnosticValue::Int(t as i64)),
                                _ => None,
                            };
                            if let Some(v) = val {
                                out.push(
                                    k_u_slot,
                                    SessionAgnosticRow(smallvec![
                                        SessionAgnosticValue::LocalNode(local),
                                        SessionAgnosticValue::Str(m.name.into()),
                                        v,
                                    ]),
                                );
                            }
                        }
                    }
                }
            }

            if want_slot || want_list_len || want_list_elem {
                list_buf.clear();
                for (sidx, slot) in slots.iter().enumerate() {
                    let val = match slot.decode() {
                        DecodedSlot::LocalNode(c) => {
                            let v = ctx
                                .ast_ids
                                .local_of(NodeId(c))
                                .map(SessionAgnosticValue::LocalNode);
                            if let Some(ref lv) = v {
                                list_buf.push(lv.clone());
                            }
                            v
                        }
                        DecodedSlot::LocalToken(t) => Some(SessionAgnosticValue::Int(t as i64)),
                        _ => None,
                    };
                    if want_slot
                        && let Some(v) = val
                    {
                        out.push(
                            k_slot,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::LocalNode(local),
                                SessionAgnosticValue::Int(sidx as i64),
                                v,
                            ]),
                        );
                    }
                }
                if want_list_len && (hdr.is_list() || !list_buf.is_empty()) {
                    out.push(
                        k_list_len,
                        SessionAgnosticRow(smallvec![
                            SessionAgnosticValue::LocalNode(local),
                            SessionAgnosticValue::Int(list_buf.len() as i64),
                        ]),
                    );
                }
                if want_list_elem {
                    for (idx, elem) in list_buf.iter().enumerate() {
                        out.push(
                            k_list_elem,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::LocalNode(local),
                                SessionAgnosticValue::Int(idx as i64),
                                elem.clone(),
                            ]),
                        );
                    }
                }
            }

            if want_token_text {
                let mut tok_count = 0usize;
                let mut single_tok_text: Option<&str> = None;
                let mut has_child_node = false;
                for slot in slots {
                    match slot.decode() {
                        DecodedSlot::LocalToken(t) => {
                            let txt = arena.token_str(t, static_text);
                            if !txt.is_empty() {
                                tok_count += 1;
                                single_tok_text = Some(txt);
                            }
                        }
                        DecodedSlot::LocalNode(_)
                        | DecodedSlot::External(_)
                        | DecodedSlot::BoundaryStub(_) => {
                            has_child_node = true;
                        }
                        _ => {}
                    }
                }
                if !has_child_node
                    && tok_count == 1
                    && let Some(txt) = single_tok_text
                {
                    let trimmed = txt.trim();
                    if !trimmed.is_empty() {
                        out.push(
                            k_token_text,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::LocalNode(local),
                                SessionAgnosticValue::Str(trimmed.into()),
                            ]),
                        );
                    }
                }
            }
        }

        if want_token_text {
            for t in 0..arena.tokens.len() as u32 {
                let txt = arena.token_str(t, static_text);
                out.push(
                    k_token_text,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::Int(t as i64),
                        SessionAgnosticValue::Str(txt.into()),
                    ]),
                );
            }
        }
    }
}

/// 将 04 语义层结果按需投影为会话无关 EDB 切片（规格 05 §2.3）
#[allow(clippy::too_many_arguments)]
pub fn project_sem_facts(
    resolved: &ResolvedBody,
    scope_graph: &ScopeGraph,
    type_interner: &mut TypeInterner,
    type_ids: &[TypeTermId],
    effective_members: &[EffectiveTypeMember],
    unresolved_members: &[(CanonicalAstId, CanonicalAstId, SymbolId)],
    interner: &ConcurrentInterner,
    active_preds: &CanonicalPredicateSet,
    out: &mut SessionAgnosticFactSink,
) {
    let k_resolves_to = pred_key("resolves_to", 2);
    let k_entity_kind = pred_key("entity_kind", 2);
    let k_local_type_of = pred_key("local_type_of", 2);
    let k_unresolved_member = pred_key("unresolved_member_access", 3);
    let k_effective_member = pred_key("effective_type_member", 4);
    let k_type_nominal = pred_key("type_nominal", 2);
    let k_type_arg = pred_key("type_arg", 3);
    let k_type_wrapper = pred_key("type_wrapper", 3);
    let k_type_union_member = pred_key("type_union_member", 2);

    if active_preds.contains(k_resolves_to) {
        for (&ref_id, res) in &resolved.resolutions {
            if let Resolution::Exact(decl_id) = res {
                out.push(
                    k_resolves_to,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::CanonicalAst(ref_id),
                        SessionAgnosticValue::Int(decl_id.0 as i64),
                    ]),
                );
            }
        }
    }

    let want_ek = active_preds.contains(k_entity_kind);
    let want_lt = active_preds.contains(k_local_type_of);
    if want_ek || want_lt {
        for (&decl_id, decl) in &scope_graph.decls {
            if want_ek {
                let kind_str = match decl.meta.entity_kind {
                    EntityKind::Module => "Module",
                    EntityKind::Type => "Type",
                    EntityKind::Value => "Value",
                };
                out.push(
                    k_entity_kind,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::Int(decl_id.0 as i64),
                        SessionAgnosticValue::Str(kind_str.into()),
                    ]),
                );
            }
            if want_lt
                && let Some(ref tt) = decl.meta.type_term
            {
                let tid = type_interner.intern(tt.clone());
                out.push(
                    k_local_type_of,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::CanonicalAst(decl.canonical_ast_id),
                        SessionAgnosticValue::Type(tid),
                    ]),
                );
            }
        }
    }

    if active_preds.contains(k_unresolved_member) {
        for &(node, recv, sym) in unresolved_members {
            let name = interner.resolve(sym);
            out.push(
                k_unresolved_member,
                SessionAgnosticRow(smallvec![
                    SessionAgnosticValue::CanonicalAst(node),
                    SessionAgnosticValue::CanonicalAst(recv),
                    SessionAgnosticValue::Str(name.as_ref().into()),
                ]),
            );
        }
    }

    if active_preds.contains(k_effective_member) {
        for m in effective_members {
            let name = interner.resolve(m.member_name);
            let status = if m.status <= 1 { "Exact" } else { "Ambiguous" };
            out.push(
                k_effective_member,
                SessionAgnosticRow(smallvec![
                    SessionAgnosticValue::Int(m.type_decl.0 as i64),
                    SessionAgnosticValue::Str(name.as_ref().into()),
                    SessionAgnosticValue::Int(m.target_decl.0 as i64),
                    SessionAgnosticValue::Str(status.into()),
                ]),
            );
        }
    }

    let want_tn = active_preds.contains(k_type_nominal);
    let want_ta = active_preds.contains(k_type_arg);
    let want_tw = active_preds.contains(k_type_wrapper);
    let want_tu = active_preds.contains(k_type_union_member);
    if want_tn || want_ta || want_tw || want_tu {
        for &tid in type_ids {
            let Some(term) = type_interner.term(tid) else {
                continue;
            };
            match term {
                TypeTerm::Nominal { type_decl, args } => {
                    if want_tn {
                        out.push(
                            k_type_nominal,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::Type(tid),
                                SessionAgnosticValue::Int(type_decl.0 as i64),
                            ]),
                        );
                    }
                    if want_ta {
                        for (aidx, arg) in args.iter().enumerate() {
                            let arg_tid = type_interner.intern(arg.clone());
                            out.push(
                                k_type_arg,
                                SessionAgnosticRow(smallvec![
                                    SessionAgnosticValue::Type(tid),
                                    SessionAgnosticValue::Int(aidx as i64),
                                    SessionAgnosticValue::Type(arg_tid),
                                ]),
                            );
                        }
                    }
                }
                TypeTerm::Wrapper { kind, inner } => {
                    if want_tw {
                        let kstr = match kind {
                            WrapperKind::Ptr => "Ptr",
                            WrapperKind::Ref => "Ref",
                            WrapperKind::Optional => "Optional",
                        };
                        let inner_tid = type_interner.intern((*inner).clone());
                        out.push(
                            k_type_wrapper,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::Type(tid),
                                SessionAgnosticValue::Str(kstr.into()),
                                SessionAgnosticValue::Type(inner_tid),
                            ]),
                        );
                    }
                }
                TypeTerm::Union(elems) => {
                    if want_tu {
                        for elem in elems.iter() {
                            let elem_tid = type_interner.intern(elem.clone());
                            out.push(
                                k_type_union_member,
                                SessionAgnosticRow(smallvec![
                                    SessionAgnosticValue::Type(tid),
                                    SessionAgnosticValue::Type(elem_tid),
                                ]),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn cfg_node_value(cfg: &BodyCfg, cid: lignin_sem::CfgNodeId) -> SessionAgnosticValue {
    if let Some(&local) = cfg.node_to_local.get(&cid) {
        SessionAgnosticValue::LocalNode(local)
    } else {
        // 高位置位 0x8000_0000 编码虚拟入口/出口/汇合节点，打包为边界作用域隔离的 SessionAstId，跨函数永不碰撞
        SessionAgnosticValue::LocalNode(LocalNodeIndex(0x8000_0000 | cid.0))
    }
}

/// 将按需块内轻量 CFG 投影为会话无关 EDB 切片（规格 05 §2.4）
pub fn project_cfg_facts(
    cfg: &BodyCfg,
    active_preds: &CanonicalPredicateSet,
    out: &mut SessionAgnosticFactSink,
) {
    let k_entry = pred_key("cfg_entry", 2);
    let k_exit = pred_key("cfg_exit", 2);
    let k_succ = pred_key("cfg_succ", 3);
    let k_branch = pred_key("cfg_branch", 3);
    let k_dom = pred_key("cfg_dom_interval", 3);
    let k_pdom = pred_key("cfg_pdom_interval", 3);
    let k_npdom = pred_key("cfg_normal_pdom_interval", 3);
    let k_node_bnd = pred_key("cfg_node_boundary", 2);

    let bval = SessionAgnosticValue::Int(cfg.boundary_id.0 as i64);

    if active_preds.contains(k_node_bnd) {
        for raw_id in 0..cfg.node_count as u32 {
            let cid = lignin_sem::CfgNodeId(raw_id);
            out.push(
                k_node_bnd,
                SessionAgnosticRow(smallvec![cfg_node_value(cfg, cid), bval.clone()]),
            );
        }
    }

    if active_preds.contains(k_entry) {
        out.push(
            k_entry,
            SessionAgnosticRow(smallvec![bval.clone(), cfg_node_value(cfg, cfg.entry)]),
        );
    }
    if active_preds.contains(k_exit) {
        out.push(
            k_exit,
            SessionAgnosticRow(smallvec![bval, cfg_node_value(cfg, cfg.virtual_exit)]),
        );
    }
    if active_preds.contains(k_succ) {
        for e in &cfg.edges {
            let ek = match e.kind {
                CfgEdgeKind::Normal => "Normal",
                CfgEdgeKind::Exceptional => "Exceptional",
                CfgEdgeKind::UnconditionalCleanup => "UnconditionalCleanup",
                CfgEdgeKind::ConditionalCleanup => "ConditionalCleanup",
            };
            out.push(
                k_succ,
                SessionAgnosticRow(smallvec![
                    cfg_node_value(cfg, e.from),
                    cfg_node_value(cfg, e.to),
                    SessionAgnosticValue::Str(ek.into()),
                ]),
            );
        }
    }
    if active_preds.contains(k_branch) {
        for b in &cfg.branch_edges {
            let bk = match b.kind {
                CfgBranchKind::True => "True",
                CfgBranchKind::False => "False",
                CfgBranchKind::Default => "Default",
                CfgBranchKind::LoopBack => "LoopBack",
                CfgBranchKind::Fallthrough => "Fallthrough",
            };
            out.push(
                k_branch,
                SessionAgnosticRow(smallvec![
                    cfg_node_value(cfg, b.from),
                    SessionAgnosticValue::Str(bk.into()),
                    cfg_node_value(cfg, b.to),
                ]),
            );
        }
    }
    if active_preds.contains(k_dom) {
        for (&nid, iv) in &cfg.dom_intervals {
            out.push(
                k_dom,
                SessionAgnosticRow(smallvec![
                    cfg_node_value(cfg, nid),
                    SessionAgnosticValue::Int(iv.tin as i64),
                    SessionAgnosticValue::Int(iv.tout as i64),
                ]),
            );
        }
    }
    if active_preds.contains(k_pdom) {
        for (&nid, iv) in &cfg.pdom_intervals {
            out.push(
                k_pdom,
                SessionAgnosticRow(smallvec![
                    cfg_node_value(cfg, nid),
                    SessionAgnosticValue::Int(iv.tin as i64),
                    SessionAgnosticValue::Int(iv.tout as i64),
                ]),
            );
        }
    }
    if active_preds.contains(k_npdom) {
        for (&nid, iv) in &cfg.normal_pdom_intervals {
            out.push(
                k_npdom,
                SessionAgnosticRow(smallvec![
                    cfg_node_value(cfg, nid),
                    SessionAgnosticValue::Int(iv.tin as i64),
                    SessionAgnosticValue::Int(iv.tout as i64),
                ]),
            );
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

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_std::{StaticTraitImpl, StaticTraitMethod};
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    #[test]
    fn trait_pred_name_converts_pascal_case() {
        assert_eq!(trait_pred_name("CallExpr"), "u_call_expr");
        assert_eq!(trait_pred_name("FunctionDecl"), "u_function_decl");
        assert_eq!(trait_pred_name("CleanupScope"), "u_cleanup_scope");
        assert_eq!(trait_pred_name("TypeDecl"), "u_type_decl");
    }

    #[test]
    fn table_driven_projector_emits_only_active_predicates() {
        static METHODS: &[StaticTraitMethod] = &[StaticTraitMethod {
            name: "callee",
            slot_index: Some(0),
            expr: "(. self callee)",
        }];
        static TRAITS: &[StaticTraitImpl] = &[StaticTraitImpl {
            trait_name: "CallExpr",
            node_name: "Call",
            node_kind: 10,
            methods: METHODS,
        }];
        static TABLES: StaticSemFactTables = StaticSemFactTables {
            language_name: "test",
            trait_impls: TRAITS,
            scope_rules: &[],
            typing_rules: &[],
        };

        let mut rt = HostRuntime::new();
        rt.start_node(10, false, 0); // CallExpr
        rt.start_node(11, false, 0); // callee ident
        rt.push_token(20, 0, 3, true); // "foo"
        rt.finish_node();
        rt.finish_node();
        let out = TreeSink::build("foo", &rt.events, TreeSinkConfig::simple(|_| None));
        let interner = ConcurrentInterner::new();
        let ctx = SemanticBuildCtx {
            file_id: FileId(1),
            boundary_id: BoundaryId::ROOT,
            ast_ids: &out.ast_ids,
            interner: &interner,
        };

        let projector = TableDrivenFactProjector::new(Arc::new(TABLES), None);
        let mut active = CanonicalPredicateSet::default();
        active.insert(pred_key("u_call_expr", 1));
        active.insert(pred_key("u_slot", 3));
        active.insert(pred_key("token_text", 2));

        let mut sink = SessionAgnosticFactSink::default();
        projector.project_boundary_facts(&ctx, &out.subtree, &active, &mut sink);
        let finalized = sink.finalize();

        assert!(finalized.contains_key(&pred_key("u_call_expr", 1)));
        assert!(finalized.contains_key(&pred_key("u_slot", 3)));
        assert!(finalized.contains_key(&pred_key("token_text", 2)));
        // Demand-driven: node_kind was NOT requested
        assert!(!finalized.contains_key(&pred_key("node_kind", 2)));
    }
}
