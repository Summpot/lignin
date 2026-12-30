//! Relate language-provided resource events to nodes in the current control-flow graph.
use super::fact::{
    CanonicalPredicateSet, SessionAgnosticFactSink, SessionAgnosticRow, SessionAgnosticValue,
    cfg_node_value, pred_key,
};
use lignin_base::{LocalNodeIndex, NodeId};
use lignin_sem::{BodyCfg, CfgBranchKind, CfgCondition, CfgInstruction, CfgNodeId, CfgPlace};
use lignin_syntax::{DecodedSlot, GreenSubtree, LocalAstIdMap};
use smallvec::smallvec;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Statement {
    Branch,
    Scoped,
    Return,
    Other,
}

pub enum Event<'a> {
    Acquire {
        name: &'a str,
        error: Option<&'a str>,
    },
    Failed {
        error: &'a str,
        on_true: bool,
    },
    Close(&'a str),
    Escape(&'a str),
}

pub type TokenRule = for<'a> fn(Statement, &[&'a str], &mut dyn FnMut(Event<'a>));

#[derive(Clone, Copy, Debug)]
pub enum ResourceRule {
    Tokens(TokenRule),
    /// Ownership guaranteed by the language, without inferring any API contracts.
    Instructions,
}

/// Effects supplied by a project resolver for a particular bound call or constructor.
/// A release attempt discharges the obligation even if the release itself throws.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResourceEffect {
    #[default]
    Unknown,
    OwnedResult,
    ReleaseReceiver,
    TakeArgument(usize),
}

/// Languages can opt into these forms of direct handle transfer.
pub fn returned_names<'a>(
    tokens: &[&'a str],
    prefixes: &[&str],
    suffixes: &[&str],
    emit: &mut dyn FnMut(Event<'a>),
) {
    for (i, &token) in tokens.iter().enumerate().skip(1) {
        if prefixes.contains(&tokens[i - 1])
            && !tokens
                .get(i + 1)
                .is_some_and(|next| suffixes.contains(next))
        {
            emit(Event::Escape(token));
        }
    }
}

pub fn stored_name<'a>(lhs: &[&str], mut rhs: &[&'a str], separator: &str) -> Option<&'a str> {
    let [receiver @ .., op, member] = lhs else {
        return None;
    };
    if *op != separator || receiver.is_empty() || member.is_empty() || receiver.contains(&",") {
        return None;
    }
    while let ["(", inner @ .., ")"] = rhs {
        rhs = inner;
    }
    match rhs {
        [binding] => Some(binding),
        _ => None,
    }
}

pub struct ResourceProjection<'a> {
    pub syntax: &'a dyn lignin_std::SyntaxDriver,
    pub kinds: &'a lignin_sem::CfgSyntaxKinds,
    pub rule: ResourceRule,
}

impl ResourceProjection<'_> {
    /// Project common file ownership operations. Tokens exclude comments and layout markers.
    /// An acquisition's identity is its statement, so reusing a variable never merges openings.
    pub fn project(
        &self,
        cfg: &BodyCfg,
        tree: &GreenSubtree,
        ids: &LocalAstIdMap,
        active: &CanonicalPredicateSet,
        out: &mut SessionAgnosticFactSink,
    ) {
        let (syntax, kinds) = (self.syntax, self.kinds);
        let [open, close, escape, failed] =
            ["acquire_ok", "closes_res", "escapes_res", "acquire_failed"].map(|p| pred_key(p, 2));
        if ![open, close, escape, failed]
            .iter()
            .any(|k| active.contains(*k))
        {
            return;
        }
        let ResourceRule::Tokens(rule) = self.rule else {
            project_instruction_resources(cfg, active, out, |_, _| ResourceEffect::Unknown);
            return;
        };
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
            let statement = if branch {
                Statement::Branch
            } else if scoped {
                Statement::Scoped
            } else if ret {
                Statement::Return
            } else {
                Statement::Other
            };
            rule(statement, &tokens, &mut |event| match event {
                Event::Acquire { name, error } => {
                    resources.insert(name, local);
                    if let Some(error) = error {
                        errors.insert(error, local);
                    }
                    emit(open, here.clone(), here.clone());
                }
                Event::Failed { error, on_true } => {
                    if let Some(&res) = errors.get(error)
                        && let Some(&dest) = branches.get(&(cid, on_true))
                    {
                        emit(
                            failed,
                            cfg_node_value(cfg, dest),
                            SessionAgnosticValue::LocalNode(res),
                        );
                    }
                }
                Event::Close(name) | Event::Escape(name) => {
                    if let Some(&res) = resources.get(name) {
                        let key = if matches!(event, Event::Close(_)) {
                            close
                        } else {
                            escape
                        };
                        emit(key, here.clone(), SessionAgnosticValue::LocalNode(res));
                    }
                }
            });
        }
    }
}

