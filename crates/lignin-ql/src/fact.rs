//! Session-independent fact slices, session-local facts and on-demand projection of extensional
//! database (EDB) predicates.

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

/// A single-word shared handle keeps packed tuples compact even for
/// predicates without strings. Ordering and equality use the text itself.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FactString(Arc<String>);

impl From<String> for FactString {
    fn from(text: String) -> Self {
        Self(Arc::new(text))
    }
}

impl From<&str> for FactString {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl std::ops::Deref for FactString {
    type Target = str;
    fn deref(&self) -> &str {
        self.0.as_str()
    }
}

impl AsRef<str> for FactString {
    fn as_ref(&self) -> &str {
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FactValue {
    Ast(SessionAstId),
    Sym(SymbolId),
    Type(TypeTermId),
    Int(i64),
    Str(FactString),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FactTuple(pub SmallVec<[FactValue; 3]>);

impl FactTuple {
    pub fn new(vals: impl Into<SmallVec<[FactValue; 3]>>) -> Self {
        Self(vals.into())
    }
}

/// A session-independent fact value used by Salsa Layer 4 and the disk cache.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SessionAgnosticValue {
    LocalNode(LocalNodeIndex),
    CanonicalAst(CanonicalAstId),
    Sym(SymbolId),
    Type(TypeTermId),
    Int(i64),
    Str(FactString),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionAgnosticRow(pub SmallVec<[SessionAgnosticValue; 3]>);

/// Rows of a single predicate have a common arity. Keep only the occupied
/// columns and one row count per block, including for a true nullary fact.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FactRows {
    flat: Box<[SessionAgnosticValue]>,
    count: usize,
}

impl FactRows {
    pub fn from_flat(count: usize, values: Vec<SessionAgnosticValue>) -> Option<Self> {
        if count == 0 && !values.is_empty()
            || count > 1 && (values.is_empty() || values.len() % count != 0)
        {
            return None;
        }
        Some(Self {
            flat: values.into_boxed_slice(),
            count,
        })
    }

    pub fn values(&self) -> &[SessionAgnosticValue] {
        &self.flat
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &[SessionAgnosticValue]> {
        let arity = self.flat.len() / self.count.max(1);
        (0..self.count).map(move |i| &self.flat[i * arity..(i + 1) * arity])
    }
}

impl From<Vec<SessionAgnosticRow>> for FactRows {
    fn from(rows: Vec<SessionAgnosticRow>) -> Self {
        let count = rows.len();
        let arity = rows.first().map_or(0, |row| row.0.len());
        let mut values = Vec::with_capacity(count * arity);
        for row in rows {
            assert_eq!(row.0.len(), arity, "predicate arity mismatch");
            values.extend(row.0);
        }
        Self::from_flat(count, values).expect("fact rows must be deduplicated")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionAgnosticFactSlice {
    pub predicate: CanonicalPredicateKey,
    pub rows: FactRows,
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
                        rows: rows.into(),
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

/// Maps predicates to the same `CanonicalPredicateKey` in the planner and every projection.
pub fn pred_key(name: &str, arity: u16) -> CanonicalPredicateKey {
    let ns = if name.starts_with("cfg_") {
        "cfg"
    } else if matches!(
        name,
        "resolves_to"
            | "entity_kind"
            | "private_decl"
            | "local_type_of"
            | "resolved_member_access"
            | "unresolved_member_access"
            | "effective_type_member"
            | "type_nominal"
            | "type_arg"
            | "type_wrapper"
            | "type_union_member"
            | "call_explicit_type"
            | "call_inferred_type"
    ) {
        "sem"
    } else {
        "std"
    };
    CanonicalPredicateKey::compute(ns, name, arity.min(u8::MAX as u16) as u8, 1)
}

/// Converts a PascalCase universal trait name to a `u_<snake_case>` predicate.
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

/// Determines which EDB predicates the active rules reference.
pub fn plan_active_predicates(program: &LigqProgram) -> CanonicalPredicateSet {
    CanonicalPredicateSet(active_predicate_names(program).into_keys().collect())
}

pub fn active_predicate_names(program: &LigqProgram) -> BTreeMap<CanonicalPredicateKey, String> {
    let rules = program
        .rules
        .iter()
        .chain(program.queries.iter().map(|q| &q.rule))
        .chain(program.rewrites.iter().map(|rw| &rw.when_rule));
    let derived: BTreeSet<_> = rules.clone().map(|r| &r.head.predicate).collect();
    let mut names = BTreeMap::new();
    for rule in rules {
        for (name, arity) in rule
            .positive_body
            .iter()
            .map(|a| (&a.predicate, a.terms.len()))
            .chain(
                rule.negated_body
                    .iter()
                    .filter(|n| !n.is_ne_constraint)
                    .map(|a| (&a.predicate, a.terms.len())),
            )
        {
            if !derived.contains(name) {
                names.insert(pred_key(name, arity as u16), name.clone());
            }
        }
    }
    names
}

pub fn is_cfg_predicate(key: CanonicalPredicateKey) -> bool {
    static KEYS: std::sync::LazyLock<BTreeSet<CanonicalPredicateKey>> =
        std::sync::LazyLock::new(|| {
            [
                ("cfg_entry", 2),
                ("cfg_exit", 2),
                ("cfg_succ", 3),
                ("cfg_branch", 3),
                ("cfg_dom_interval", 3),
                ("cfg_pdom_interval", 3),
                ("cfg_normal_pdom_interval", 3),
                ("cfg_node_boundary", 2),
                ("cfg_nonterminating", 1),
                ("acquire_failed", 2),
                ("acquire_ok", 2),
                ("closes_res", 2),
                ("escapes_res", 2),
            ]
            .map(|(n, a)| pred_key(n, a))
            .into()
        });
    KEYS.contains(&key)
}

pub fn is_sem_predicate(key: CanonicalPredicateKey) -> bool {
    static KEYS: std::sync::LazyLock<BTreeSet<CanonicalPredicateKey>> =
        std::sync::LazyLock::new(|| {
            [
                ("resolves_to", 2),
                ("call_callee", 2),
                ("call_target", 2),
                ("call_receiver", 2),
                ("call_explicit_type", 3),
                ("call_inferred_type", 3),
                ("plugin_fault", 2),
                ("entity_kind", 2),
                ("private_decl", 1),
                ("local_type_of", 2),
                ("resolved_member_access", 3),
                ("unresolved_member_access", 3),
                ("effective_type_member", 4),
                ("type_nominal", 2),
                ("type_arg", 3),
                ("type_wrapper", 3),
                ("type_union_member", 2),
            ]
            .map(|(n, a)| pred_key(n, a))
            .into()
        });
    KEYS.contains(&key)
}

/// Session-local bidirectional mapping between `(FileId, BoundaryId)` and `BoundaryInternId`.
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
            let mut vals = SmallVec::with_capacity(row.len());
            for v in row {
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

/// Loads projected, session-independent fact slices into a `DatalogEngine`.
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

#[derive(Clone, Copy, Debug, Default)]
pub struct ProjectionConfig {
    pub list_containers: &'static [&'static str],
    pub protected_import_tokens: &'static [&'static str],
}

pub trait FactProjector: Send + Sync + 'static {
    fn projection_config(&self) -> ProjectionConfig;
    fn node_schema(&self, kind: u16) -> Option<(&str, &[(String, usize)])>;
    fn project_boundary_facts(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
        active_preds: &CanonicalPredicateSet,
        out: &mut SessionAgnosticFactSink,
    );
}

pub struct TableDrivenFactProjector {
    config: ProjectionConfig,
    pub tables: Arc<lignin_std::OwnedSemFactTables>,
    schema: BTreeMap<u16, (String, Vec<(String, usize)>)>,
    tokens: lignin_std::TokenText,
}

pub type StaticNodeFields = &'static [(u16, &'static str, &'static [(&'static str, usize)])];

/// Static grammars supply field indices alongside their semantic facts.
pub trait StaticQueryLanguage: lignin_sem::StaticSemanticLanguage {
    const NODE_FIELDS: StaticNodeFields;
    const PROJECTION: ProjectionConfig = ProjectionConfig {
        list_containers: &[],
        protected_import_tokens: &[],
    };

