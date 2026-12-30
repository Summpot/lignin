//! Relate language-provided resource events to nodes in the current control-flow graph.
use super::fact::{
    CanonicalPredicateSet, SessionAgnosticFactSink, SessionAgnosticRow, SessionAgnosticValue,
    cfg_node_value, pred_key,
};
use lignin_base::NodeId;
use lignin_sem::{BodyCfg, CfgBranchKind};
use lignin_syntax::{DecodedSlot, GreenSubtree, LocalAstIdMap};
use smallvec::smallvec;
use std::collections::BTreeMap;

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
    pub rule: TokenRule,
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
        let rule = self.rule;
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

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_base::BoundaryId;
    use lignin_sem::{
        CfgBuilder, CfgInstruction, Opcode, Operand,
        flow::{ExternalSummaryProvider, FunctionSummary, Target},
        ssa::Symbol,
    };
    use lignin_syntax::{HostRuntime, SyntaxNode, TreeSink, TreeSinkConfig};
    use std::collections::BTreeSet;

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
        let value = builder.invoke(open, None, "f".into(), vec![]);
        builder.assign(assignment, target.clone(), value);
        builder.protect(None, move |b| {
            b.invoke(
                release,
                Some(Operand::Local(target.clone())),
                "f".into(),
                vec![],
            );
        });
        builder.fallible(
            &root,
            CfgInstruction::new(Opcode::Await, [Operand::Unknown]),
        );
        let mut ssa = builder.finish(BoundaryId::ROOT).into_ssa();
        ssa.bindings
            .symbols
            .insert(open_id, Symbol::External("a".into()));
        ssa.bindings
            .symbols
            .insert(release_id, Symbol::External("b".into()));
        let acquired = pred_key("flow_acquire", 2);
        let closed = pred_key("flow_release", 2);
        let active = CanonicalPredicateSet(BTreeSet::from([acquired, closed]));
        let mut sink = SessionAgnosticFactSink::default();
        #[derive(Default)]
        struct Contracts(std::sync::Mutex<BTreeSet<Symbol>>);
        impl ExternalSummaryProvider for Contracts {
            fn summary(&self, symbol: &Symbol) -> Option<FunctionSummary> {
                assert!(self.0.lock().unwrap().insert(symbol.clone()));
                let mut summary = FunctionSummary::default();
                if symbol == &Symbol::External("a".into()) {
                    summary.returns_owned = true;
                } else {
                    summary.releases.insert(Target::Receiver);
                }
                Some(summary)
            }
        }
        let calls = ssa.external_calls(&Contracts::default());
        let result = ssa.analyze(&calls);
        crate::project_flow_facts(&ssa, &result, &active, &mut sink);
        let facts = sink.finalize();
        assert_eq!(facts[&acquired].rows.len(), 1);
        assert_eq!(facts[&closed].rows.len(), 2);
        let resource = &facts[&acquired].rows.values()[1];
        assert!(facts[&closed].rows.iter().all(|row| row[1] == *resource));
    }
}