/// Project intrinsic scope cleanups and the caller's resolved API contracts.
/// The resolver receives the call's body-local syntax ID and its instruction.
pub fn project_instruction_resources(
    cfg: &BodyCfg,
    active: &CanonicalPredicateSet,
    out: &mut SessionAgnosticFactSink,
    mut resolve: impl FnMut(LocalNodeIndex, &CfgInstruction) -> ResourceEffect,
) {
    use CfgInstruction as Op;
    let [open, close, escape, failed] =
        ["acquire_ok", "closes_res", "escapes_res", "acquire_failed"].map(|p| pred_key(p, 2));
    if ![open, close, escape, failed]
        .iter()
        .any(|k| active.contains(*k))
    {
        return;
    }
    let contracts = CallContracts::collect(cfg, &mut resolve);
    let mut successors = Vec::new();
    for (&site, op) in &cfg.instructions {
        let Some(&origin) = cfg.node_to_local.get(&site) else {
            continue;
        };
        let Some(target) = contracts.acquisition(origin, op) else {
            continue;
        };
        // Several executions of a finally clause have one diagnostic location.
        let resource = SessionAgnosticValue::LocalNode(origin);
        if active.contains(open) {
            out.push(
                open,
                SessionAgnosticRow(smallvec![resource.clone(), cfg_node_value(cfg, site)]),
            );
        }
        if ![close, escape, failed].iter().any(|k| active.contains(*k)) {
            continue;
        }
        if successors.is_empty() {
            successors.resize_with(cfg.node_count, Vec::new);
            for edge in &cfg.edges {
                successors[edge.from.0 as usize].push(edge.to);
            }
        }
        let aliases = must_aliases(cfg, &successors, site, target);
        let mut emit = |key, id| {
            if active.contains(key) {
                out.push(
                    key,
                    SessionAgnosticRow(smallvec![cfg_node_value(cfg, id), resource.clone()]),
                );
            }
        };
        for (&id, places) in &aliases {
            match cfg.instructions.get(&id) {
                Some(Op::DisposeResource { target, .. }) if places.contains(target) => {
                    emit(close, id)
                }
                Some(Op::Store {
                    source: Some(p), ..
                }) if places.contains(p) => emit(escape, id),
                Some(Op::ReturnCompleted { pending })
                    if let Some(Op::Return {
                        source: Some(p), ..
                    }) = cfg.instructions.get(pending)
                        && aliases
                            .get(pending)
                            .is_some_and(|before| before.contains(p)) =>
                {
                    // A cleanup can overwrite the local or cancel the return entirely.
                    emit(escape, id)
                }
                Some(Op::Invoke {
                    receiver: Some(p), ..
                }) if places.contains(p)
                    && contracts.effect(cfg, id) == ResourceEffect::ReleaseReceiver =>
                {
                    emit(close, id)
                }
                Some(Op::CallReturned { call })
                    if let Some(p) = contracts.taken_argument(cfg, *call)
                        && places.contains(p) =>
                {
                    emit(escape, id)
                }
                Some(Op::Condition(test)) => {
                    let (p, absent) = match test {
                        CfgCondition::HasValue(p) | CfgCondition::NotNull(p) => {
                            (p, CfgBranchKind::False)
                        }
                        CfgCondition::IsNull(p) => (p, CfgBranchKind::True),
                        _ => continue,
                    };
                    if places.contains(p)
                        && let Some(edge) = cfg
                            .branch_edges
                            .iter()
                            .find(|e| e.from == id && e.kind == absent)
                    {
                        emit(failed, edge.to);
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct CallContracts {
    effects: BTreeMap<LocalNodeIndex, ResourceEffect>,
    scoped: BTreeSet<LocalNodeIndex>,
}

impl CallContracts {
    fn collect(
        cfg: &BodyCfg,
        resolve: &mut impl FnMut(LocalNodeIndex, &CfgInstruction) -> ResourceEffect,
    ) -> Self {
        use CfgInstruction as Op;
        let mut contracts = Self::default();
        for (id, op) in &cfg.instructions {
            let Some(&origin) = cfg.node_to_local.get(id) else {
                continue;
            };
            match op {
                Op::AcquireResource { .. } => {
                    contracts.scoped.insert(origin);
                }
                Op::ConstructInstance { .. } | Op::Invoke { .. } => {
                    contracts
                        .effects
                        .entry(origin)
                        .or_insert_with(|| resolve(origin, op));
                }
                _ => {}
            }
        }
        contracts
    }

    fn effect(&self, cfg: &BodyCfg, id: CfgNodeId) -> ResourceEffect {
        cfg.node_to_local
            .get(&id)
            .and_then(|i| self.effects.get(i))
            .copied()
            .unwrap_or_default()
    }

    fn acquisition<'a>(
        &self,
        origin: LocalNodeIndex,
        op: &'a CfgInstruction,
    ) -> Option<&'a CfgPlace> {
        use CfgInstruction as Op;
        match op {
            Op::AcquireResource { target } => Some(target),
            // Intrinsic registration and the corresponding assignment refer to one resource.
            Op::Assign {
                target,
                value: Some(value),
                ..
            } if !self.scoped.contains(&origin)
                && self.effects.get(value) == Some(&ResourceEffect::OwnedResult) =>
            {
                Some(target)
            }
            _ => None,
        }
    }

    fn taken_argument<'a>(&self, cfg: &'a BodyCfg, call: CfgNodeId) -> Option<&'a CfgPlace> {
        use CfgInstruction as Op;
        let ResourceEffect::TakeArgument(index) = self.effect(cfg, call) else {
            return None;
        };
        let (Op::Invoke { arguments, .. } | Op::ConstructInstance { arguments, .. }) =
            cfg.instructions.get(&call)?
        else {
            return None;
        };
        arguments.get(index)?.place.as_ref()
    }
}

/// A copy is conclusive only if it denotes the resource on every incoming path
/// from this acquisition. The first store establishes the alias instead of killing it.
fn must_aliases<'a>(
    cfg: &'a BodyCfg,
    successors: &[Vec<CfgNodeId>],
    site: CfgNodeId,
    target: &'a CfgPlace,
) -> BTreeMap<CfgNodeId, BTreeSet<&'a CfgPlace>> {
    use CfgInstruction as Op;
    let mut aliases = BTreeMap::from([(site, BTreeSet::from([target]))]);
    let mut pending = vec![site];
    while let Some(id) = pending.pop() {
        let mut after = aliases[&id].clone();
        match cfg.instructions.get(&id) {
            Some(Op::Assign { target, source, .. }) if id != site => {
                if source.as_ref().is_some_and(|s| after.contains(s)) {
                    after.insert(target);
                } else {
                    after.remove(target);
                }
            }
            Some(Op::WriteBack { target, .. }) => {
                after.remove(target);
            }
            _ => {}
        }
        for &next in &successors[id.0 as usize] {
            if next == site {
                continue;
            }
            if let Some(old) = aliases.get_mut(&next) {
                let len = old.len();
                old.retain(|p| after.contains(p));
                if len == old.len() {
                    continue;
                }
            } else {
                aliases.insert(next, after.clone());
            }
            pending.push(next);
        }
    }
    aliases
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_base::BoundaryId;
    use lignin_sem::CfgBuilder;
    use lignin_syntax::{HostRuntime, SyntaxNode, TreeSink, TreeSinkConfig};

    #[test]
    fn contracts_bind_once_per_syntax_and_apply_to_every_cleanup_continuation() {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        for kind in 2..=4 {
            rt.start_node(kind, false, 0);
            rt.finish_node();
        }
        rt.finish_node();
        let tree = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let root = SyntaxNode::new_root(tree.subtree.clone());
        let nodes = root.children(|_| None);
        let [open, assignment, release] = nodes.as_slice() else {
            unreachable!()
        };
        let mut builder = CfgBuilder::new(&tree.subtree, &tree.ast_ids);
        let open_id = builder.local(open).unwrap();
        let release_id = builder.local(release).unwrap();
        let target = builder.declare(assignment, "x".into());
        builder.invoke(open, None, "f".into(), vec![]);
        builder.emit(
            assignment,
            CfgInstruction::Assign {
                target: target.clone(),
                value: Some(open_id),
                source: None,
            },
        );
        builder.protect(None, move |b| {
            b.invoke(release, Some(target.clone()), "f".into(), vec![])
        });
        builder.fallible(&root, CfgInstruction::Await);
        let cfg = builder.finish(BoundaryId::ROOT);
        let acquired = pred_key("acquire_ok", 2);
        let closed = pred_key("closes_res", 2);
        let active = CanonicalPredicateSet(BTreeSet::from([acquired, closed]));
        let mut sink = SessionAgnosticFactSink::default();
        let mut resolved = BTreeSet::new();
        project_instruction_resources(&cfg, &active, &mut sink, |site, _| {
            assert!(resolved.insert(site));
            if site == open_id {
                ResourceEffect::OwnedResult
            } else {
                assert_eq!(site, release_id);
                ResourceEffect::ReleaseReceiver
            }
        });
        let facts = sink.finalize();
        assert_eq!(facts[&acquired].rows.len(), 1);
        assert_eq!(facts[&closed].rows.len(), 2);
        let resource = &facts[&acquired].rows.values()[0];
        assert!(facts[&closed].rows.iter().all(|row| row[1] == *resource));
    }
}