    fn fact_projector() -> TableDrivenFactProjector {
        TableDrivenFactProjector::new(Self::SEM_TABLES, Self::static_token_text, Self::PROJECTION)
            .with_schema(Self::NODE_FIELDS)
    }
}

impl TableDrivenFactProjector {
    pub fn new(
        tables: &StaticSemFactTables,
        static_text: fn(u16) -> Option<&'static str>,
        config: ProjectionConfig,
    ) -> Self {
        Self {
            config,
            tables: Arc::new(lignin_std::OwnedSemFactTables::from_static(tables, "")),
            schema: BTreeMap::new(),
            tokens: lignin_std::TokenText::Static(static_text),
        }
    }

    fn with_schema(mut self, fields: StaticNodeFields) -> Self {
        self.schema = fields
            .iter()
            .map(|(k, n, f)| {
                (
                    *k,
                    (
                        n.to_string(),
                        f.iter().map(|(name, i)| (name.to_string(), *i)).collect(),
                    ),
                )
            })
            .collect();
        self
    }

    pub fn from_owned(
        tables: Arc<lignin_std::OwnedSemFactTables>,
        syntax: Arc<dyn lignin_std::SyntaxDriver>,
        schema: BTreeMap<u16, (String, Vec<(String, usize)>)>,
        config: ProjectionConfig,
    ) -> Self {
        Self {
            config,
            tables,
            tokens: lignin_std::TokenText::Dynamic(syntax),
            schema,
        }
    }
}

impl FactProjector for TableDrivenFactProjector {
    fn projection_config(&self) -> ProjectionConfig {
        self.config
    }

