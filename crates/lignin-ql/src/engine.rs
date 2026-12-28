//! Incremental semi-naive Datalog evaluation with signed multiplicities (Z-sets), deletion and
//! rederivation (DRed), and deterministic functor ordering.

use lignin_base::SessionAstId;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use smallvec::SmallVec;
use thiserror::Error;

use crate::fact::{FactTuple, FactValue};

pub const OVER_DELETE_FALLBACK_RATIO: f64 = 0.30;
pub const DEFAULT_MAX_TUPLES_PER_SCC: usize = 50_000;
pub const DEFAULT_MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL: usize = 50_000;

#[derive(Default)]
pub struct SemanticTypeInputs {
    pub member_types: BTreeMap<SessionAstId, (lignin_sem::TypeTerm, Vec<lignin_base::DeclId>)>,
    pub callable_params: BTreeMap<lignin_base::TypeTermId, Vec<lignin_base::DeclId>>,
    pub explicit: BTreeMap<SessionAstId, Vec<lignin_sem::TypeTerm>>,
    pub inferred: BTreeMap<SessionAstId, Vec<lignin_sem::TypeTerm>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Term {
    Var(String),
    Const(FactValue),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Atom {
    pub predicate: String,
    pub terms: Vec<Term>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NegatedAtom {
    pub predicate: String,
    pub terms: Vec<Term>,
    pub is_ne_constraint: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Comparison {
    pub op: CompareOp,
    pub lhs: Term,
    pub rhs: Term,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AggOp {
    Count,
    Min,
    Max,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AggregateSpec {
    pub op: AggOp,
    pub target_var: String,
    pub out_var: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctorCall {
    pub name: String,
    pub args: Vec<Term>,
    pub out_var: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreRule {
    pub head: Atom,
    pub positive_body: Vec<Atom>,
    pub negated_body: Vec<NegatedAtom>,
    pub comparisons: Vec<Comparison>,
    pub aggregate: Option<AggregateSpec>,
    pub functors: Vec<FunctorCall>,
}

impl CoreRule {
    pub fn new(head: Atom, positive_body: Vec<Atom>, negated_body: Vec<NegatedAtom>) -> Self {
        Self {
            head,
            positive_body,
            negated_body,
            comparisons: Vec::new(),
            aggregate: None,
            functors: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DatalogError {
    #[error("unstratifiable negative cycle involving predicate `{0}`")]
    UnstratifiableNegation(String),
    #[error("unstratifiable aggregate inside recursive SCC involving predicate `{0}`")]
    UnstratifiableAggregate(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineDiagnostic {
    TypeFlowBudgetExceeded {
        scc_predicates: Vec<String>,
        limit: usize,
    },
}

pub type ExternalFunctorFn = Arc<dyn Fn(&[FactValue]) -> Option<FactValue> + Send + Sync>;
pub type CanonicalKeyFn = Arc<dyn Fn(&FactValue) -> Vec<u8> + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct SccState {
    pub predicates: BTreeSet<String>,
    pub is_recursive: bool,
    pub was_budget_exceeded: bool,
    pub last_fallback_used: bool,
}

#[derive(Clone)]
pub struct DatalogEngine {
    rules: Vec<CoreRule>,
    /// Indexes for input facts in the extensional database (EDB).
    edb_indexes: BTreeMap<String, AstColumns>,
    /// Signed multiplicities of input tuples, grouped by predicate.
    edb_counts: BTreeMap<String, BTreeMap<FactTuple, isize>>,
    /// Derived facts in the intensional database (IDB). Nonrecursive strata store multiplicities
    /// and recursive strata track membership.
    idb_counts: BTreeMap<String, BTreeMap<FactTuple, isize>>,
    sccs: Vec<SccState>,
    pred_to_scc: BTreeMap<String, usize>,
    pub max_tuples_per_scc: usize,
    pub max_functor_new_terms_per_scc_eval: usize,
    pub diagnostics: Vec<EngineDiagnostic>,
    functors: BTreeMap<String, ExternalFunctorFn>,
    canonical_key: Option<CanonicalKeyFn>,
}

impl std::fmt::Debug for DatalogEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatalogEngine")
            .field("rules_len", &self.rules.len())
            .field("sccs", &self.sccs)
            .field("max_tuples_per_scc", &self.max_tuples_per_scc)
            .field(
                "max_functor_new_terms_per_scc_eval",
                &self.max_functor_new_terms_per_scc_eval,
            )
            .field("diagnostics", &self.diagnostics)
            .finish()
    }
}

impl Default for DatalogEngine {
    fn default() -> Self {
        Self::new()
    }
}

type Binding = BTreeMap<String, FactValue>;

struct FunctorBudgetTracker {
    seen: BTreeSet<FactValue>,
    limit: usize,
    exceeded: bool,
}

impl FunctorBudgetTracker {
    fn new(limit: usize) -> Self {
        Self {
            seen: BTreeSet::new(),
            limit,
            exceeded: false,
        }
    }

    fn record(&mut self, val: &FactValue) -> bool {
        if self.seen.contains(val) {
            return true;
        }
        if self.seen.len() >= self.limit {
            self.exceeded = true;
            return false;
        }
        self.seen.insert(val.clone());
        true
    }
}

/// An index on a non-leading AST column maps the bound ID to possible
/// first-column IDs. Counts distinguish repeated pairs in wider relations.
type AstIndex = BTreeMap<(SessionAstId, SessionAstId), usize>;

#[derive(Clone, Default)]
struct AstColumns(Vec<OnceLock<Option<AstIndex>>>);

impl AstColumns {
    fn adjust(&mut self, tuple: &FactTuple, add: bool) {
        for (col, cell) in self.0.iter_mut().enumerate().skip(1) {
            let Some(state) = cell.get_mut() else {
                continue;
            };
            let Some(index) = state else { continue };
            let Some(FactValue::Ast(key)) = tuple.0.get(col) else {
                continue;
            };
            let Some(FactValue::Ast(head)) = tuple.0.first() else {
                *state = None;
                continue;
            };
            let pair = (*key, *head);
            if add {
                *index.entry(pair).or_default() += 1;
            } else if let Some(n) = index.get_mut(&pair) {
                *n -= 1;
                if *n == 0 {
                    index.remove(&pair);
                }
            }
        }
    }
}

/// A rule can read an EDB or IDB count map directly. A union is materialized
/// only for predicates that have both extensional and derived rows.
enum RelationView<'a> {
    Counts(&'a BTreeMap<FactTuple, isize>, Option<&'a AstColumns>),
    Previous {
        indexes: Option<&'a AstColumns>,
        current: &'a BTreeMap<FactTuple, isize>,
        inserted: Option<&'a BTreeSet<FactTuple>>,
        deleted: Option<&'a BTreeSet<FactTuple>>,
    },
    Set(&'a BTreeSet<FactTuple>),
    Owned(BTreeSet<FactTuple>),
}

/// Merge retained and retracted rows in canonical order without copying the
/// whole relation on each edit. The two inputs are sorted and disjoint.
fn previous_rows<'a>(
    live: impl Iterator<Item = (&'a FactTuple, &'a isize)> + 'a,
    inserted: Option<&'a BTreeSet<FactTuple>>,
    deleted: impl Iterator<Item = &'a FactTuple> + 'a,
) -> Box<dyn Iterator<Item = &'a FactTuple> + 'a> {
    let mut retained = live
        .filter_map(move |(t, &n)| (n > 0 && !inserted.is_some_and(|s| s.contains(t))).then_some(t))
        .peekable();
    let mut deleted = deleted.peekable();
    Box::new(std::iter::from_fn(move || {
        match (retained.peek(), deleted.peek()) {
            (Some(t), Some(d)) if d < t => deleted.next(),
            (Some(_), _) => retained.next(),
            _ => deleted.next(),
        }
    }))
}

impl RelationView<'_> {
    fn ast_index(&self, col: usize) -> Option<(&AstIndex, Option<&BTreeSet<FactTuple>>)> {
        let (current, indexes, deleted) = match self {
            Self::Counts(current, Some(indexes)) => (*current, *indexes, None),
            Self::Previous {
                current,
                indexes: Some(indexes),
                deleted,
                ..
            } => (*current, *indexes, *deleted),
            _ => return None,
        };
        if deleted.is_some_and(|rows| {
            rows.iter()
                .any(|t| !matches!(t.0.first(), Some(FactValue::Ast(_))))
        }) {
            return None;
        }
        let index = indexes
            .0
            .get(col)?
            .get_or_init(|| {
                let mut rows = AstIndex::new();
                for tuple in current.keys() {
                    let Some(FactValue::Ast(key)) = tuple.0.get(col) else {
                        continue;
                    };
                    let Some(FactValue::Ast(head)) = tuple.0.first() else {
                        return None;
                    };
                    *rows.entry((*key, *head)).or_default() += 1;
                }
                Some(rows)
            })
            .as_ref()?;
        Some((index, deleted))
    }

    fn len(&self) -> usize {
        match self {
            Self::Counts(map, _) => map.len(),
            Self::Previous {
                indexes: _,
                current,
                inserted,
                deleted,
            } => {
                current.len() + deleted.map_or(0, BTreeSet::len) - inserted.map_or(0, BTreeSet::len)
            }
            Self::Set(set) => set.len(),
            Self::Owned(set) => set.len(),
        }
    }

    fn contains(&self, key: &FactTuple) -> bool {
        match self {
            Self::Previous {
                indexes: _,
                current,
                inserted,
                deleted,
            } => {
                deleted.is_some_and(|d| d.contains(key))
                    || !inserted.is_some_and(|s| s.contains(key)) && current.contains_key(key)
            }
            Self::Counts(map, _) => map.get(key).is_some_and(|&n| n > 0),
            Self::Set(set) => set.contains(key),
            Self::Owned(set) => set.contains(key),
        }
    }

    fn rows(&self) -> Box<dyn Iterator<Item = &FactTuple> + '_> {
        match self {
            Self::Previous {
                indexes: _,
                current,
                inserted,
                deleted,
            } => previous_rows(
                current.iter(),
                *inserted,
                deleted.iter().flat_map(|d| d.iter()),
            ),
            Self::Counts(map, _) => Box::new(map.iter().filter_map(|(t, &n)| (n > 0).then_some(t))),
            Self::Set(set) => Box::new(set.iter()),
            Self::Owned(set) => Box::new(set.iter()),
        }
    }

    fn from_key(&self, key: &FactTuple) -> Box<dyn Iterator<Item = &FactTuple> + '_> {
        match self {
            Self::Previous {
                indexes: _,
                current,
                inserted,
                deleted,
            } => previous_rows(
                current.range(key..),
                *inserted,
                deleted.map(|d| d.range(key..)).into_iter().flatten(),
            ),
            Self::Counts(map, _) => {
                Box::new(map.range(key..).filter_map(|(t, &n)| (n > 0).then_some(t)))
            }
            Self::Set(set) => Box::new(set.range(key..)),
            Self::Owned(set) => Box::new(set.range(key..)),
        }
    }
}

/// Keep the delta small by following shared variables, even when the changed
/// atom occurs last in a rule. Source positions still select old/new relations.
fn join_body<'a>(
    rule: &CoreRule,
    delta: Option<(usize, &BTreeSet<FactTuple>)>,
    provider: impl Fn(usize, &str) -> RelationView<'a>,
) -> Vec<Binding> {
    let mut bindings = vec![Binding::new()];
    let mut remaining: SmallVec<[usize; 8]> = (0..rule.positive_body.len()).collect();
    if let Some((pos, rows)) = delta {
        remaining.remove(pos);
        bindings = join_atom_indexed(
            &rule.positive_body[pos],
            &RelationView::Set(rows),
            &bindings,
        );
    }
    while !remaining.is_empty() && !bindings.is_empty() {
        let choice = remaining
            .iter()
            .enumerate()
            .max_by_key(|&(i, &pos)| {
                let terms = &rule.positive_body[pos].terms;
                let shared = terms
                    .iter()
                    .filter(|term| {
                        matches!(term,
                Term::Var(v) if v != "_" && bindings[0].contains_key(v))
                    })
                    .count();
                let constants = terms
                    .iter()
                    .filter(|term| matches!(term, Term::Const(_)))
                    .count();
                (shared, constants, std::cmp::Reverse(i))
            })
            .unwrap()
            .0;
        let pos = remaining.remove(choice);
        let atom = &rule.positive_body[pos];
        let rows = provider(pos, &atom.predicate);
        bindings = join_atom_indexed(atom, &rows, &bindings);
    }
    bindings
}

/// Builds a join index on demand from the columns with known values.
fn join_atom_indexed(atom: &Atom, rel: &RelationView<'_>, bindings: &[Binding]) -> Vec<Binding> {
    if bindings.is_empty() || rel.len() == 0 {
        return Vec::new();
    }
    let arity = atom.terms.len();
    // A key column must be constant or bound in every incoming row.
    let mut key_cols: SmallVec<[usize; 4]> = SmallVec::new();
    for (col, term) in atom.terms.iter().enumerate() {
        match term {
            Term::Const(_) => key_cols.push(col),
            Term::Var(v) if v != "_" && bindings[0].contains_key(v) => key_cols.push(col),
            _ => {}
        }
    }

    let mut out = Vec::new();
    if let Some(&col) = key_cols.first()
        && col != 0
        && rel.len() >= 64
        && bindings.len() <= rel.len()
        && bindings
            .iter()
            .all(|b| matches!(eval_term(&atom.terms[col], b), Some(FactValue::Ast(_))))
        && let Some((index, deleted)) = rel.ast_index(col)
    {
        for b in bindings {
            let Some(FactValue::Ast(key)) = eval_term(&atom.terms[col], b) else {
                continue;
            };
            let mut heads: SmallVec<[SessionAstId; 4]> = index
                .range((key, SessionAstId(0))..=(key, SessionAstId(u64::MAX)))
                .map(|(&(_, head), _)| head)
                .collect();
            if let Some(rows) = deleted {
                for t in rows {
                    if t.0.get(col) == Some(&FactValue::Ast(key))
                        && let Some(FactValue::Ast(id)) = t.0.first()
                    {
                        heads.push(*id);
                    }
                }
                heads.sort_unstable();
                heads.dedup();
            }
            for head in heads {
                let prefix = FactTuple(smallvec::smallvec![FactValue::Ast(head)]);
                for tuple in rel
                    .from_key(&prefix)
                    .take_while(|t| t.0.starts_with(&prefix.0))
                {
                    if tuple.0.len() == arity
                        && let Some(nb) = unify_tuple(atom, tuple, b)
                    {
                        out.push(nb);
                    }
                }
            }
        }
    } else if key_cols.first() == Some(&0) && bindings.len() <= rel.len() {
        // A leading key is already indexed by the relation's lexicographic order.
        for b in bindings {
            let key = FactTuple(
                key_cols
                    .iter()
                    .copied()
                    .zip(0..)
                    .take_while(|(c, i)| c == i)
                    .filter_map(|(col, _)| eval_term(&atom.terms[col], b))
                    .collect(),
            );
            for tuple in rel.from_key(&key).take_while(|t| t.0.starts_with(&key.0)) {
                if tuple.0.len() == arity
                    && let Some(nb) = unify_tuple(atom, tuple, b)
                {
                    out.push(nb);
                }
            }
        }
    } else if !key_cols.is_empty() && rel.len() >= 8 {
        let mut index: BTreeMap<SmallVec<[FactValue; 4]>, Vec<&FactTuple>> = BTreeMap::new();
        for tuple in rel.rows() {
            if tuple.0.len() != arity {
                continue;
            }
            let mut key = SmallVec::with_capacity(key_cols.len());
            for &c in &key_cols {
                key.push(tuple.0[c].clone());
            }
            index.entry(key).or_default().push(tuple);
        }
        for b in bindings {
            let mut key = SmallVec::with_capacity(key_cols.len());
            let mut ok = true;
            for &c in &key_cols {
                match eval_term(&atom.terms[c], b) {
                    Some(v) => key.push(v),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            if let Some(matches) = index.get(&key) {
                for tuple in matches {
                    if let Some(nb) = unify_tuple(atom, tuple, b) {
                        out.push(nb);
                    }
                }
            }
        }
    } else {
        for b in bindings {
            for tuple in rel.rows() {
                if tuple.0.len() != arity {
                    continue;
                }
                if let Some(nb) = unify_tuple(atom, tuple, b) {
                    out.push(nb);
                }
            }
        }
    }
    out
}

fn unify_tuple(atom: &Atom, tuple: &FactTuple, base: &Binding) -> Option<Binding> {
    let mut nb = base.clone();
    for (term, val) in atom.terms.iter().zip(tuple.0.iter()) {
        match term {
            Term::Var(v) => {
                if v == "_" {
                    continue;
                }
                if let Some(prev) = nb.get(v) {
                    if prev != val {
                        return None;
                    }
                } else {
                    nb.insert(v.clone(), val.clone());
                }
            }
            Term::Const(c) => {
                if c != val {
                    return None;
                }
            }
        }
    }
    Some(nb)
}

fn eval_term(term: &Term, bindings: &Binding) -> Option<FactValue> {
    match term {
        Term::Var(v) => bindings.get(v).cloned(),
        Term::Const(c) => Some(c.clone()),
    }
}

fn eval_comparison(cmp: &Comparison, b: &Binding) -> bool {
    let (Some(lv), Some(rv)) = (eval_term(&cmp.lhs, b), eval_term(&cmp.rhs, b)) else {
        return false;
    };
    match cmp.op {
        CompareOp::Eq => lv == rv,
        CompareOp::Ne => lv != rv,
        CompareOp::Lt => lv < rv,
        CompareOp::Le => lv <= rv,
        CompareOp::Gt => lv > rv,
        CompareOp::Ge => lv >= rv,
    }
}

fn default_canonical_bytes(val: &FactValue, out: &mut Vec<u8>) {
    match val {
        FactValue::Ast(id) => {
            out.push(0);
            out.extend_from_slice(&id.0.to_be_bytes());
        }
        FactValue::Sym(s) => {
            out.push(1);
            out.extend_from_slice(&s.0.to_be_bytes());
        }
        FactValue::Type(t) => {
            out.push(2);
            out.extend_from_slice(&t.0.to_be_bytes());
        }
        FactValue::Int(i) => {
            out.push(3);
            out.extend_from_slice(&i.to_be_bytes());
        }
        FactValue::Str(s) => {
            out.push(4);
            let bytes = s.as_bytes();
            out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
            out.extend_from_slice(bytes);
        }
    }
}

impl DatalogEngine {
    pub fn new() -> Self {
        Self {
            rules: Vec::new(),
            edb_counts: BTreeMap::new(),
            edb_indexes: BTreeMap::new(),
            idb_counts: BTreeMap::new(),
            sccs: Vec::new(),
            pred_to_scc: BTreeMap::new(),
            max_tuples_per_scc: DEFAULT_MAX_TUPLES_PER_SCC,
            max_functor_new_terms_per_scc_eval: DEFAULT_MAX_FUNCTOR_NEW_TERMS_PER_SCC_EVAL,
            diagnostics: Vec::new(),
            functors: BTreeMap::new(),
            canonical_key: None,
        }
    }

    pub fn add_rule(&mut self, rule: CoreRule) {
        self.rules.push(rule);
        self.sccs.clear();
        self.pred_to_scc.clear();
    }

    pub fn register_functor(&mut self, name: impl Into<String>, f: ExternalFunctorFn) {
        self.functors.insert(name.into(), f);
    }

    pub fn set_canonical_key_fn(&mut self, f: CanonicalKeyFn) {
        self.canonical_key = Some(f);
    }

    /// Registers `subst_member_type` and `subst_call_return_type` with a canonical sort key based
    /// on `TypeTermDigest128` so evaluations use a reproducible order.
    pub fn register_sem_type_functors(
        &mut self,
        type_interner: Arc<lignin_sem::TypeInterner>,
        inputs: SemanticTypeInputs,
    ) {
        let ti_key = Arc::clone(&type_interner);
        self.set_canonical_key_fn(Arc::new(move |val: &FactValue| {
            let mut buf = Vec::with_capacity(20);
            match val {
                FactValue::Type(tid) => {
                    buf.push(2);
                    if let Some(d) = ti_key.digest(*tid) {
                        buf.extend_from_slice(&d.0);
                    } else {
                        buf.extend_from_slice(&tid.0.to_be_bytes());
                    }
                }
                other => default_canonical_bytes(other, &mut buf),
            }
            buf
        }));

        let ti_mem = Arc::clone(&type_interner);
        let mem_map = inputs.member_types;
        self.register_functor(
            "subst_member_type",
            Arc::new(move |args: &[FactValue]| {
                let (FactValue::Ast(decl), FactValue::Type(recv_tid)) =
                    (args.first()?, args.get(1)?)
                else {
                    return None;
                };
                let (mty, tparams) = mem_map.get(decl)?;
                let recv_ty = ti_mem.term(*recv_tid)?;
                let mut budget = lignin_sem::FunctorBudget::default();
                let res = lignin_sem::subst_member_type(mty, tparams, &recv_ty, &mut budget);
                Some(FactValue::Type(ti_mem.intern(res)))
            }),
        );

        let ti_call = Arc::clone(&type_interner);
        self.register_functor(
            "subst_call_return_type",
            Arc::new(move |args: &[FactValue]| {
                let (FactValue::Type(callee_tid), FactValue::Type(recv_tid)) =
                    (args.first()?, args.get(1)?)
                else {
                    return None;
                };
                let callee_ty = ti_call.term(*callee_tid)?;
                let recv_ty = ti_call.term(*recv_tid)?;
                let FactValue::Ast(call) = args.get(2)? else {
                    return None;
                };
                let tparams = inputs
                    .callable_params
                    .get(callee_tid)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut budget = lignin_sem::FunctorBudget::default();
                let res = lignin_sem::subst_call_return_type(
                    &callee_ty,
                    tparams,
                    Some(&recv_ty),
                    inputs.explicit.get(call).map_or(&[], Vec::as_slice),
                    inputs.inferred.get(call).map_or(&[], Vec::as_slice),
                    &mut budget,
                );
                Some(FactValue::Type(ti_call.intern(res)))
            }),
        );
    }

    /// Drop all session-local handles while retaining rules and configured budgets.
    pub fn reset_facts(&mut self) {
        self.edb_counts.clear();
        self.edb_indexes.clear();
        self.idb_counts.clear();
        self.sccs.clear();
        self.pred_to_scc.clear();
        self.diagnostics.clear();
    }

    pub fn insert_edb(&mut self, pred: &str, tuple: FactTuple) {
        let counts = if let Some(tbl) = self.edb_counts.get_mut(pred) {
            tbl
        } else {
            self.edb_counts.entry(pred.to_owned()).or_default()
        };
        match counts.entry(tuple) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                if let Some(columns) = self.edb_indexes.get_mut(pred) {
                    columns.adjust(slot.key(), true);
                }
                slot.insert(1);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => *slot.get_mut() += 1,
        }
    }

    pub fn remove_edb(&mut self, pred: &str, tuple: &FactTuple) {
        if let Some(tbl) = self.edb_counts.get_mut(pred)
            && let Some(cnt) = tbl.get_mut(tuple)
        {
            *cnt -= 1;
            if *cnt <= 0 {
                tbl.remove(tuple);
                if let Some(columns) = self.edb_indexes.get_mut(pred) {
                    columns.adjust(tuple, false);
                }
            }
        }
    }

    fn view(&self, pred: &str) -> RelationView<'_> {
        match (self.edb_counts.get(pred), self.idb_counts.get(pred)) {
            (Some(m), None) => RelationView::Counts(m, self.edb_indexes.get(pred)),
            (None, Some(m)) => RelationView::Counts(m, None),
            (None, None) => RelationView::Owned(BTreeSet::new()),
            (Some(_), Some(_)) => RelationView::Owned(self.relation(pred)),
        }
    }

    fn previous_view<'a>(
        &'a self,
        pred: &str,
        added: &'a BTreeMap<String, BTreeSet<FactTuple>>,
        removed: &'a BTreeMap<String, BTreeSet<FactTuple>>,
    ) -> RelationView<'a> {
        let inserted = added.get(pred).filter(|r| !r.is_empty());
        let deleted = removed.get(pred).filter(|r| !r.is_empty());
        if inserted.is_none() && deleted.is_none() {
            return self.view(pred);
        }
        match self.view(pred) {
            RelationView::Counts(current, indexes) => RelationView::Previous {
                indexes,
                current,
                inserted,
                deleted,
            },
            _ => {
                let mut old = self.relation(pred);
                if let Some(rows) = inserted {
                    old.retain(|t| !rows.contains(t));
                }
                if let Some(rows) = deleted {
                    old.extend(rows.iter().cloned());
                }
                RelationView::Owned(old)
            }
        }
    }

    pub fn relation_len(&self, pred: &str) -> usize {
        self.view(pred).len()
    }

    pub fn relation(&self, pred: &str) -> BTreeSet<FactTuple> {
        let mut out = BTreeSet::new();
        if let Some(tbl) = self.edb_counts.get(pred) {
            for (t, &c) in tbl {
                if c > 0 {
                    out.insert(t.clone());
                }
            }
        }
        if let Some(tbl) = self.idb_counts.get(pred) {
            for (t, &c) in tbl {
                if c > 0 {
                    out.insert(t.clone());
                }
            }
        }
        out
    }

    pub fn scc_state(&self, pred: &str) -> Option<&SccState> {
        let &idx = self.pred_to_scc.get(pred)?;
        self.sccs.get(idx)
    }

    /// Stratifies rules with Tarjan's algorithm and checks negation and aggregation constraints.
    pub fn stratify(&mut self) -> Result<(), DatalogError> {
        let mut all_preds = BTreeSet::new();
        let mut adj: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut neg_edges: BTreeSet<(String, String)> = BTreeSet::new();
        let mut agg_preds: BTreeSet<String> = BTreeSet::new();

        for r in &self.rules {
            all_preds.insert(r.head.predicate.clone());
            adj.entry(r.head.predicate.clone()).or_default();
            if r.aggregate.is_some() {
                agg_preds.insert(r.head.predicate.clone());
            }
            for p in &r.positive_body {
                all_preds.insert(p.predicate.clone());
                adj.entry(r.head.predicate.clone())
                    .or_default()
                    .insert(p.predicate.clone());
            }
            for n in &r.negated_body {
                if !n.is_ne_constraint {
                    all_preds.insert(n.predicate.clone());
                    adj.entry(r.head.predicate.clone())
                        .or_default()
                        .insert(n.predicate.clone());
                    neg_edges.insert((r.head.predicate.clone(), n.predicate.clone()));
                }
            }
        }

        let preds_vec: Vec<String> = all_preds.into_iter().collect();
        let mut index = 0usize;
        let mut indices: BTreeMap<String, usize> = BTreeMap::new();
        let mut lowlink: BTreeMap<String, usize> = BTreeMap::new();
        let mut stack: Vec<String> = Vec::new();
        let mut on_stack: BTreeSet<String> = BTreeSet::new();
        let mut raw_sccs: Vec<BTreeSet<String>> = Vec::new();

        #[allow(clippy::too_many_arguments)]
        fn strongconnect(
            v: &str,
            adj: &BTreeMap<String, BTreeSet<String>>,
            index: &mut usize,
            indices: &mut BTreeMap<String, usize>,
            lowlink: &mut BTreeMap<String, usize>,
            stack: &mut Vec<String>,
            on_stack: &mut BTreeSet<String>,
            raw_sccs: &mut Vec<BTreeSet<String>>,
        ) {
            indices.insert(v.to_string(), *index);
            lowlink.insert(v.to_string(), *index);
            *index += 1;
            stack.push(v.to_string());
            on_stack.insert(v.to_string());

            if let Some(deps) = adj.get(v) {
                for w in deps {
                    if !indices.contains_key(w) {
                        strongconnect(w, adj, index, indices, lowlink, stack, on_stack, raw_sccs);
                        let lw = lowlink[w];
                        let lv = lowlink[v];
                        lowlink.insert(v.to_string(), lv.min(lw));
                    } else if on_stack.contains(w) {
                        let iw = indices[w];
                        let lv = lowlink[v];
                        lowlink.insert(v.to_string(), lv.min(iw));
                    }
                }
            }

            if lowlink[v] == indices[v] {
                let mut scc = BTreeSet::new();
                while let Some(w) = stack.pop() {
                    on_stack.remove(&w);
                    let done = w == v;
                    scc.insert(w);
                    if done {
                        break;
                    }
                }
                raw_sccs.push(scc);
            }
        }

        for p in &preds_vec {
            if !indices.contains_key(p) {
                strongconnect(
                    p,
                    &adj,
                    &mut index,
                    &mut indices,
                    &mut lowlink,
                    &mut stack,
                    &mut on_stack,
                    &mut raw_sccs,
                );
            }
        }

        // Look for negated dependencies within a strongly connected component (SCC).
        for scc in &raw_sccs {
            for (head, dep) in &neg_edges {
                if scc.contains(head) && scc.contains(dep) {
                    return Err(DatalogError::UnstratifiableNegation(head.clone()));
                }
            }
        }

        let mut new_sccs = Vec::with_capacity(raw_sccs.len());
        let mut pred_to_scc = BTreeMap::new();
        for (i, preds) in raw_sccs.into_iter().enumerate() {
            let self_loop = preds
                .iter()
                .any(|p| adj.get(p).is_some_and(|deps| deps.contains(p)));
            let is_recursive = preds.len() > 1 || self_loop;
            if is_recursive {
                for p in &preds {
                    if agg_preds.contains(p) {
                        return Err(DatalogError::UnstratifiableAggregate(p.clone()));
                    }
                }
            }
            for p in &preds {
                pred_to_scc.insert(p.clone(), i);
            }
            new_sccs.push(SccState {
                predicates: preds,
                is_recursive,
                was_budget_exceeded: false,
                last_fallback_used: false,
            });
        }
        self.sccs = new_sccs;
        self.pred_to_scc = pred_to_scc;
        Ok(())
    }

    /// Evaluates all strata to a fixed point using semi-naive iteration.
    fn prepare_indexes(&mut self) {
        for (name, table) in &self.edb_counts {
            if let Some((tuple, _)) = table.first_key_value()
                && !self.edb_indexes.contains_key(name)
            {
                self.edb_indexes.insert(
                    name.clone(),
                    AstColumns(vec![OnceLock::new(); tuple.0.len()]),
                );
            }
        }
    }

    pub fn evaluate_all(&mut self) -> Result<(), DatalogError> {
        self.prepare_indexes();
        if self.sccs.is_empty() {
            self.stratify()?;
        }
        self.idb_counts.clear();
        self.diagnostics.clear();
        for idx in 0..self.sccs.len() {
            self.eval_scc_clean(idx);
        }
        Ok(())
    }

    /// Applies EDB changes using Z-set deltas for nonrecursive strata and DRed for recursive
    /// strata. Exceeding the budget or overdeleting at least 30% of a component's tuples
    /// triggers a full recomputation of that component.
    pub fn apply_delta(
        &mut self,
        added: &[(String, FactTuple)],
        removed: &[(String, FactTuple)],
    ) -> Result<(), DatalogError> {
        if self.sccs.is_empty() {
            self.stratify()?;
        }

        // Only reference count transitions between zero and one change EDB membership.
        let mut pred_added: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();
        let mut pred_removed: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();

        for (p, t) in added {
            let entry = self
                .edb_counts
                .entry(p.clone())
                .or_default()
                .entry(t.clone())
                .or_insert(0);
            let prev = *entry;
            *entry += 1;
            if prev == 0 && *entry > 0 {
                if let Some(indexes) = self.edb_indexes.get_mut(p) {
                    indexes.adjust(t, true);
                }
                pred_added.entry(p.clone()).or_default().insert(t.clone());
            }
        }
        for (p, t) in removed {
            if let Some(tbl) = self.edb_counts.get_mut(p)
                && let Some(cnt) = tbl.get_mut(t)
            {
                let prev = *cnt;
                *cnt -= 1;
                if *cnt <= 0 {
                    tbl.remove(t);
                    if let Some(indexes) = self.edb_indexes.get_mut(p) {
                        indexes.adjust(t, false);
                    }
                    if prev > 0 {
                        if !pred_added.get_mut(p).is_some_and(|s| s.remove(t)) {
                            pred_removed.entry(p.clone()).or_default().insert(t.clone());
                        }
                    }
                }
            }
        }

        self.prepare_indexes();
        for idx in 0..self.sccs.len() {
            let scc_preds = self.sccs[idx].predicates.clone();
            let scc_rules: Vec<CoreRule> = self
                .rules
                .iter()
                .filter(|r| scc_preds.contains(&r.head.predicate))
                .cloned()
                .collect();
            if scc_rules.is_empty() {
                continue;
            }

            // Skip strata whose dependencies have not changed.
            let mut dep_changed = false;
            let mut neg_changed = false;
            let mut has_agg = false;
            for r in &scc_rules {
                if r.aggregate.is_some() {
                    has_agg = true;
                }
                for a in &r.positive_body {
                    if pred_added.get(&a.predicate).is_some_and(|s| !s.is_empty())
                        || pred_removed
                            .get(&a.predicate)
                            .is_some_and(|s| !s.is_empty())
                    {
                        dep_changed = true;
                    }
                }
                for n in &r.negated_body {
                    if !n.is_ne_constraint
                        && (pred_added.get(&n.predicate).is_some_and(|s| !s.is_empty())
                            || pred_removed
                                .get(&n.predicate)
                                .is_some_and(|s| !s.is_empty()))
                    {
                        dep_changed = true;
                        neg_changed = true;
                    }
                }
            }
            if !dep_changed {
                self.sccs[idx].last_fallback_used = false;
                continue;
            }

            if !self.sccs[idx].is_recursive {
                self.sccs[idx].last_fallback_used = false;
                if has_agg || neg_changed {
                    let before = self.snapshot_idb(&scc_preds);
                    self.eval_scc_clean(idx);
                    let after = self.snapshot_idb(&scc_preds);
                    for p in &scc_preds {
                        record_diff(
                            p,
                            before.get(p),
                            after.get(p),
                            &mut pred_added,
                            &mut pred_removed,
                        );
                    }
                } else {
                    self.update_nonrec_zset(&scc_rules, &mut pred_added, &mut pred_removed);
                }
                continue;
            }

            let scc_total: usize = scc_preds
                .iter()
                .filter_map(|p| self.idb_counts.get(p))
                .map(BTreeMap::len)
                .sum();
            // Recompute recursive SCCs that exceeded their budget on the previous run.
            if self.sccs[idx].was_budget_exceeded {
                let old_scc_tuples = self.snapshot_idb(&scc_preds);
                self.sccs[idx].last_fallback_used = true;
                self.eval_scc_clean(idx);
                let new_scc_tuples = self.snapshot_idb(&scc_preds);
                for p in &scc_preds {
                    record_diff(
                        p,
                        old_scc_tuples.get(p),
                        new_scc_tuples.get(p),
                        &mut pred_added,
                        &mut pred_removed,
                    );
                }
                continue;
            }

            // DRed removes potentially invalid tuples and rederives those still supported.
            let mut budget = FunctorBudgetTracker::new(self.max_functor_new_terms_per_scc_eval);
            let mut aborted_to_clean = false;

            // Phase 1: Over-delete
            let mut over_deleted: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();
            let mut del_frontier: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();

            // 1a. Seed over-delete from removed lower-stratum/EDB predicates using old snapshots
            for r in &scc_rules {
                for (pos, atom) in r.positive_body.iter().enumerate() {
                    if let Some(rem) = pred_removed.get(&atom.predicate)
                        && !rem.is_empty()
                    {
                        let derived = self.eval_rule_with_overrides(
                            r,
                            pos,
                            rem,
                            &|p| self.previous_view(p, &pred_added, &pred_removed),
                            &mut budget,
                        );
                        for t in derived {
                            if self
                                .idb_counts
                                .get(&r.head.predicate)
                                .is_some_and(|s| s.contains_key(&t))
                                && over_deleted
                                    .entry(r.head.predicate.clone())
                                    .or_default()
                                    .insert(t.clone())
                            {
                                del_frontier
                                    .entry(r.head.predicate.clone())
                                    .or_default()
                                    .insert(t);
                            }
                        }
                    }
                }
                // An insertion into a negated predicate can invalidate existing results. Seed the
                // deletion set for these dependencies too.
                for neg in &r.negated_body {
                    if neg.is_ne_constraint {
                        continue;
                    }
                    if let Some(added_neg) = pred_added.get(&neg.predicate)
                        && !added_neg.is_empty()
                    {
                        let mut flipped = r.clone();
                        flipped.negated_body.retain(|n| n != neg);
                        let pos = flipped.positive_body.len();
                        flipped.positive_body.push(Atom {
                            predicate: neg.predicate.clone(),
                            terms: neg.terms.clone(),
                        });
                        let derived = self.eval_rule_with_overrides(
                            &flipped,
                            pos,
                            added_neg,
                            &|p| self.previous_view(p, &pred_added, &pred_removed),
                            &mut budget,
                        );
                        for t in derived {
                            if self
                                .idb_counts
                                .get(&r.head.predicate)
                                .is_some_and(|s| s.contains_key(&t))
                                && over_deleted
                                    .entry(r.head.predicate.clone())
                                    .or_default()
                                    .insert(t.clone())
                            {
                                del_frontier
                                    .entry(r.head.predicate.clone())
                                    .or_default()
                                    .insert(t);
                            }
                        }
                    }
                }
            }

            // 1b. Propagate over-delete wave through recursive rules
            while !del_frontier.is_empty() {
                let over_del_count: usize = over_deleted.values().map(|s| s.len()).sum();
                if scc_total > 0
                    && (over_del_count as f64) / (scc_total as f64) >= OVER_DELETE_FALLBACK_RATIO
                {
                    aborted_to_clean = true;
                    break;
                }
                let mut next_frontier: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();
                for r in &scc_rules {
                    for (pos, atom) in r.positive_body.iter().enumerate() {
                        if let Some(front) = del_frontier.get(&atom.predicate)
                            && !front.is_empty()
                        {
                            let derived = self.eval_rule_with_overrides(
                                r,
                                pos,
                                front,
                                &|p| self.previous_view(p, &pred_added, &pred_removed),
                                &mut budget,
                            );
                            for t in derived {
                                if self
                                    .idb_counts
                                    .get(&r.head.predicate)
                                    .is_some_and(|s| s.contains_key(&t))
                                    && over_deleted
                                        .entry(r.head.predicate.clone())
                                        .or_default()
                                        .insert(t.clone())
                                {
                                    next_frontier
                                        .entry(r.head.predicate.clone())
                                        .or_default()
                                        .insert(t);
                                }
                            }
                        }
                    }
                }
                del_frontier = next_frontier;
            }

            let over_del_count: usize = over_deleted.values().map(|s| s.len()).sum();
            if aborted_to_clean
                || (scc_total > 0
                    && (over_del_count as f64) / (scc_total as f64) >= OVER_DELETE_FALLBACK_RATIO)
            {
                let old_scc_tuples = self.snapshot_idb(&scc_preds);
                self.sccs[idx].last_fallback_used = true;
                self.eval_scc_clean(idx);
                let new_scc_tuples = self.snapshot_idb(&scc_preds);
                for p in &scc_preds {
                    record_diff(
                        p,
                        old_scc_tuples.get(p),
                        new_scc_tuples.get(p),
                        &mut pred_added,
                        &mut pred_removed,
                    );
                }
                continue;
            }

            // Phase 2: Delete over-deleted tuples from idb_counts
            for (p, set) in &over_deleted {
                if let Some(tbl) = self.idb_counts.get_mut(p) {
                    for t in set {
                        tbl.remove(t);
                    }
                }
            }

            // Bind the head to the over-deleted rows when looking for alternate
            // proofs. New derivations must consume a positive insertion or a
            // deletion in a lower stratum that released a negated condition.
            let mut candidates = BTreeMap::<String, BTreeSet<FactTuple>>::new();
            for rule in &scc_rules {
                let head = &rule.head.predicate;
                let rows = candidates.entry(head.clone()).or_default();
                if rule.negated_body.iter().any(|n| {
                    !n.is_ne_constraint
                        && pred_removed
                            .get(&n.predicate)
                            .is_some_and(|s| !s.is_empty())
                }) {
                    rows.extend(self.eval_rule_with_provider(rule, &|p| self.view(p), &mut budget));
                    continue;
                }
                if let Some(deleted) = over_deleted.get(head).filter(|s| !s.is_empty()) {
                    let mut probe = rule.clone();
                    let pos = probe.positive_body.len();
                    probe.positive_body.push(rule.head.clone());
                    let proven = self.eval_rule_with_overrides(
                        &probe,
                        pos,
                        deleted,
                        &|p| self.view(p),
                        &mut budget,
                    );
                    rows.extend(proven.into_iter().filter(|t| deleted.contains(t)));
                }
                for (pos, atom) in rule.positive_body.iter().enumerate() {
                    if let Some(added) = pred_added.get(&atom.predicate).filter(|s| !s.is_empty()) {
                        rows.extend(self.eval_rule_with_overrides(
                            rule,
                            pos,
                            added,
                            &|p| self.view(p),
                            &mut budget,
                        ));
                    }
                }
            }

            // Publish each frontier atomically. Keep a separate net delta for
            // higher strata so rederived rows never leak out as insertions.
            let mut total_count = scc_total - over_del_count;
            let mut inserted = BTreeMap::<String, BTreeSet<FactTuple>>::new();
            loop {
                for (head, rows) in &mut candidates {
                    let counts = self.idb_counts.entry(head.clone()).or_default();
                    rows.retain(|t| {
                        if counts.contains_key(t) {
                            return false;
                        }
                        if total_count >= self.max_tuples_per_scc {
                            self.sccs[idx].was_budget_exceeded = true;
                            return false;
                        }
                        counts.insert(t.clone(), 1);
                        total_count += 1;
                        if !over_deleted.get_mut(head).is_some_and(|s| s.remove(t)) {
                            inserted.entry(head.clone()).or_default().insert(t.clone());
                        }
                        true
                    });
                }
                if candidates.values().all(BTreeSet::is_empty) || self.sccs[idx].was_budget_exceeded
                {
                    break;
                }
                let delta = std::mem::take(&mut candidates);
                for rule in &scc_rules {
                    for (pos, atom) in rule.positive_body.iter().enumerate() {
                        if let Some(new_rows) = delta.get(&atom.predicate).filter(|s| !s.is_empty())
                        {
                            let derived = self.eval_rule_with_overrides(
                                rule,
                                pos,
                                new_rows,
                                &|p| self.view(p),
                                &mut budget,
                            );
                            candidates
                                .entry(rule.head.predicate.clone())
                                .or_default()
                                .extend(derived);
                        }
                    }
                }
            }

            if budget.exceeded {
                self.sccs[idx].was_budget_exceeded = true;
                self.diagnostics
                    .push(EngineDiagnostic::TypeFlowBudgetExceeded {
                        scc_predicates: scc_preds.iter().cloned().collect(),
                        limit: self.max_functor_new_terms_per_scc_eval,
                    });
            }
            self.sccs[idx].last_fallback_used = false;
            for (p, rows) in over_deleted {
                pred_removed.entry(p).or_default().extend(rows);
            }
            for (p, rows) in inserted {
                pred_added.entry(p).or_default().extend(rows);
            }
        }
        Ok(())
    }

    fn snapshot_idb(&self, preds: &BTreeSet<String>) -> BTreeMap<String, BTreeSet<FactTuple>> {
        let mut out = BTreeMap::new();
        for p in preds {
            let mut set = BTreeSet::new();
            if let Some(tbl) = self.idb_counts.get(p) {
                for (t, &c) in tbl {
                    if c > 0 {
                        set.insert(t.clone());
                    }
                }
            }
            if !set.is_empty() {
                out.insert(p.clone(), set);
            }
        }
        out
    }

    /// Updates a nonrecursive join using signed Z-set deltas. For two inputs,
    /// `Δ(R ⋈ S) = ΔR ⋈ S_old + R_new ⋈ ΔS`.
    fn update_nonrec_zset(
        &mut self,
        scc_rules: &[CoreRule],
        pred_added: &mut BTreeMap<String, BTreeSet<FactTuple>>,
        pred_removed: &mut BTreeMap<String, BTreeSet<FactTuple>>,
    ) {
        // A join row introduced at one position can be cancelled by a
        // subsequent position of the same rule. Apply signed multiplicities once.
        let mut changes = BTreeMap::<(String, FactTuple), isize>::new();
        let mut budget = FunctorBudgetTracker::new(self.max_functor_new_terms_per_scc_eval);
        for r in scc_rules {
            let n = r.positive_body.len();
            if n == 0 {
                continue;
            }
            let mut rem_all: Vec<(String, Vec<FactTuple>)> = Vec::new();
            let mut add_all: Vec<(String, Vec<FactTuple>)> = Vec::new();
            {
                let get_old = |p: &str| self.previous_view(p, pred_added, pred_removed);
                let get_new = |p: &str| self.view(p);

                // Switch one body predicate at a time from the old to the new relation so
                // concurrent changes contribute exactly once.
                let mut switched: BTreeSet<usize> = BTreeSet::new();
                for i in 0..n {
                    let pred = &r.positive_body[i].predicate;
                    let has_rem = pred_removed.get(pred).is_some_and(|s| !s.is_empty());
                    let has_add = pred_added.get(pred).is_some_and(|s| !s.is_empty());
                    if !has_rem && !has_add {
                        switched.insert(i);
                        continue;
                    }
                    if has_rem {
                        let rem = &pred_removed[pred];
                        let rem_derived = self.eval_rule_with_pos_fn(
                            r,
                            i,
                            rem,
                            &|pos, p| {
                                if switched.contains(&pos) {
                                    get_new(p)
                                } else {
                                    get_old(p)
                                }
                            },
                            &mut budget,
                        );
                        rem_all.push((r.head.predicate.clone(), rem_derived));
                    }
                    if has_add {
                        let add = &pred_added[pred];
                        let add_derived = self.eval_rule_with_pos_fn(
                            r,
                            i,
                            add,
                            &|pos, p| {
                                if switched.contains(&pos) {
                                    get_new(p)
                                } else {
                                    get_old(p)
                                }
                            },
                            &mut budget,
                        );
                        add_all.push((r.head.predicate.clone(), add_derived));
                    }
                    switched.insert(i);
                }
            }
            for (sign, batches) in [(-1, rem_all), (1, add_all)] {
                for (pred, derived) in batches {
                    for tuple in derived {
                        *changes.entry((pred.clone(), tuple)).or_default() += sign;
                    }
                }
            }
        }
        for ((pred, tuple), change) in changes {
            if change == 0 {
                continue;
            }
            let table = self.idb_counts.entry(pred.clone()).or_default();
            let previous = table.get(&tuple).copied().unwrap_or_default();
            let current = previous + change;
            if current > 0 {
                table.insert(tuple.clone(), current);
                if previous == 0 {
                    pred_added.entry(pred).or_default().insert(tuple);
                }
            } else if previous > 0 {
                table.remove(&tuple);
                pred_removed.entry(pred).or_default().insert(tuple);
            }
        }
    }

    /// Recomputes one SCC from scratch, using `Total`, `Delta` and `New` for recursive rules.
    fn eval_scc_clean(&mut self, scc_idx: usize) {
        let preds = self.sccs[scc_idx].predicates.clone();
        self.sccs[scc_idx].was_budget_exceeded = false;
        // Clear stale budget diagnostics in case deleting an edge fixed the problem.
        self.diagnostics.retain(|d| match d {
            EngineDiagnostic::TypeFlowBudgetExceeded { scc_predicates, .. } => {
                !scc_predicates.iter().any(|p| preds.contains(p))
            }
        });
        for p in &preds {
            if self.rules.iter().any(|r| &r.head.predicate == p) {
                self.idb_counts.remove(p);
            }
        }
        let scc_rules: Vec<CoreRule> = self
            .rules
            .iter()
            .filter(|r| preds.contains(&r.head.predicate))
            .cloned()
            .collect();
        if scc_rules.is_empty() {
            return;
        }

        let mut budget = FunctorBudgetTracker::new(self.max_functor_new_terms_per_scc_eval);

        if !self.sccs[scc_idx].is_recursive {
            for r in &scc_rules {
                let derived = self.eval_rule_with_provider(r, &|p| self.view(p), &mut budget);
                let tbl = self.idb_counts.entry(r.head.predicate.clone()).or_default();
                for t in derived {
                    *tbl.entry(t).or_insert(0) += 1;
                }
            }
            if budget.exceeded {
                self.sccs[scc_idx].was_budget_exceeded = true;
                self.diagnostics
                    .push(EngineDiagnostic::TypeFlowBudgetExceeded {
                        scc_predicates: preds.iter().cloned().collect(),
                        limit: self.max_functor_new_terms_per_scc_eval,
                    });
            }
            return;
        }

        // Semi-naive recursion tracks all known tuples, the last delta and the next delta.
        let mut total: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();
        let mut delta: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();
        let mut total_derived = 0usize;

        // Seed the initial delta with nonrecursive rules.
        for r in &scc_rules {
            let has_rec = r.positive_body.iter().any(|a| preds.contains(&a.predicate));
            if has_rec {
                continue;
            }
            let derived = self.eval_rule_with_provider(r, &|p| self.view(p), &mut budget);
            for t in derived {
                if total.get(&r.head.predicate).is_some_and(|s| s.contains(&t)) {
                    continue;
                }
                if total_derived >= self.max_tuples_per_scc {
                    self.sccs[scc_idx].was_budget_exceeded = true;
                    break;
                }
                total
                    .entry(r.head.predicate.clone())
                    .or_default()
                    .insert(t.clone());
                delta.entry(r.head.predicate.clone()).or_default().insert(t);
                total_derived += 1;
            }
            if self.sccs[scc_idx].was_budget_exceeded {
                break;
            }
        }

        // In later rounds, at least one recursive subgoal must read the last delta.
        while !delta.is_empty() && !self.sccs[scc_idx].was_budget_exceeded {
            let mut next_delta: BTreeMap<String, BTreeSet<FactTuple>> = BTreeMap::new();
            for r in &scc_rules {
                let rec_positions: Vec<usize> = r
                    .positive_body
                    .iter()
                    .enumerate()
                    .filter(|(_, a)| preds.contains(&a.predicate))
                    .map(|(i, _)| i)
                    .collect();
                if rec_positions.is_empty() {
                    continue;
                }
                for d_pos in rec_positions {
                    let d_pred = &r.positive_body[d_pos].predicate;
                    let Some(d_set) = delta.get(d_pred) else {
                        continue;
                    };
                    if d_set.is_empty() {
                        continue;
                    }
                    let derived = self.eval_rule_with_overrides(
                        r,
                        d_pos,
                        d_set,
                        &|p| {
                            if preds.contains(p) {
                                total
                                    .get(p)
                                    .map(RelationView::Set)
                                    .unwrap_or_else(|| RelationView::Owned(BTreeSet::new()))
                            } else {
                                self.view(p)
                            }
                        },
                        &mut budget,
                    );
                    for t in derived {
                        if total.get(&r.head.predicate).is_some_and(|s| s.contains(&t)) {
                            continue;
                        }
                        if total_derived >= self.max_tuples_per_scc {
                            self.sccs[scc_idx].was_budget_exceeded = true;
                            break;
                        }
                        total
                            .entry(r.head.predicate.clone())
                            .or_default()
                            .insert(t.clone());
                        next_delta
                            .entry(r.head.predicate.clone())
                            .or_default()
                            .insert(t);
                        total_derived += 1;
                    }
                    if self.sccs[scc_idx].was_budget_exceeded {
                        break;
                    }
                }
                if self.sccs[scc_idx].was_budget_exceeded {
                    break;
                }
            }
            delta = next_delta;
        }

        if budget.exceeded {
            self.sccs[scc_idx].was_budget_exceeded = true;
            self.diagnostics
                .push(EngineDiagnostic::TypeFlowBudgetExceeded {
                    scc_predicates: preds.iter().cloned().collect(),
                    limit: self.max_functor_new_terms_per_scc_eval,
                });
        }

        for (p, set) in total {
            let tbl = self.idb_counts.entry(p).or_default();
            for t in set {
                tbl.insert(t, 1);
            }
        }
    }

    fn eval_rule_with_provider<'a>(
        &self,
        rule: &CoreRule,
        provider: &dyn Fn(&str) -> RelationView<'a>,
        budget: &mut FunctorBudgetTracker,
    ) -> Vec<FactTuple> {
        let bindings = join_body(rule, None, |_, name| provider(name));
        self.finish_rule_bindings(rule, bindings, provider, budget)
    }

    fn eval_rule_with_overrides<'a>(
        &self,
        rule: &CoreRule,
        override_pos: usize,
        override_rel: &BTreeSet<FactTuple>,
        provider: &dyn Fn(&str) -> RelationView<'a>,
        budget: &mut FunctorBudgetTracker,
    ) -> Vec<FactTuple> {
        let bindings = join_body(rule, Some((override_pos, override_rel)), |_, name| {
            provider(name)
        });
        self.finish_rule_bindings(rule, bindings, provider, budget)
    }

    fn eval_rule_with_pos_fn<'a>(
        &self,
        rule: &CoreRule,
        override_pos: usize,
        override_rel: &BTreeSet<FactTuple>,
        pos_provider: &dyn Fn(usize, &str) -> RelationView<'a>,
        budget: &mut FunctorBudgetTracker,
    ) -> Vec<FactTuple> {
        let bindings = join_body(rule, Some((override_pos, override_rel)), pos_provider);
        let fallback_provider = |p: &str| self.view(p);
        self.finish_rule_bindings(rule, bindings, &fallback_provider, budget)
    }

    fn finish_rule_bindings<'a>(
        &self,
        rule: &CoreRule,
        bindings: Vec<Binding>,
        provider: &dyn Fn(&str) -> RelationView<'a>,
        budget: &mut FunctorBudgetTracker,
    ) -> Vec<FactTuple> {
        // Positive atoms bind the same columns in every row. Read each negated relation once and
        // project away wildcard columns to avoid a full scan for every candidate.
        let mut filtered = bindings;
        for neg in &rule.negated_body {
            let Some(first) = filtered.first() else {
                break;
            };
            if neg.is_ne_constraint {
                if let [lhs, rhs] = neg.terms.as_slice() {
                    filtered.retain(|b| {
                        !matches!((eval_term(lhs, b), eval_term(rhs, b)),
                                  (Some(a), Some(c)) if a == c)
                    });
                }
                continue;
            }

            let rel = provider(&neg.predicate);
            if rel.len() == 0 {
                continue;
            }
            let columns: SmallVec<[usize; 4]> = neg
                .terms
                .iter()
                .enumerate()
                .filter_map(|(i, term)| match term {
                    Term::Var(v) if v == "_" || !first.contains_key(v) => None,
                    _ => Some(i),
                })
                .collect();
            let arity = neg.terms.len();
            let keys = if columns.len() == arity {
                rel
            } else {
                RelationView::Owned(
                    rel.rows()
                        .filter(|tuple| tuple.0.len() == arity)
                        .map(|tuple| {
                            FactTuple(columns.iter().map(|&i| tuple.0[i].clone()).collect())
                        })
                        .collect(),
                )
            };
            filtered.retain(|b| {
                let key = columns
                    .iter()
                    .filter_map(|&i| eval_term(&neg.terms[i], b))
                    .collect();
                !keys.contains(&FactTuple(key))
            });
        }
        filtered.retain(|b| rule.comparisons.iter().all(|cmp| eval_comparison(cmp, b)));

        // 2. Evaluate external functors in canonical order for reproducible results.
        if !rule.functors.is_empty() {
            filtered.sort_by_cached_key(|b| {
                let mut key = Vec::new();
                for fc in &rule.functors {
                    for arg in &fc.args {
                        if let Some(v) = eval_term(arg, b) {
                            if let Some(ref kf) = self.canonical_key {
                                key.extend_from_slice(&kf(&v));
                            } else {
                                default_canonical_bytes(&v, &mut key);
                            }
                        }
                    }
                }
                key
            });
            let mut after_fn = Vec::with_capacity(filtered.len());
            'fb: for mut b in filtered {
                for fc in &rule.functors {
                    let Some(f) = self.functors.get(&fc.name) else {
                        continue 'fb;
                    };
                    let mut args = Vec::with_capacity(fc.args.len());
                    for a in &fc.args {
                        let Some(v) = eval_term(a, &b) else {
                            continue 'fb;
                        };
                        args.push(v);
                    }
                    let Some(result) = f(&args) else {
                        continue 'fb;
                    };
                    if !budget.record(&result) {
                        break 'fb;
                    }
                    b.insert(fc.out_var.clone(), result);
                }
                after_fn.push(b);
            }
            filtered = after_fn;
        }

