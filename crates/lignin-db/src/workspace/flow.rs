//! Demand-driven interprocedural flow. Snapshots index signatures, then expand
//! the call graph from requested roots. Salsa tracks the bodies in each SCC and
//! the values of the summaries crossing SCC boundaries.

use super::{RevisionDelta, Workspace, WorkspaceSnapshot};
use crate::{
    BoundaryBlockInput, LigninDb, body_scope_graph_query, body_semantic_resolution_query,
    boundary_cfg_query, materialize_body_resolution, materialize_body_scope_graph,
};
use lignin_base::{BoundaryId, CanonicalAstId as Id, FileId, LanguageId, LocalNodeIndex};
use lignin_sem::{
    ArgumentMode, CfgNodeId as Node, Opcode,
    flow::{Calls, ExternalSummaryProvider, FlowConfig, FlowResult, FunctionSummary, analyze},
    ssa::{ArgumentOrder, Bindings, Definition, FunctionSignature, Slot, SsaBody, Symbol},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyAnalysis {
    pub ssa: Arc<SsaBody>,
    pub flow: FlowResult,
    pub callees: BTreeMap<Node, Id>,
    pub iterations: usize,
    pub converged: bool,
}

#[derive(Clone, Default)]
pub(super) struct Settings {
    pub config: Arc<FlowConfig>,
    pub provider: Option<Arc<dyn ExternalSummaryProvider>>,
}

#[derive(Default)]
pub(super) struct Index {
    methods: BTreeMap<Id, Method>,
    parents: BTreeMap<Id, Id>,
    names: BTreeMap<(LanguageId, String, String), Vec<Id>>,
    sources: BTreeMap<LanguageId, Box<dyn lignin_sem::cfg::SourceIndex>>,
}

struct Method {
    block: BoundaryBlockInput,
    language: LanguageId,
    signature: Arc<FunctionSignature>,
    context: lignin_sem::CfgContext,
    plan: OnceLock<Plan>,
    analysis: OnceLock<Arc<BodyAnalysis>>,
}

#[derive(Default)]
struct StaticBindings {
    calls: BTreeMap<LocalNodeIndex, Id>,
    members: BTreeMap<LocalNodeIndex, String>,
    groups: BTreeMap<LocalNodeIndex, Id>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Plan {
    block: BoundaryBlockInput,
    signature: Arc<FunctionSignature>,
    bindings: Arc<Bindings>,
    contracts: Calls,
    targets: BTreeMap<Node, Dependency>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Dependency {
    body: Id,
    /// Direct calls supply arguments here. A delegate receives them later.
    arguments: Option<ArgumentOrder>,
}

impl Dependency {
    fn contract(&self, summary: &FunctionSummary) -> FunctionSummary {
        match &self.arguments {
            Some(order) => summary.for_arguments(order),
            None => FunctionSummary {
                invokes: summary.invokes.clone(),
                unknown_effects: summary.unknown_effects,
                ..Default::default()
            },
        }
    }
}

fn identity(file: FileId, boundary: BoundaryId) -> Id {
    Id::new(file, boundary, LocalNodeIndex(0))
}

#[salsa::tracked]
pub fn boundary_ssa_query(
    db: &dyn LigninDb,
    block: BoundaryBlockInput,
    signature: Arc<FunctionSignature>,
    host: Arc<Bindings>,
) -> Arc<SsaBody> {
    let cfg = boundary_cfg_query(db, block, Arc::new(host.context.clone()));
    let lang = *block.language(db);
    let mut bindings = if db
        .shared()
        .languages()
        .get(&lang)
        .is_some_and(|b| b.semantic.is_some())
    {
        let graph = materialize_body_scope_graph(db, block, body_scope_graph_query(db, block));
        let resolved =
            materialize_body_resolution(db, block, body_semantic_resolution_query(db, block));
        Bindings::from_resolution(&graph, &resolved)
    } else {
        Bindings::default()
    };
    bindings.context = host.context.clone();
    bindings.symbols.extend(host.symbols.clone());
    bindings
        .argument_orders
        .extend(host.argument_orders.clone());
    bindings.types.extend(host.types.clone());
    bindings.type_names.extend(host.type_names.clone());
    Arc::new(SsaBody::build(cfg.clone(), (*signature).clone(), bindings))
}

impl Plan {
    fn ssa(&self, db: &dyn LigninDb) -> Arc<SsaBody> {
        boundary_ssa_query(
            db,
            self.block,
            self.signature.clone(),
            self.bindings.clone(),
        )
        .clone()
    }
}

/// External summaries and each direct callee outside the group are part of
/// the key. Edits preserving a callee's summary reuse the caller's result.
#[salsa::tracked]
fn component_query(
    db: &dyn LigninDb,
    anchor: BoundaryBlockInput,
    plans: Arc<BTreeMap<Id, Plan>>,
    config: Arc<FlowConfig>,
) -> Arc<BTreeMap<Id, Arc<BodyAnalysis>>> {
    let _ = anchor;
    let bodies: BTreeMap<_, _> = plans.iter().map(|(&id, p)| (id, p.ssa(db))).collect();
    let recursive = plans.len() > 1
        || plans
            .iter()
            .any(|(id, p)| p.targets.values().any(|t| t.body == *id));
    let mut summaries: BTreeMap<_, _> = plans
        .keys()
        .map(|&id| {
            (
                id,
                FunctionSummary {
                    never_returns: true,
                    no_throw: true,
                    ..Default::default()
                },
            )
        })
        .collect();
    let limit = (plans.len() * 2 + 4).max(crate::MAX_CYCLE_ITERS);
    for iteration in 1..=limit + 1 {
        salsa::Database::unwind_if_revision_cancelled(db);
        let mut results = BTreeMap::new();
        let fallback = iteration > limit;
        for (&id, p) in plans.iter() {
            let mut calls = p.contracts.clone();
            for (&site, target) in &p.targets {
                if !fallback && let Some(s) = summaries.get(&target.body) {
                    calls.insert(site, target.contract(s));
                }
            }
            let ssa = bodies[&id].clone();
            let flow = analyze(&ssa, &calls, &config);
            // Constructing a delegate establishes a summary dependency only.
            let callees = p
                .targets
                .iter()
                .filter_map(|(&site, target)| {
                    target.arguments.as_ref().map(|_| (site, target.body))
                })
                .collect();
            results.insert(
                id,
                BodyAnalysis {
                    ssa,
                    flow,
                    callees,
                    iterations: iteration,
                    converged: !fallback,
                },
            );
        }
        let next = results
            .iter()
            .map(|(&id, r)| (id, r.flow.summary.clone()))
            .collect();
        if !recursive || fallback || summaries == next {
            return Arc::new(
                results
                    .into_iter()
                    .map(|(id, body)| (id, Arc::new(body)))
                    .collect(),
            );
        }
        summaries = next;
    }
    unreachable!()
}

impl Workspace {
    /// Replace the immutable metadata view for future snapshots.
    pub fn set_external_summary_provider(
        &mut self,
        provider: Option<Arc<dyn ExternalSummaryProvider>>,
    ) {
        self.flow_settings.provider = provider;
        self.pending.layout = true;
        self.publish();
    }
    pub fn set_flow_config(&mut self, config: FlowConfig) {
        self.flow_settings.config = Arc::new(config);
        self.pending.layout = true;
        self.publish();
    }
}

impl WorkspaceSnapshot {
    fn methods(&self) -> &Index {
        self.flow_index.get_or_init(|| {
            let mut index = Index::default();
            let mut files = Vec::new();
            for (&file, skeleton) in self.file_skeleton_inputs.iter() {
                let language = *skeleton.language(&self.db);
                let bundle = &self.languages[&language];
                if bundle.cfg_kinds.lower_body.is_none()
                    || self.vfs.entry(file).is_some_and(|e| e.interface_only)
                {
                    continue;
                }
                let tree = bundle.cfg_kinds.signatures.map(|_| {
                    self.tree(file).cloned().unwrap_or_else(|| {
                        let text = self.vfs.load_analysis_text(file).unwrap_or_else(|_| {
                            std::panic::resume_unwind(Box::new(salsa::Cancelled::Local))
                        });
                        bundle.syntax.parse_file(&text, None)
                    })
                });
                if let (Some(make), Some(tree)) = (bundle.cfg_kinds.source_index, &tree) {
                    index
                        .sources
                        .entry(language)
                        .or_insert_with(make)
                        .collect(file, tree);
                }
                files.push((file, language, tree));
            }
            for (file, language, tree) in files {
                let bundle = &self.languages[&language];
                let mut signatures =
                    if let (Some(signatures), Some(tree)) = (bundle.cfg_kinds.signatures, tree) {
                        let symbols = self
                            .vfs
                            .entry(file)
                            .and_then(|e| e.preprocessed.as_ref())
                            .and_then(|view| view.symbols.as_ref());
                        match index.sources.get_mut(&language) {
                            Some(source) => source.signatures(file, &tree, symbols),
                            None => signatures(file, &tree, symbols),
                        }
                    } else {
                        BTreeMap::new()
                    };
                for boundary in self.boundary_ids_for_file(file) {
                    let info = match signatures.remove(&boundary) {
                        Some(info) => info,
                        None if bundle.cfg_kinds.signatures.is_some()
                            || boundary == BoundaryId::ROOT =>
                        {
                            continue;
                        }
                        None => Default::default(),
                    };
                    let id = identity(file, boundary);
                    let lignin_sem::BodyInfo { signature, context } = info;
                    for closure in context.closures.values() {
                        index.parents.insert(identity(file, closure.body), id);
                    }
                    if !signature.name.is_empty() {
                        index
                            .names
                            .entry((language, signature.owner.clone(), signature.name.clone()))
                            .or_default()
                            .push(id);
                    }
                    index.methods.insert(
                        id,
                        Method {
                            block: self.boundary_block_inputs[&(id.file, id.boundary)],
                            language,
                            signature: Arc::new(signature),
                            context,
                            plan: OnceLock::new(),
                            analysis: OnceLock::new(),
                        },
                    );
                }
            }
            index
        })
    }

    pub fn ssa(&self, file: FileId, boundary: BoundaryId) -> Option<Arc<SsaBody>> {
        let id = identity(file, boundary);
        let index = self.methods();
        index.methods.get(&id)?;
        Some(index.plan(self, id).ssa(&self.db))
    }

    /// Solve this body and its reachable callees in the pinned revision.
    pub fn analyze_body(&self, file: FileId, boundary: BoundaryId) -> Option<Arc<BodyAnalysis>> {
        let id = identity(file, boundary);
        let index = self.methods();
        let method = index.methods.get(&id)?;
        if method.analysis.get().is_none() {
            index.solve(self, [id]);
        }
        method.analysis.get().cloned()
    }

    pub fn function_summary(&self, file: FileId, boundary: BoundaryId) -> Option<FunctionSummary> {
        Some(self.analyze_body(file, boundary)?.flow.summary.clone())
    }

    pub(super) fn project_flows(
        &self,
        delta: &RevisionDelta,
        full: bool,
        active: &lignin_ql::CanonicalPredicateSet,
        slices: &mut Vec<(FileId, BoundaryId, Arc<lignin_ql::SessionAgnosticFactSlice>)>,
    ) {
        let index = self.methods();
        if !full {
            // The skeleton remains installed when a program loses its last
            // top-level statement, but it no longer has executable facts.
            for &(file, boundary) in &delta.blocks {
                if self.boundary_block_inputs.contains_key(&(file, boundary))
                    && !index.methods.contains_key(&identity(file, boundary))
                    && self.languages[self.file_skeleton_inputs[&file].language(&self.db)]
                        .cfg_kinds
                        .signatures
                        .is_some()
                {
                    for &predicate in &active.0 {
                        slices.push((
                            file,
                            boundary,
                            Arc::new(lignin_ql::SessionAgnosticFactSlice {
                                predicate,
                                rows: Default::default(),
                            }),
                        ));
                    }
                }
            }
        }
        let affected = if full || delta.layout || !delta.interfaces.is_empty() {
            index.methods.keys().copied().collect()
        } else {
            let mut callers: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
            for &id in index.methods.keys() {
                for target in index.plan(self, id).targets.values() {
                    callers.entry(target.body).or_default().push(id);
                }
                // The enclosing body supplies types and positions for lexical inputs.
                if let Some(&parent) = index.parents.get(&id) {
                    callers.entry(parent).or_default().push(id);
                }
                let context = &index.methods[&id].context;
                for closure in context
                    .closures
                    .values()
                    .chain(context.enclosing_functions.values())
                {
                    callers
                        .entry(identity(id.file, closure.body))
                        .or_default()
                        .push(id);
                }
            }
            let mut work: Vec<_> = delta
                .blocks
                .iter()
                .map(|&(file, b)| identity(file, b))
                .collect();
            let mut affected = BTreeSet::new();
            while let Some(id) = work.pop() {
                if index.methods.contains_key(&id) && affected.insert(id) {
                    work.extend(callers.get(&id).into_iter().flatten().copied());
                }
            }
            affected
        };
        let needs_flow = active.0.iter().any(|&p| lignin_ql::is_flow_predicate(p));
        let needs_cfg = active.0.iter().any(|&p| lignin_ql::is_cfg_predicate(p));
        if needs_flow {
            index.solve(self, affected.iter().copied());
        }
        for id in affected {
            let method = &index.methods[&id];
            let bound_cfg = needs_cfg
                && self.languages[&method.language]
                    .cfg_kinds
                    .signatures
                    .is_some();
            let mut sink = lignin_ql::SessionAgnosticFactSink::default();
            let ssa = if needs_flow {
                let result = method.analysis.get().expect("solved body");
                lignin_ql::project_flow_facts(&result.ssa, &result.flow, active, &mut sink);
                result.ssa.clone()
            } else if bound_cfg {
                index.plan(self, id).ssa(&self.db)
            } else {
                continue;
            };
            if bound_cfg {
                lignin_ql::project_cfg_facts(&ssa.cfg, active, &mut sink);
            }
            let mut projected = sink.finalize();
            for &predicate in &active.0 {
                if !bound_cfg && lignin_ql::is_cfg_predicate(predicate) {
                    continue;
                }
                if let Some(slice) = projected.remove(&predicate) {
                    slices.push((id.file, id.boundary, slice));
                } else if !full {
                    slices.push((
                        id.file,
                        id.boundary,
                        Arc::new(lignin_ql::SessionAgnosticFactSlice {
                            predicate,
                            rows: Default::default(),
                        }),
                    ));
                }
            }
        }
    }
}

impl Index {
    /// Resolve free locals against their creation site. Only lexical parents
    /// participate in this lookup, so recursive calls cannot cycle through it.
    fn captured_slots(
        &self,
        snap: &WorkspaceSnapshot,
        id: Id,
    ) -> BTreeMap<String, lignin_sem::cfg::CapturedSlot> {
        let Some(&parent) = self.parents.get(&id) else {
            return BTreeMap::new();
        };
        let outer = self.plan(snap, parent).ssa(&snap.db);
        let Some((&site, _)) = outer
            .cfg
            .closures
            .iter()
            .find(|&(_, &body)| body == id.boundary)
        else {
            return BTreeMap::new();
        };
        outer.cfg.instructions[&site]
            .inputs
            .iter()
            .enumerate()
            .filter_map(|(index, root)| {
                let lignin_sem::Operand::Local(place) = root else {
                    return None;
                };
                let ty = outer
                    .type_name(outer.instructions[&site].inputs[index])
                    .map(str::to_owned);
                Some((
                    place.name.clone(),
                    lignin_sem::cfg::CapturedSlot { index, ty },
                ))
            })
            .collect()
    }

    fn plan(&self, snap: &WorkspaceSnapshot, id: Id) -> &Plan {
        let method = &self.methods[&id];
        method.plan.get_or_init(|| {
            let provider = snap.flow_settings.provider.as_deref();
            let mut bindings = Bindings {
                context: lignin_sem::CfgContext {
                    closures: method.context.closures.clone(),
                    captures: self.captured_slots(snap, id),
                    summarize_callbacks: true,
                    enclosing_functions: method.context.enclosing_functions.clone(),
                    value_calls: method.context.value_calls.clone(),
                    ..Default::default()
                },
                ..Default::default()
            };
            if let Some(p) = provider {
                p.bindings(id, &mut bindings);
            }
            let symbols = snap
                .vfs
                .entry(id.file)
                .and_then(|e| e.preprocessed.as_ref())
                .and_then(|view| view.symbols.as_ref());
            let mut statics = StaticBindings::default();
            let plan = self.bind_calls(snap, method, bindings.clone(), &mut statics);
            // Binding uses the full syntax so overload selection can see the
            // arguments. Lower the selected invocations before evaluating them.
            let mut changed = !statics.calls.is_empty()
                || !statics.members.is_empty()
                || !statics.groups.is_empty();
            bindings.context.static_members.extend(statics.members);
            for (origin, target) in statics.groups {
                bindings
                    .context
                    .method_groups
                    .insert(origin, self.methods[&target].signature.is_static);
                bindings.symbols.insert(origin, Symbol::Source(target));
            }
            // Namespace and type qualifiers are not runtime field accesses.
            // Keep the selected source symbol when removing a static receiver.
            for (origin, target) in statics.calls {
                bindings.context.static_calls.insert(origin);
                bindings.symbols.insert(origin, Symbol::Source(target));
            }
            for (&site, symbol) in &plan.bindings.symbols {
                let Some(symbols) = symbols else { break };
                if bindings.context.conditional_calls.contains_key(&site) {
                    continue;
                }
                let conditions = match symbol {
                    Symbol::Source(id) => self
                        .methods
                        .get(id)
                        .map(|m| &m.signature.conditional_symbols),
                    Symbol::External(_) => provider.and_then(|p| p.conditional_symbols(symbol)),
                };
                if let Some(conditions) = conditions
                    && !conditions.is_empty()
                    && conditions.is_disjoint(symbols)
                {
                    bindings.context.conditional_calls.insert(site, false);
                    changed = true;
                }
            }
            for (&site, &enabled) in &method.context.conditional_calls {
                if !plan.bindings.symbols.contains_key(&site)
                    && !bindings.context.conditional_calls.contains_key(&site)
                {
                    bindings.context.conditional_calls.insert(site, enabled);
                    bindings.context.static_calls.insert(site);
                    changed = true;
                }
            }
            if changed {
                self.bind_calls(snap, method, bindings, &mut StaticBindings::default())
            } else {
                plan
            }
        })
    }

    fn bind_calls(
        &self,
        snap: &WorkspaceSnapshot,
        method: &Method,
        mut bindings: Bindings,
        statics: &mut StaticBindings,
    ) -> Plan {
        let provider = snap.flow_settings.provider.as_deref();
        let ssa = boundary_ssa_query(
            &snap.db,
            method.block,
            method.signature.clone(),
            Arc::new(bindings.clone()),
        );
        let mut contracts = Calls::new();
        let mut targets = BTreeMap::new();
        let mut resolved = BTreeMap::new();
        let caller = identity(*method.block.file_id(&snap.db), ssa.cfg.boundary_id);
        for (&site, inst) in &ssa.instructions {
            if matches!(inst.op, Opcode::Capture | Opcode::MethodGroup) {
                let target = match inst.op {
                    Opcode::Capture => ssa
                        .cfg
                        .closures
                        .get(&site)
                        .map(|&body| identity(caller.file, body)),
                    _ => match ssa.symbol(site) {
                        Some(Symbol::Source(t)) => Some(*t),
                        _ => None,
                    },
                };
                if let Some(body) = target.filter(|id| self.methods.contains_key(id)) {
                    targets.insert(
                        site,
                        Dependency {
                            body,
                            arguments: None,
                        },
                    );
                }
                continue;
            }
            if (matches!(inst.op, Opcode::FieldAddr(_))
                || (inst.op == Opcode::Copy
                    && inst.target.is_none()
                    && inst
                        .inputs
                        .first()
                        .is_some_and(|&v| unbound_name(ssa, v).is_some())))
                && let Some(&origin) = ssa.cfg.node_to_local.get(&site)
                && !bindings.context.static_members.contains_key(&origin)
                && let Some(target) = match ssa.symbol(site) {
                    Some(Symbol::Source(t)) if self.methods.contains_key(t) => Some(*t),
                    None => self
                        .resolve(method.language, caller.file, ssa, site, &bindings)
                        .map(|p| p.0),
                    _ => None,
                }
            {
                statics.groups.insert(origin, target);
                continue;
            }
            if let Opcode::FieldAddr(name) = &inst.op
                && let Some(index) = self.sources.get(&method.language)
                && let Some(&origin) = ssa.cfg.node_to_local.get(&site)
                && ssa.symbol(site).is_none()
                && !bindings.context.static_members.contains_key(&origin)
                && let Some(qualifier) = source_qualifier(ssa, inst.inputs[0])
                && let Some(owner) = index.static_member(caller, &qualifier, name)
            {
                statics.members.insert(origin, owner);
            }
            if inst.op.arguments().is_none() {
                continue;
            }
            let Some(&origin) = ssa.cfg.node_to_local.get(&site) else {
                continue;
            };
            let (target, summary) = resolved.entry(origin).or_insert_with(|| {
                // The lexical resolver points at a declaration in the caller.
                // Summaries are indexed by the root of the nested body.
                let symbol = if let Some(&boundary) = ssa.cfg.local_calls.get(&site) {
                    bindings
                        .symbols
                        .get(&origin)
                        .cloned()
                        .or_else(|| provider.and_then(|p| p.bind(ssa, site)))
                        .or_else(|| {
                            Some(Symbol::Source(identity(
                                *method.block.file_id(&snap.db),
                                boundary,
                            )))
                        })
                } else {
                    ssa.symbol(site)
                        .cloned()
                        .or_else(|| provider.and_then(|p| p.bind(ssa, site)))
                };
                let source = match &symbol {
                    Some(Symbol::Source(t)) if self.methods.contains_key(t) => {
                        let sig = &self.methods[t].signature;
                        order(ssa, site, sig, |_, _| true).map(|indices| (*t, indices))
                    }
                    None if !bindings.context.static_calls.contains(&origin) => {
                        self.resolve(method.language, caller.file, ssa, site, &bindings)
                    }
                    _ => None,
                };
                if let Some((t, _)) = source {
                    if self.methods[&t].signature.is_static
                        && matches!(inst.op, Opcode::Call { receiver: true, .. })
                    {
                        statics.calls.insert(origin, t);
                    }
                    bindings.symbols.insert(origin, Symbol::Source(t));
                    let ty = &self.methods[&t].signature.return_type;
                    if !ty.is_empty() {
                        bindings.type_names.entry(origin).or_insert_with(|| {
                            self.sources
                                .get(&self.methods[&t].language)
                                .and_then(|index| index.qualified_type(t, ty))
                                .unwrap_or_else(|| ty.clone())
                        });
                    }
                    (source, None)
                } else if let Some(symbol) = symbol {
                    let summary = provider.and_then(|p| p.call_summary(&symbol, ssa, site));
                    bindings.symbols.insert(origin, symbol);
                    (None, summary)
                } else {
                    (None, None)
                }
            });
            if let Some((body, order)) = target {
                targets.insert(
                    site,
                    Dependency {
                        body: *body,
                        arguments: Some(order.clone()),
                    },
                );
            }
            if let Some(s) = summary {
                contracts.insert(site, s.clone());
            }
        }
        Plan {
            block: method.block,
            signature: method.signature.clone(),
            bindings: Arc::new(bindings),
            contracts,
            targets,
        }
    }

    fn resolve(
        &self,
        language: LanguageId,
        file: FileId,
        ssa: &SsaBody,
        site: Node,
        bindings: &Bindings,
    ) -> Option<(Id, ArgumentOrder)> {
        let inst = &ssa.instructions[&site];
        let qualifier;
        let (owner, name, require_static) = match &inst.op {
            Opcode::Copy => (
                ssa.signature.owner.as_str(),
                unbound_name(ssa, *inst.inputs.first()?)?,
                ssa.signature.is_static.then_some(true),
            ),
            Opcode::Call {
                name,
                receiver: false,
                ..
            } => (
                ssa.signature.owner.as_str(),
                name.as_str(),
                ssa.signature.is_static.then_some(true),
            ),
            Opcode::Call {
                name,
                receiver: true,
                ..
            }
            | Opcode::FieldAddr(name) => {
                let base = inst.inputs[0];
                if let Some(ty) = ssa.type_name(base).or_else(|| {
                    ssa.origin(ssa.canonical(base))
                        .and_then(|origin| bindings.type_names.get(&origin))
                        .map(String::as_str)
                }) {
                    (ty, name.as_str(), Some(false))
                } else {
                    qualifier = source_qualifier(ssa, base)?;
                    (qualifier.as_str(), name.as_str(), Some(true))
                }
            }
            Opcode::Alloc { ty, .. } => (ty.as_str(), ty.rsplit('.').next()?, Some(false)),
            _ => return None,
        };
        if owner.is_empty() || name.is_empty() {
            return None;
        }
        let simple = matches!(
            inst.op,
            Opcode::Copy
                | Opcode::Call {
                    receiver: false,
                    ..
                }
        );
        let caller = identity(file, ssa.cfg.boundary_id);
        let source = self.sources.get(&language);
        let owners = source.map_or_else(
            || vec![owner.to_owned()],
            |index| index.owners(caller, (!simple).then_some(owner), name),
        );
        let mut candidates = owners
            .into_iter()
            .filter_map(|ty| {
                let member = if matches!(inst.op, Opcode::Alloc { .. }) {
                    ty.rsplit('.').next()?
                } else {
                    name
                };
                let member = member.to_owned();
                self.names.get(&(language, ty, member))
            })
            .flatten()
            .filter_map(|&t| {
                let signature = &self.methods[&t].signature;
                if require_static.is_some_and(|required| required != signature.is_static)
                    || (simple && signature.owner != ssa.signature.owner && !signature.is_static)
                    || signature.constructor != matches!(inst.op, Opcode::Alloc { .. })
                {
                    return None;
                }
                let matches_type = |actual: &str, formal: &str| {
                    if actual == "[]" {
                        return formal.ends_with("[]");
                    }
                    let Some(index) = source else {
                        return actual == formal;
                    };
                    let actual_type = index.qualified_type(caller, actual);
                    let formal_type = index.qualified_type(t, formal);
                    actual_type.as_deref().unwrap_or(actual)
                        == formal_type.as_deref().unwrap_or(formal)
                };
                let order = if matches!(inst.op, Opcode::FieldAddr(_) | Opcode::Copy) {
                    ArgumentOrder::default()
                } else {
                    order(ssa, site, signature, matches_type)?
                };
                Some((t, order))
            });
        let result = candidates.next()?;
        if candidates.next().is_some() || self.methods[&result.0].signature.overridable {
            return None;
        }
        Some(result)
    }

    fn solve(&self, snap: &WorkspaceSnapshot, roots: impl IntoIterator<Item = Id>) {
        let mut stack = Vec::from_iter(roots);
        let mut edges = BTreeMap::new();
        while let Some(id) = stack.pop() {
            if self.methods[&id].analysis.get().is_some() || edges.contains_key(&id) {
                continue;
            }
            let children: BTreeSet<_> = self
                .plan(snap, id)
                .targets
                .values()
                .map(|t| t.body)
                .filter(|t| self.methods[t].analysis.get().is_none())
                .collect();
            stack.extend(children.iter().copied());
            edges.insert(id, children);
        }
        let nodes: Vec<_> = edges.keys().copied().collect();
        for group in crate::scc::components(&nodes, &edges) {
            let mut plans = BTreeMap::new();
            for &id in &group {
                let mut plan = self.plan(snap, id).clone();
                for (&site, target) in &plan.targets {
                    if group.binary_search(&target.body).is_err() {
                        let callee = self.methods[&target.body]
                            .analysis
                            .get()
                            .expect("callee precedes caller");
                        plan.contracts
                            .insert(site, target.contract(&callee.flow.summary));
                    }
                }
                plans.insert(id, plan);
            }
            let results = component_query(
                &snap.db,
                self.methods[&group[0]].block,
                Arc::new(plans),
                snap.flow_settings.config.clone(),
            );
            for (&id, analysis) in results.iter() {
                let _ = self.methods[&id].analysis.set(analysis.clone());
            }
        }
    }
}

fn unbound_name(ssa: &SsaBody, value: lignin_sem::ssa::ValueId) -> Option<&str> {
    let Definition::Entry(Slot::Local(p)) = ssa.definitions.get(&value)? else {
        return None;
    };
    (p.declaration.is_none()
        && p.temporary.is_none()
        && !ssa.parameters.contains(&value)
        && !ssa.bindings.context.captures.contains_key(&p.name))
    .then_some(&p.name)
}

/// Follow a dotted name only to an unbound name at entry. A parameter,
/// field, local or expression result cannot act as a namespace prefix.
fn source_qualifier(ssa: &SsaBody, mut base: lignin_sem::ssa::ValueId) -> Option<String> {
    let mut parts = Vec::new();
    loop {
        base = ssa.canonical(base);
        match &ssa.definitions[&base] {
            Definition::Entry(_) => {
                parts.push(unbound_name(ssa, base)?);
                parts.reverse();
                return Some(parts.join("."));
            }
            Definition::Instruction(load) if ssa.instructions[load].op == Opcode::Load => {
                let Definition::Instruction(address) =
                    ssa.definitions[&ssa.instructions[load].inputs[0]]
                else {
                    return None;
                };
                let addr = &ssa.instructions[&address];
                let Opcode::FieldAddr(member) = &addr.op else {
                    return None;
                };
                parts.push(member.as_str());
                base = addr.inputs[0];
            }
            _ => return None,
        }
    }
}

fn order(
    ssa: &SsaBody,
    site: Node,
    sig: &FunctionSignature,
    matches_type: impl Fn(&str, &str) -> bool,
) -> Option<ArgumentOrder> {
    let inst = &ssa.instructions[&site];
    let args = inst.op.arguments()?;
    let offset = usize::from(matches!(inst.op, Opcode::Call { receiver: true, .. }));
    let order = match ssa
        .bindings
        .argument_orders
        .get(&ssa.cfg.node_to_local[&site])
    {
        Some(mapping) => mapping.clone(),
        None => sig.argument_order(args)?,
    };
    if order.supplied.len() != args.len()
        || order.supplied.len() + order.defaults.len() != sig.parameters.len()
        || order.defaults.keys().any(|i| {
            order.supplied.contains_key(i)
                || sig
                    .parameters
                    .get(*i)
                    .is_none_or(|p| matches!(p.mode, ArgumentMode::Ref | ArgumentMode::Out))
        })
    {
        return None;
    }
    let mut used = vec![false; args.len()];
    for (&formal, &i) in &order.supplied {
        let p = sig.parameters.get(formal)?;
        if p.mode != args.get(i)?.mode || std::mem::replace(&mut used[i], true) {
            return None;
        }
        if let Some(ty) = ssa.type_name(inst.inputs[i + offset])
            && !ty.is_empty()
            && !p.ty.is_empty()
            && !matches_type(ty, &p.ty)
        {
            return None;
        }
    }
    Some(order)
}