    fn node_schema(&self, kind: u16) -> Option<(&str, &[(String, usize)])> {
        self.schema
            .get(&kind)
            .map(|(name, fields)| (name.as_str(), fields.as_slice()))
    }
    fn project_boundary_facts(
        &self,
        ctx: &SemanticBuildCtx<'_>,
        boundary: &GreenSubtree,
        active_preds: &CanonicalPredicateSet,
        out: &mut SessionAgnosticFactSink,
    ) {
        let arena = &boundary.arena;
        let static_text = |kind| self.tokens.get(kind);

        let call_arg = pred_key("call_argument", 3);
        let fn_param = pred_key("function_parameter", 3);
        let want_arg = active_preds.contains(call_arg);
        let want_param = active_preds.contains(fn_param);
        let k_import_binding = pred_key("import_binding", 2);
        let want_import_binding = active_preds.contains(k_import_binding);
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
            Vec<(&lignin_std::OwnedTraitImpl, CanonicalPredicateKey)>,
        > = BTreeMap::new();
        for ti in &self.tables.trait_impls {
            let tpred = trait_pred_name(&ti.trait_name);
            let tkey = pred_key(&tpred, 1);
            if active_preds.contains(tkey)
                || want_u_slot
                || want_node_kind_name
                || (want_arg && ti.trait_name == "CallExpr")
                || (want_param && ti.trait_name == "FunctionDecl")
                || (want_import_binding && ti.trait_name == "ImportDecl")
            {
                active_traits_by_kind
                    .entry(ti.node_kind)
                    .or_default()
                    .push((ti, tkey));
            }
        }

        let mut list_buf: Vec<SessionAgnosticValue> = Vec::new();
        let mut single_token = if want_token_text {
            vec![None; arena.nodes.len()]
        } else {
            Vec::new()
        };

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

            let is_err = hdr.has_error() || hdr.is_bogus() || hdr.is_incomplete();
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

            if (want_node_kind_name || want_slot)
                && let Some((name, fields)) = self.schema.get(&hdr.kind)
            {
                if want_node_kind_name {
                    let qualified = format!("{}::{}", self.tables.language_name, name);
                    out.push(
                        k_node_kind_name,
                        SessionAgnosticRow(smallvec![
                            SessionAgnosticValue::LocalNode(local),
                            SessionAgnosticValue::Str(qualified.into())
                        ]),
                    );
                }
                if want_slot {
                    for (field, index) in fields {
                        let Some(slot) = slots.get(*index) else {
                            continue;
                        };
                        let value = match slot.decode() {
                            DecodedSlot::LocalNode(c) => ctx
                                .ast_ids
                                .local_of(NodeId(c))
                                .map(SessionAgnosticValue::LocalNode),
                            DecodedSlot::LocalToken(t) => Some(SessionAgnosticValue::LocalNode(
                                LocalNodeIndex(0x4000_0000 | t),
                            )),
                            DecodedSlot::BoundaryStub(i) => {
                                Some(SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                                    ctx.file_id,
                                    arena.boundary_stubs[i as usize].boundary_id,
                                    LocalNodeIndex(0),
                                )))
                            }
                            _ => None,
                        };
                        if let Some(v) = value {
                            out.push(
                                k_slot,
                                SessionAgnosticRow(smallvec![
                                    SessionAgnosticValue::LocalNode(local),
                                    SessionAgnosticValue::Str(field.as_str().into()),
                                    v
                                ]),
                            );
                        }
                    }
                }
            }