        // 3. Apply stratified `count`, `min` and `max` aggregates.
        if let Some(ref agg) = rule.aggregate {
            let group_vars: Vec<String> = rule
                .head
                .terms
                .iter()
                .filter_map(|t| match t {
                    Term::Var(v) if v != &agg.out_var && v != "_" => Some(v.clone()),
                    _ => None,
                })
                .collect();
            let mut groups: BTreeMap<Vec<Option<FactValue>>, Vec<FactValue>> = BTreeMap::new();
            for b in &filtered {
                let key: Vec<Option<FactValue>> =
                    group_vars.iter().map(|v| b.get(v).cloned()).collect();
                if let Some(val) = b.get(&agg.target_var) {
                    groups.entry(key).or_default().push(val.clone());
                }
            }
            let mut out = Vec::with_capacity(groups.len());
            for (gkey, mut vals) in groups {
                let agg_val = match agg.op {
                    AggOp::Count => {
                        vals.sort();
                        vals.dedup();
                        FactValue::Int(vals.len() as i64)
                    }
                    AggOp::Min => match vals.into_iter().min() {
                        Some(v) => v,
                        None => continue,
                    },
                    AggOp::Max => match vals.into_iter().max() {
                        Some(v) => v,
                        None => continue,
                    },
                };
                let mut gmap = BTreeMap::new();
                for (gv, val) in group_vars.iter().zip(gkey.into_iter()) {
                    if let Some(v) = val {
                        gmap.insert(gv.clone(), v);
                    }
                }
                gmap.insert(agg.out_var.clone(), agg_val);
                let mut head_vals = SmallVec::with_capacity(rule.head.terms.len());
                let mut ok = true;
                for t in &rule.head.terms {
                    match eval_term(t, &gmap) {
                        Some(v) => head_vals.push(v),
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    out.push(FactTuple(head_vals));
                }
            }
            return out;
        }

        // 4. Project tuples for the rule head.
        let mut out = Vec::with_capacity(filtered.len());
        for b in filtered {
            let mut head_vals = SmallVec::with_capacity(rule.head.terms.len());
            let mut head_ok = true;
            for t in &rule.head.terms {
                match eval_term(t, &b) {
                    Some(v) => head_vals.push(v),
                    None => {
                        head_ok = false;
                        break;
                    }
                }
            }
            if head_ok {
                out.push(FactTuple(head_vals));
            }
        }
        out
    }
}