            if let Some(impls) = active_traits_by_kind.get(&hdr.kind) {
                for (ti, tkey) in impls {
                    let positions = match ti.trait_name.as_str() {
                        "CallExpr" if want_arg => Some(("args", call_arg)),
                        "FunctionDecl" if want_param => Some(("params", fn_param)),
                        _ => None,
                    };
                    if let Some((field, key)) = positions
                        && let Some(slot) = ti
                            .methods
                            .iter()
                            .find(|m| m.name == field)
                            .and_then(|m| m.slot_index)
                        && let Some(DecodedSlot::LocalNode(list)) =
                            slots.get(slot as usize).map(|s| s.decode())
                    {
                        let mut container = NodeId(list);
                        let children = |node| {
                            arena
                                .node_slots(node)
                                .iter()
                                .filter_map(|s| match s.decode() {
                                    DecodedSlot::LocalNode(raw) => Some(NodeId(raw)),
                                    _ => None,
                                })
                        };
                        while !arena.nodes[container.0 as usize].is_list() {
                            let Some(inner) = children(container).next() else {
                                break;
                            };
                            container = inner;
                        }
                        let mut index = 0;
                        for mut item in children(container) {
                            loop {
                                let kind = arena.nodes[item.0 as usize].kind;
                                if key == fn_param
                                    && self.tables.trait_impls.iter().any(|ti| {
                                        ti.trait_name == "ParamDecl" && ti.node_kind == kind
                                    })
                                {
                                    break;
                                }
                                let name = self.schema.get(&kind).map(|s| s.0.as_str());
                                if key == call_arg
                                    && !matches!(
                                        name,
                                        Some(
                                            "ArgItem"
                                                | "CallArg"
                                                | "TypeOrExpr"
                                                | "NormalExpr"
                                                | "Expr"
                                        ) | None
                                    )
                                {
                                    break;
                                }
                                let Some(child) = children(item).next() else {
                                    break;
                                };
                                item = child;
                            }
                            if key == fn_param
                                && !self.tables.trait_impls.iter().any(|ti| {
                                    ti.trait_name == "ParamDecl"
                                        && ti.node_kind == arena.nodes[item.0 as usize].kind
                                })
                            {
                                continue;
                            }
                            if let Some(element) = ctx.ast_ids.local_of(item) {
                                out.push(
                                    key,
                                    SessionAgnosticRow(smallvec![
                                        SessionAgnosticValue::LocalNode(local),
                                        SessionAgnosticValue::Int(index),
                                        SessionAgnosticValue::LocalNode(element)
                                    ]),
                                );
                            }
                            index += 1;
                        }
                    }
                    if want_import_binding && ti.trait_name == "ImportDecl" {
                        // Only remove an import statement when every binding can be removed together.
                        let mut stack = vec![nid];
                        let mut bindings = Vec::new();
                        let mut protected = false;
                        while let Some(node) = stack.pop() {
                            let kind = arena.nodes[node.0 as usize].kind;
                            if self.tables.scope_rules.iter().any(|r| {
                                r.node_kind == kind
                                    && matches!(
                                        r.action,
                                        lignin_std::OwnedScopeAction::Import { .. }
                                    )
                            }) && let Some(binding) = ctx.ast_ids.local_of(node)
                            {
                                bindings.push(binding);
                            }
                            for slot in arena.node_slots(node) {
                                match slot.decode() {
                                    DecodedSlot::LocalNode(child) => stack.push(NodeId(child)),
                                    DecodedSlot::LocalToken(t) if !protected => {
                                        protected = self
                                            .config
                                            .protected_import_tokens
                                            .contains(&arena.token_str(t, static_text));
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if !protected {
                            for binding in bindings {
                                out.push(
                                    k_import_binding,
                                    SessionAgnosticRow(smallvec![
                                        SessionAgnosticValue::LocalNode(local),
                                        SessionAgnosticValue::LocalNode(binding)
                                    ]),
                                );
                            }
                        }
                    }
                    if active_preds.contains(*tkey) {
                        out.push(
                            *tkey,
                            SessionAgnosticRow(smallvec![SessionAgnosticValue::LocalNode(local)]),
                        );
                    }
                    if want_node_kind_name && self.schema.is_empty() {
                        let qualified = format!("{}::{}", self.tables.language_name, ti.node_name);
                        out.push(
                            k_node_kind_name,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::LocalNode(local),
                                SessionAgnosticValue::Str(qualified.into()),
                            ]),
                        );
                    }
                    if want_u_slot {
                        for m in &ti.methods {
                            let Some(sidx) = m.slot_index else {
                                continue;
                            };
                            let Some(slot) = slots.get(sidx as usize) else {
                                continue;
                            };
                            let slot = if ti.trait_name == "MemberAccess"
                                && m.name == "member"
                                && let DecodedSlot::LocalNode(child) = slot.decode()
                            {
                                arena
                                    .node_slots(NodeId(child))
                                    .iter()
                                    .rev()
                                    .find(|s| matches!(s.decode(), DecodedSlot::LocalToken(_)))
                                    .unwrap_or(slot)
                            } else {
                                slot
                            };
                            let val = match slot.decode() {
                                DecodedSlot::LocalNode(c) => ctx
                                    .ast_ids
                                    .local_of(NodeId(c))
                                    .map(SessionAgnosticValue::LocalNode),
                                DecodedSlot::LocalToken(t) => {
                                    Some(SessionAgnosticValue::LocalNode(LocalNodeIndex(
                                        0x4000_0000 | t,
                                    )))
                                }
                                DecodedSlot::BoundaryStub(i) => {
                                    Some(SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                                        ctx.file_id,
                                        arena.boundary_stubs[i as usize].boundary_id,
                                        LocalNodeIndex(0),
                                    )))
                                }

                                _ => None,
                            };
                            if let Some(v) = val {
                                out.push(
                                    k_u_slot,
                                    SessionAgnosticRow(smallvec![
                                        SessionAgnosticValue::LocalNode(local),
                                        SessionAgnosticValue::Str(m.name.as_str().into()),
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
                        DecodedSlot::LocalToken(t) => Some(SessionAgnosticValue::LocalNode(
                            LocalNodeIndex(0x4000_0000 | t),
                        )),
                        DecodedSlot::BoundaryStub(i) => {
                            Some(SessionAgnosticValue::CanonicalAst(CanonicalAstId::new(
                                ctx.file_id,
                                arena.boundary_stubs[i as usize].boundary_id,
                                LocalNodeIndex(0),
                            )))
                        }

                        _ => None,
                    };
                    if want_slot && let Some(v) = val {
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
                let container = (want_list_len || want_list_elem)
                    && self.schema.get(&hdr.kind).is_some_and(|(name, _)| {
                        self.config.list_containers.contains(&name.as_str())
                    });
                if container {
                    list_buf.clear();
                    let mut children = slots;
                    while let Some(node) = children.iter().find_map(|s| match s.decode() {
                        DecodedSlot::LocalNode(n) => Some(NodeId(n)),
                        _ => None,
                    }) {
                        let head = &arena.nodes[node.0 as usize];
                        children = arena.node_slots(node);
                        if head.is_list() {
                            for elem in children {
                                if let DecodedSlot::LocalNode(n) = elem.decode()
                                    && let Some(l) = ctx.ast_ids.local_of(NodeId(n))
                                {
                                    list_buf.push(SessionAgnosticValue::LocalNode(l));
                                }
                            }
                            break;
                        }
                        if !self
                            .schema
                            .get(&head.kind)
                            .is_some_and(|(name, _)| name == "ArgList")
                        {
                            break;
                        }
                    }
                }
                if want_list_len && (container || hdr.is_list() || !list_buf.is_empty()) {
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
                let mut token = None;
                for slot in slots {
                    let child = match slot.decode() {
                        DecodedSlot::LocalToken(t) if arena.tokens[t as usize].is_virtual() => {
                            continue;
                        }
                        DecodedSlot::Empty => continue,
                        DecodedSlot::LocalToken(t) => Some(t),
                        DecodedSlot::LocalNode(n) => single_token[n as usize],
                        _ => None,
                    };
                    if child.is_none() || token.is_some() {
                        token = None;
                        break;
                    }
                    token = child;
                }
                single_token[i] = token;
                if let Some(t) = token {
                    let txt = arena.token_str(t, static_text);
                    if !txt.is_empty() {
                        out.push(
                            k_token_text,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::LocalNode(local),
                                SessionAgnosticValue::Str(txt.into()),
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
                        SessionAgnosticValue::LocalNode(LocalNodeIndex(0x4000_0000 | t)),
                        SessionAgnosticValue::Str(txt.into()),
                    ]),
                );
            }
        }
    }
}

/// Projects the requested semantic facts into session-independent EDB slices.
#[allow(clippy::too_many_arguments)]
pub fn project_sem_facts(
    resolved: &ResolvedBody,
    scope_graph: &ScopeGraph,
    type_interner: &TypeInterner,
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
            if let Resolution::Exact(decl_id) = res
                && let Some(decl) = scope_graph.decls.get(decl_id)
            {
                out.push(
                    k_resolves_to,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::CanonicalAst(ref_id),
                        SessionAgnosticValue::CanonicalAst(decl.canonical_ast_id),
                    ]),
                );
            }
        }
    }

    let fault = pred_key("plugin_fault", 2);
    if active_preds.contains(fault) {
        for (&id, res) in &resolved.resolutions {
            if let Resolution::PluginFault(detail) = res {
                out.push(
                    fault,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::CanonicalAst(id),
                        SessionAgnosticValue::Str(detail.as_ref().into())
                    ]),
                );
            }
        }
    }

    let private = pred_key("private_decl", 1);
    let want_private = active_preds.contains(private);
    let want_ek = active_preds.contains(k_entity_kind);
    let want_lt = active_preds.contains(k_local_type_of);
    if want_ek || want_lt || want_private {
        for decl in scope_graph.decls.values() {
            if want_private && decl.meta.visibility == lignin_sem::Visibility::Private {
                out.push(
                    private,
                    SessionAgnosticRow(smallvec![SessionAgnosticValue::CanonicalAst(
                        decl.canonical_ast_id
                    )]),
                );
            }
            if want_ek {
                let kind_str = match decl.meta.entity_kind {
                    EntityKind::Module => "Module",
                    EntityKind::Type => "Type",
                    EntityKind::Value => "Value",
                };
                out.push(
                    k_entity_kind,
                    SessionAgnosticRow(smallvec![
                        SessionAgnosticValue::CanonicalAst(decl.canonical_ast_id),
                        SessionAgnosticValue::Str(kind_str.into()),
                    ]),
                );
            }
            if want_lt && let Some(ref tt) = decl.meta.type_term {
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
            let Some(owner) = scope_graph.decls.get(&m.type_decl) else {
                continue;
            };
            let Some(target) = scope_graph.decls.get(&m.target_decl) else {
                continue;
            };
            let name = interner.resolve(m.member_name);
            let status = if m.status <= 1 { "Exact" } else { "Ambiguous" };
            out.push(
                k_effective_member,
                SessionAgnosticRow(smallvec![
                    SessionAgnosticValue::CanonicalAst(owner.canonical_ast_id),
                    SessionAgnosticValue::Str(name.as_ref().into()),
                    SessionAgnosticValue::CanonicalAst(target.canonical_ast_id),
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
                    if want_tn && let Some(decl) = scope_graph.decls.get(&type_decl) {
                        out.push(
                            k_type_nominal,
                            SessionAgnosticRow(smallvec![
                                SessionAgnosticValue::Type(tid),
                                SessionAgnosticValue::CanonicalAst(decl.canonical_ast_id),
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
        // Reserve the high bit for synthetic entry, exit and merge nodes. The boundary in
        // `SessionAstId` keeps their IDs distinct across functions.
        SessionAgnosticValue::LocalNode(LocalNodeIndex(0x8000_0000 | cid.0))
    }
}

/// Project common file ownership operations. Tokens exclude comments and layout markers.
/// An acquisition's identity is its statement, so reusing a variable never merges openings.
pub fn project_resource_facts(
    cfg: &BodyCfg,
    tree: &GreenSubtree,
    ids: &lignin_syntax::LocalAstIdMap,
    syntax: &dyn lignin_std::SyntaxDriver,
    kinds: &lignin_sem::CfgSyntaxKinds,
    active: &CanonicalPredicateSet,
    out: &mut SessionAgnosticFactSink,
) {
    let [open, close, escape, failed] =
        ["acquire_ok", "closes_res", "escapes_res", "acquire_failed"].map(|p| pred_key(p, 2));
    if ![open, close, escape, failed]
        .iter()
        .any(|k| active.contains(*k))
    {
        return;
    }
    let arena = &tree.arena;
    let mut resources = BTreeMap::new();
    let mut errors = BTreeMap::new();
    let mut tokens = Vec::new();
    let mut stack = Vec::new();
    let mut by_source: Vec<_> = cfg
        .node_to_local
        .iter()
        .map(|(&cid, &local)| (local, cid))
        .collect();
    by_source.sort_unstable();
    let branches: BTreeMap<_, _> = cfg
        .branch_edges
        .iter()
        .filter(|e| matches!(e.kind, CfgBranchKind::True | CfgBranchKind::False))
        .map(|e| ((e.from, e.kind == CfgBranchKind::True), e.to))
        .collect();
    for (local, cid) in by_source {
        let Some(node) = ids.node_of(local) else {
            continue;
        };
        let kind = arena.nodes[node.0 as usize].kind;
        let branch = kinds.branch_kinds.contains(&kind);
        let ret = kinds.return_kinds.contains(&kind);
        let finalizer = kinds.finally_kinds.contains(&kind);
        let scoped = kinds.scoped_cleanup_kinds.contains(&kind);
        let deferred = kinds.unconditional_cleanup_kinds.contains(&kind);
        if !branch
            && !scoped
            && !ret
            && !finalizer
            && !deferred
            && !kinds.stmt_kinds.contains(&kind)
        {
            continue;
        }
        tokens.clear();
        stack.extend(arena.node_slots(node).iter().rev().copied());
        while let Some(slot) = stack.pop() {
            match slot.decode() {
                DecodedSlot::LocalNode(n) => {
                    let k = arena.nodes[n as usize].kind;
                    if (branch || scoped) && kinds.block_kinds.contains(&k) {
                        stack.clear();
                        break;
                    }
                    if finalizer
                        && (kinds.branch_kinds.contains(&k) || kinds.loop_kinds.contains(&k))
                    {
                        continue;
                    }
                    stack.extend(arena.node_slots(NodeId(n)).iter().rev().copied());
                }
                DecodedSlot::LocalToken(t) => {
                    let text = arena.token_str(t, |k| syntax.static_token_text(k));
                    if !text.is_empty() {
                        tokens.push(text);
                    }
                }
                _ => {}
            }
        }
        let here = cfg_node_value(cfg, cid);
        let mut emit = |key, a, b| {
            if active.contains(key) {
                out.push(key, SessionAgnosticRow(smallvec![a, b]));
            }
        };
        if branch {
            for w in tokens.windows(3) {
                if w[2] == "nil"
                    && matches!(w[1], "!=" | "==")
                    && let Some(&res) = errors.get(w[0])
                    && let Some(&dest) = branches.get(&(cid, w[1] == "!="))
                {
                    emit(
                        failed,
                        cfg_node_value(cfg, dest),
                        SessionAgnosticValue::LocalNode(res),
                    );
                }
            }
            continue;
        }
        if scoped {
            for w in tokens.windows(2) {
                if matches!(w[0], "with" | ",")
                    && let Some(&res) = resources.get(w[1])
                {
                    emit(close, here.clone(), SessionAgnosticValue::LocalNode(res));
                }
            }
            continue;
        }
        if ret {
            for (i, t) in tokens.iter().enumerate().skip(1) {
                if matches!(tokens[i - 1], "return" | "," | "(")
                    && !matches!(tokens.get(i + 1), Some(&"." | &"(" | &"["))
                    && let Some(&res) = resources.get(t)
                {
                    emit(escape, here.clone(), SessionAgnosticValue::LocalNode(res));
                }
            }
        } else if let Some(i) = tokens.iter().position(|t| matches!(*t, ":=" | "=")) {
            let lhs = &tokens[..i];
            let rhs = &tokens[i + 1..];
            let value = rhs.strip_suffix(&[";"]).unwrap_or(rhs);
            let mut value = value;
            while let ["(", inner @ .., ")"] = value {
                value = inner;
            }
            // A member store transfers the handle itself. An expression computed
            // from the handle, such as a read or a property, retains ownership.
            if tokens[i] == "="
                && let [receiver @ .., ".", member] = lhs
                && !receiver.is_empty()
                && !member.is_empty()
                && !receiver.contains(&",")
                && let [binding] = value
                && let Some(&res) = resources.get(binding)
            {
                emit(escape, here.clone(), SessionAgnosticValue::LocalNode(res));
                continue;
            }
            if lhs.contains(&".") {
                continue;
            }
            let name = if lhs.first() == Some(&"var") {
                lhs.get(1)
            } else {
                lhs.first()
            };
            if let Some(&name) = name
                && name != "_"
                && (rhs.starts_with(&["open", "("])
                    || (rhs.starts_with(&["os", "."])
                        && matches!(
                            rhs.get(2),
                            Some(&"Open" | &"OpenFile" | &"Create" | &"CreateTemp")
                        )
                        && rhs.get(3) == Some(&"(")))
            {
                resources.insert(name, local);
                if let Some(&err) = lhs.get(2)
                    && lhs.get(1) == Some(&",")
                    && err != "_"
                {
                    errors.insert(err, local);
                }
                emit(open, here.clone(), here.clone());
            }
        }
        for w in tokens.windows(4) {
            if w[1] == "."
                && matches!(w[2], "close" | "Close")
                && w[3] == "("
                && let Some(&res) = resources.get(w[0])
            {
                emit(close, here.clone(), SessionAgnosticValue::LocalNode(res));
            }
        }
    }
}

/// Projects a body's control-flow graph into session-independent EDB slices on demand.
pub fn project_cfg_facts(
    cfg: &BodyCfg,
    active_preds: &CanonicalPredicateSet,
    out: &mut SessionAgnosticFactSink,
) {
    let nonterminating = pred_key("cfg_nonterminating", 1);
    if active_preds.contains(nonterminating) {
        for edge in &cfg.branch_edges {
            if edge.kind == CfgBranchKind::LoopBack && !cfg.pdom_intervals.contains_key(&edge.to) {
                out.push(
                    nonterminating,
                    SessionAgnosticRow(smallvec![cfg_node_value(cfg, edge.from)]),
                );
            }
        }
    }
    let k_entry = pred_key("cfg_entry", 2);
    let k_exit = pred_key("cfg_exit", 2);
    let k_succ = pred_key("cfg_succ", 3);
    let k_branch = pred_key("cfg_branch", 3);
    let k_dom = pred_key("cfg_dom_interval", 3);
    let k_pdom = pred_key("cfg_pdom_interval", 3);
    let k_npdom = pred_key("cfg_normal_pdom_interval", 3);
    let k_node_bnd = pred_key("cfg_node_boundary", 2);

    let bval = SessionAgnosticValue::LocalNode(LocalNodeIndex(0));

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
    /// Full snapshots replace the active set. Deltas use empty slices for retractions.
    pub full: bool,
    pub slices: Vec<(FileId, BoundaryId, Arc<SessionAgnosticFactSlice>)>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RematerializeError {
    #[error("file {} changed on disk", file.0)]
    ExternalDrift { file: FileId },
    #[error("{0}")]
    IoError(Box<str>),
}

/// Interface between `lignin-ql` and `lignin-db`.
pub trait IncrementalFactSource {
    fn pull_dirty_slices(
        &self,
        since_rev: RevisionToken,
        active_preds: &CanonicalPredicateSet,
    ) -> DirtySliceBatch;
    fn resolve_canonical_id(
        &self,
        interns: &BoundaryInternTable,
        id: SessionAstId,
    ) -> Option<CanonicalAstId> {
        interns.resolve_canonical(id)
    }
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
    fn fact_rows_keep_nullary_truth_distinct_from_empty_relations() {
        let empty = FactRows::from_flat(0, vec![]).unwrap();
        let truth = FactRows::from_flat(1, vec![]).unwrap();
        assert_ne!(empty, truth);
        assert!(empty.is_empty());
        assert_eq!(truth.iter().next(), Some(&[][..]));
        assert!(FactRows::from_flat(0, vec![SessionAgnosticValue::Int(1)]).is_none());
        assert!(FactRows::from_flat(2, vec![]).is_none());
        assert!(FactRows::from_flat(2, vec![SessionAgnosticValue::Int(1)]).is_none());
        assert!(std::mem::size_of::<FactValue>() <= 16);
    }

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
            boundary_rules: &[],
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

        let projector =
            TableDrivenFactProjector::new(&TABLES, |_| None, ProjectionConfig::default());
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