fn record_diff(
    pred: &str,
    old_set: Option<&BTreeSet<FactTuple>>,
    new_set: Option<&BTreeSet<FactTuple>>,
    pred_added: &mut BTreeMap<String, BTreeSet<FactTuple>>,
    pred_removed: &mut BTreeMap<String, BTreeSet<FactTuple>>,
) {
    let empty = BTreeSet::new();
    let os = old_set.unwrap_or(&empty);
    let ns = new_set.unwrap_or(&empty);
    if os != ns {
        let added = pred_added.entry(pred.to_string()).or_default();
        let removed = pred_removed.entry(pred.to_string()).or_default();
        for t in ns.difference(os) {
            added.insert(t.clone());
        }
        for t in os.difference(ns) {
            removed.insert(t.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::smallvec;

    #[test]
    fn simultaneous_edits_match_clean_self_joins_and_downstream_recursion() {
        let prog = crate::parse_ligq(
            r#"
            (rule (two ?a ?b) (step ?a ?x) (step ?x ?b))
            (rule (linked ?a ?b) (two ?a ?x) (link ?x ?b))
            (rule (walk ?a ?b) (linked ?a ?b))
            (rule (walk ?a ?b) (walk ?a ?x) (linked ?x ?b))
        "#,
        )
        .unwrap();
        let tuple = |a, b| {
            FactTuple(smallvec![
                FactValue::Ast(SessionAstId(a)),
                FactValue::Ast(SessionAstId(b))
            ])
        };
        let mut engine = DatalogEngine::new();
        for r in prog.rules {
            engine.add_rule(r);
        }
        for i in 0..80 {
            engine.insert_edb("step", tuple(i, i + 1));
            engine.insert_edb("link", tuple(i, i + 1));
        }
        engine.evaluate_all().unwrap();
        for i in 0..15 {
            let removed = vec![
                ("step".to_string(), tuple(i, i + 1)),
                ("link".to_string(), tuple(i + 2, i + 3)),
            ];
            let added = vec![
                ("step".to_string(), tuple(i, 79 - i)),
                ("link".to_string(), tuple(i + 2, i)),
            ];
            for (ins, del) in [(&added, &removed), (&removed, &added)] {
                let mut clean = engine.clone();
                for (p, t) in del {
                    clean.remove_edb(p, t);
                }
                for (p, t) in ins {
                    clean.insert_edb(p, t.clone());
                }
                clean.evaluate_all().unwrap();
                engine.apply_delta(ins, del).unwrap();
                assert_eq!(engine.idb_counts, clean.idb_counts, "edit {i}");
            }
        }
    }

    #[test]
    fn delta_join_follows_an_argument_before_visiting_the_call_graph() {
        let atom = |name: &str, a: &str, b: &str| Atom {
            predicate: name.into(),
            terms: vec![Term::Var(a.into()), Term::Var(b.into())],
        };
        let rule = CoreRule::new(
            atom("out", "?f", "?t"),
            vec![
                atom("call_target", "?s", "?f"),
                atom("argument", "?s", "?a"),
                atom("type", "?a", "?t"),
            ],
            vec![],
        );
        let rows =
            |x, y| BTreeSet::from([FactTuple(smallvec![FactValue::Int(x), FactValue::Int(y)])]);
        let order = std::cell::RefCell::new(Vec::new());
        let joined = join_body(&rule, Some((2, &rows(7, 9))), |pos, _| {
            order.borrow_mut().push(pos);
            RelationView::Owned(if pos == 0 { rows(4, 6) } else { rows(4, 7) })
        });
        assert_eq!(order.into_inner(), [1, 0]);
        assert_eq!(joined[0]["?f"], FactValue::Int(6));
    }

    #[test]
    fn negation_reads_each_relation_once_and_projects_wildcards() {
        let x = Term::Var("?x".into());
        let rule = CoreRule::new(
            Atom {
                predicate: "available".into(),
                terms: vec![x.clone()],
            },
            vec![Atom {
                predicate: "items".into(),
                terms: vec![x.clone()],
            }],
            vec![
                NegatedAtom {
                    predicate: "blocked".into(),
                    terms: vec![
                        Term::Const(FactValue::Int(7)),
                        Term::Var("_".into()),
                        x.clone(),
                    ],
                    is_ne_constraint: false,
                },
                NegatedAtom {
                    predicate: "deleted".into(),
                    terms: vec![x],
                    is_ne_constraint: false,
                },
            ],
        );
        let reads = std::cell::Cell::new(0);
        let row = |x| FactTuple(smallvec![FactValue::Int(x)]);
        let result = DatalogEngine::new().eval_rule_with_provider(
            &rule,
            &|predicate| {
                reads.set(reads.get() + 1);
                RelationView::Owned(match predicate {
                    "items" => (0..100).map(row).collect(),
                    "blocked" => [
                        FactTuple(smallvec![
                            FactValue::Int(7),
                            FactValue::Int(4),
                            FactValue::Int(8)
                        ]),
                        FactTuple(smallvec![
                            FactValue::Int(6),
                            FactValue::Int(4),
                            FactValue::Int(9)
                        ]),
                        row(7),
                    ]
                    .into_iter()
                    .collect(),
                    "deleted" => [row(3)].into_iter().collect(),
                    _ => unreachable!(),
                })
            },
            &mut FunctorBudgetTracker::new(10),
        );
        assert_eq!(reads.get(), 3);
        assert_eq!(
            result,
            (0..100)
                .filter(|x| !matches!(x, 3 | 8))
                .map(row)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn may_leak_reachability_go_and_python_cases() {
        let mut eng = DatalogEngine::new();
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "live_res".into(),
                terms: vec![Term::Var("?res".into()), Term::Var("?next".into())],
            },
            vec![
                Atom {
                    predicate: "acquire_ok".into(),
                    terms: vec![Term::Var("?res".into()), Term::Var("?acq".into())],
                },
                Atom {
                    predicate: "cfg_succ".into(),
                    terms: vec![
                        Term::Var("?acq".into()),
                        Term::Var("?next".into()),
                        Term::Var("?ek".into()),
                    ],
                },
            ],
            vec![NegatedAtom {
                predicate: "=".into(),
                terms: vec![
                    Term::Var("?ek".into()),
                    Term::Const(FactValue::Str("ConditionalCleanup".into())),
                ],
                is_ne_constraint: true,
            }],
        ));
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "live_res".into(),
                terms: vec![Term::Var("?res".into()), Term::Var("?next".into())],
            },
            vec![
                Atom {
                    predicate: "live_res".into(),
                    terms: vec![Term::Var("?res".into()), Term::Var("?curr".into())],
                },
                Atom {
                    predicate: "cfg_succ".into(),
                    terms: vec![
                        Term::Var("?curr".into()),
                        Term::Var("?next".into()),
                        Term::Var("?ek".into()),
                    ],
                },
            ],
            vec![
                NegatedAtom {
                    predicate: "closes_res".into(),
                    terms: vec![Term::Var("?curr".into()), Term::Var("?res".into())],
                    is_ne_constraint: false,
                },
                NegatedAtom {
                    predicate: "escapes_res".into(),
                    terms: vec![Term::Var("?curr".into()), Term::Var("?res".into())],
                    is_ne_constraint: false,
                },
                NegatedAtom {
                    predicate: "=".into(),
                    terms: vec![
                        Term::Var("?ek".into()),
                        Term::Const(FactValue::Str("ConditionalCleanup".into())),
                    ],
                    is_ne_constraint: true,
                },
            ],
        ));
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "leaked".into(),
                terms: vec![Term::Var("?res".into())],
            },
            vec![
                Atom {
                    predicate: "live_res".into(),
                    terms: vec![Term::Var("?res".into()), Term::Var("?exit".into())],
                },
                Atom {
                    predicate: "cfg_exit".into(),
                    terms: vec![Term::Var("?exit".into())],
                },
            ],
            vec![],
        ));

        let norm = || FactValue::Str("Normal".into());
        let uncond = || FactValue::Str("UnconditionalCleanup".into());
        let cond_cl = || FactValue::Str("ConditionalCleanup".into());
        let s = |x: &str| FactValue::Str(x.into());

        eng.insert_edb("cfg_exit", FactTuple(smallvec![s("EXIT")]));

        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_defer_ok"), s("n1")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("n1"), s("n2"), uncond()]));
        eng.insert_edb("closes_res", FactTuple(smallvec![s("n2"), s("f_defer_ok")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("n2"), s("EXIT"), norm()]));

        eng.insert_edb(
            "acquire_ok",
            FactTuple(smallvec![s("f_cond_defer"), s("c1")]),
        );
        eng.insert_edb(
            "cfg_succ",
            FactTuple(smallvec![s("c1"), s("c_defer"), cond_cl()]),
        );
        eng.insert_edb(
            "closes_res",
            FactTuple(smallvec![s("c_defer"), s("f_cond_defer")]),
        );
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("c1"), s("EXIT"), norm()]));

        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_escape"), s("e1")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("e1"), s("e2"), norm()]));
        eng.insert_edb("escapes_res", FactTuple(smallvec![s("e2"), s("f_escape")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("e2"), s("EXIT"), norm()]));

        eng.insert_edb("acquire_ok", FactTuple(smallvec![s("f_branches"), s("b0")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b0"), s("b1"), norm()]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b0"), s("b2"), norm()]));
        eng.insert_edb("closes_res", FactTuple(smallvec![s("b1"), s("f_branches")]));
        eng.insert_edb("closes_res", FactTuple(smallvec![s("b2"), s("f_branches")]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b1"), s("EXIT"), norm()]));
        eng.insert_edb("cfg_succ", FactTuple(smallvec![s("b2"), s("EXIT"), norm()]));

        eng.evaluate_all().unwrap();
        let leaked = eng.relation("leaked");
        assert!(leaked.contains(&FactTuple(smallvec![s("f_cond_defer")])));
        assert!(!leaked.contains(&FactTuple(smallvec![s("f_defer_ok")])));
        assert!(!leaked.contains(&FactTuple(smallvec![s("f_escape")])));
        assert!(!leaked.contains(&FactTuple(smallvec![s("f_branches")])));
    }

    #[test]
    fn dred_incremental_under_30_percent_and_fallback_over_30_percent() {
        let mut eng = DatalogEngine::new();
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "reach".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
            },
            vec![Atom {
                predicate: "edge".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
            }],
            vec![],
        ));
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "reach".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?z".into())],
            },
            vec![
                Atom {
                    predicate: "reach".into(),
                    terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
                },
                Atom {
                    predicate: "edge".into(),
                    terms: vec![Term::Var("?y".into()), Term::Var("?z".into())],
                },
            ],
            vec![],
        ));

        // 5-node chain: 1->2->3->4->5 (10 reach pairs) + redundant shortcut 1->5
        for i in 1..5i64 {
            eng.insert_edb(
                "edge",
                FactTuple(smallvec![FactValue::Int(i), FactValue::Int(i + 1)]),
            );
        }
        eng.insert_edb(
            "edge",
            FactTuple(smallvec![FactValue::Int(1), FactValue::Int(5)]),
        );
        eng.evaluate_all().unwrap();
        let initial_count = eng.relation("reach").len();
        assert_eq!(initial_count, 10);

        // Removing edge (4, 5): only (4,5) over-deleted? (1,5),(2,5),(3,5),(4,5) -> 4/10 >= 0.30 => fallback!
        // Remove just (1, 5) shortcut: (1, 5) is over-deleted (1/10 = 10% < 30%) and MUST be rederived via 1->2->3->4->5!
        eng.apply_delta(
            &[],
            &[(
                "edge".into(),
                FactTuple(smallvec![FactValue::Int(1), FactValue::Int(5)]),
            )],
        )
        .unwrap();
        assert!(
            !eng.scc_state("reach").unwrap().last_fallback_used,
            "10% over-delete should stay in DRed incremental mode"
        );
        assert!(
            eng.relation("reach")
                .contains(&FactTuple(smallvec![FactValue::Int(1), FactValue::Int(5)])),
            "DRed must rederive (1, 5) via alternate path 1->2->3->4->5"
        );

        // Now remove (1, 2): over-deletes (1,2),(1,3),(1,4),(1,5) = 4/10 = 40% >= 30% => triggers clean fallback!
        eng.apply_delta(
            &[],
            &[(
                "edge".into(),
                FactTuple(smallvec![FactValue::Int(1), FactValue::Int(2)]),
            )],
        )
        .unwrap();
        assert!(
            eng.scc_state("reach").unwrap().last_fallback_used,
            "40% over-delete should trigger clean recompute fallback"
        );
        assert_eq!(eng.relation("reach").len(), 6);
    }

    #[test]
    fn over_delete_and_budget_exceeded_trigger_clean_recompute_on_add_and_remove() {
        let mut eng = DatalogEngine::new();
        eng.max_tuples_per_scc = 2;
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "reach".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
            },
            vec![Atom {
                predicate: "edge".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
            }],
            vec![],
        ));
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "reach".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?z".into())],
            },
            vec![
                Atom {
                    predicate: "reach".into(),
                    terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
                },
                Atom {
                    predicate: "edge".into(),
                    terms: vec![Term::Var("?y".into()), Term::Var("?z".into())],
                },
            ],
            vec![],
        ));
        let a = FactValue::Int(1);
        let b = FactValue::Int(2);
        let c = FactValue::Int(3);
        eng.insert_edb("edge", FactTuple(smallvec![a.clone(), b.clone()]));
        eng.insert_edb("edge", FactTuple(smallvec![b.clone(), c.clone()]));
        eng.evaluate_all().unwrap();
        assert!(eng.scc_state("reach").unwrap().was_budget_exceeded);

        // Removing 1 edge triggers clean recompute because was_budget_exceeded == true
        eng.apply_delta(&[], &[("edge".into(), FactTuple(smallvec![b, c]))])
            .unwrap();
        assert!(eng.scc_state("reach").unwrap().last_fallback_used);
        assert!(!eng.scc_state("reach").unwrap().was_budget_exceeded);
        assert_eq!(eng.relation("reach").len(), 1);
    }

    #[test]
    fn nonrec_zset_incremental_update_handles_multiplicity() {
        let mut eng = DatalogEngine::new();
        eng.add_rule(CoreRule::new(
            Atom {
                predicate: "pair".into(),
                terms: vec![Term::Var("?x".into()), Term::Var("?z".into())],
            },
            vec![
                Atom {
                    predicate: "a".into(),
                    terms: vec![Term::Var("?x".into()), Term::Var("?y".into())],
                },
                Atom {
                    predicate: "b".into(),
                    terms: vec![Term::Var("?y".into()), Term::Var("?z".into())],
                },
            ],
            vec![],
        ));
        eng.insert_edb(
            "a",
            FactTuple(smallvec![FactValue::Int(1), FactValue::Int(10)]),
        );
        eng.insert_edb(
            "a",
            FactTuple(smallvec![FactValue::Int(1), FactValue::Int(20)]),
        );
        eng.insert_edb(
            "b",
            FactTuple(smallvec![FactValue::Int(10), FactValue::Int(99)]),
        );
        eng.insert_edb(
            "b",
            FactTuple(smallvec![FactValue::Int(20), FactValue::Int(99)]),
        );
        eng.evaluate_all().unwrap();
        assert_eq!(eng.relation("pair").len(), 1);

        // Delete one derivation path; pair(1, 99) MUST remain because multiplicity was 2!
        eng.apply_delta(
            &[],
            &[(
                "a".into(),
                FactTuple(smallvec![FactValue::Int(1), FactValue::Int(10)]),
            )],
        )
        .unwrap();
        assert_eq!(eng.relation("pair").len(), 1);

        // Delete second derivation path; now multiplicity hits 0 and pair(1, 99) vanishes
        eng.apply_delta(
            &[],
            &[(
                "b".into(),
                FactTuple(smallvec![FactValue::Int(20), FactValue::Int(99)]),
            )],
        )
        .unwrap();
        assert!(eng.relation("pair").is_empty());
    }

    #[test]
    fn stratified_aggregates_work_and_reject_recursive_aggregate() {
        let mut eng = DatalogEngine::new();
        let mut r = CoreRule::new(
            Atom {
                predicate: "item_count".into(),
                terms: vec![Term::Var("?g".into()), Term::Var("?c".into())],
            },
            vec![Atom {
                predicate: "item".into(),
                terms: vec![Term::Var("?g".into()), Term::Var("?x".into())],
            }],
            vec![],
        );
        r.aggregate = Some(AggregateSpec {
            op: AggOp::Count,
            target_var: "?x".into(),
            out_var: "?c".into(),
        });
        eng.add_rule(r);
        eng.insert_edb(
            "item",
            FactTuple(smallvec![FactValue::Str("a".into()), FactValue::Int(1)]),
        );
        eng.insert_edb(
            "item",
            FactTuple(smallvec![FactValue::Str("a".into()), FactValue::Int(2)]),
        );
        eng.insert_edb(
            "item",
            FactTuple(smallvec![FactValue::Str("b".into()), FactValue::Int(5)]),
        );
        eng.evaluate_all().unwrap();
        let res = eng.relation("item_count");
        assert!(res.contains(&FactTuple(smallvec![
            FactValue::Str("a".into()),
            FactValue::Int(2)
        ])));
        assert!(res.contains(&FactTuple(smallvec![
            FactValue::Str("b".into()),
            FactValue::Int(1)
        ])));

        // Recursive aggregate MUST be rejected by stratifier
        let mut bad = DatalogEngine::new();
        let mut br = CoreRule::new(
            Atom {
                predicate: "rec".into(),
                terms: vec![Term::Var("?c".into())],
            },
            vec![Atom {
                predicate: "rec".into(),
                terms: vec![Term::Var("?x".into())],
            }],
            vec![],
        );
        br.aggregate = Some(AggregateSpec {
            op: AggOp::Count,
            target_var: "?x".into(),
            out_var: "?c".into(),
        });
        bad.add_rule(br);
        assert!(matches!(
            bad.stratify(),
            Err(DatalogError::UnstratifiableAggregate(_))
        ));
    }

    #[test]
    fn canonical_functor_ordering_and_budget_diagnostic() {
        let make_engine = || {
            let mut eng = DatalogEngine::new();
            eng.max_functor_new_terms_per_scc_eval = 2;
            eng.register_functor(
                "double",
                Arc::new(|args| match args.first() {
                    Some(FactValue::Int(n)) => Some(FactValue::Int(n * 2)),
                    _ => None,
                }),
            );
            eng.set_canonical_key_fn(Arc::new(|v| match v {
                // Reverse numeric key to verify canonical_key_fn governs evaluation order
                FactValue::Int(n) => (1000 - *n).to_be_bytes().to_vec(),
                _ => vec![],
            }));
            let mut r = CoreRule::new(
                Atom {
                    predicate: "out".into(),
                    terms: vec![Term::Var("?y".into())],
                },
                vec![Atom {
                    predicate: "in".into(),
                    terms: vec![Term::Var("?x".into())],
                }],
                vec![],
            );
            r.functors.push(FunctorCall {
                name: "double".into(),
                args: vec![Term::Var("?x".into())],
                out_var: "?y".into(),
            });
            eng.add_rule(r);
            eng
        };

        let mut e1 = make_engine();
        for x in [1, 2, 3, 4] {
            e1.insert_edb("in", FactTuple(smallvec![FactValue::Int(x)]));
        }
        e1.evaluate_all().unwrap();

        let mut e2 = make_engine();
        for x in [4, 2, 1, 3] {
            e2.insert_edb("in", FactTuple(smallvec![FactValue::Int(x)]));
        }
        e2.evaluate_all().unwrap();

        assert_eq!(e1.relation("out"), e2.relation("out"));
        // Largest two (4->8, 3->6) must be kept because canonical key orders descending
        assert!(
            e1.relation("out")
                .contains(&FactTuple(smallvec![FactValue::Int(8)]))
        );
        assert!(
            e1.relation("out")
                .contains(&FactTuple(smallvec![FactValue::Int(6)]))
        );
        assert!(matches!(
            e1.diagnostics.first(),
            Some(EngineDiagnostic::TypeFlowBudgetExceeded { limit: 2, .. })
        ));
    }
}
