use super::state::{LiveSet, State};
use super::*;
use crate::{
    ArgumentMode, CfgEdgeKind,
    ssa::{Definition, Slot},
};
use std::collections::VecDeque;

#[derive(Default)]
struct Partition {
    paths: Vec<State>,
    sent: usize,
    merged: bool,
    changes: usize,
}

impl Partition {
    fn admit(&mut self, state: State, budget: usize, config: &FlowConfig) -> bool {
        if !self.merged && self.paths.contains(&state) {
            return false;
        }
        if !self.merged && self.paths.len() < budget.max(1) {
            self.paths.push(state);
            return true;
        }
        let mut changed = false;
        if !self.merged {
            self.merged = true;
            self.sent = self.sent.min(1);
            while self.paths.len() > 1 {
                let b = self.paths.pop().unwrap();
                changed |= self.paths[0].join(&b, false, config);
            }
        }
        changed |= self.paths[0].join(&state, self.changes >= config.widen_after, config);
        if changed {
            self.sent = 0;
            self.changes += 1;
        }
        changed
    }
}

/// Trace each SSA use back to its definition. Only splits, joins and exits
/// retain sets. Phi inputs are live on their own incoming edge.
fn live_values(body: &SsaBody, cut: &[bool]) -> Vec<Vec<ValueId>> {
    let mut live = vec![Vec::new(); cut.len()];
    let mut pred = vec![Vec::new(); cut.len()];
    for edge in &body.cfg.edges {
        pred[edge.to.0 as usize].push(edge.from);
    }
    let mut seen = vec![None; cut.len()];
    let mut work = Vec::new();
    for (&id, def) in &body.definitions {
        if matches!(def, Definition::Effect(_) | Definition::Entry(Slot::Memory)) {
            continue;
        }
        if let Some(uses) = body.uses.get(&id) {
            for u in uses {
                if let Some(p) = u.predecessor {
                    if !matches!(def,Definition::Instruction(n) if *n==p) {
                        work.push(p);
                    }
                } else {
                    work.push(u.node);
                }
            }
        }
        if body.outputs.values().any(|&v| v == id) {
            work.push(body.cfg.normal_exit);
        }
        while let Some(node) = work.pop() {
            let i = node.0 as usize;
            if seen[i] == Some(id) || matches!(def,Definition::Instruction(n) if *n==node) {
                continue;
            }
            seen[i] = Some(id);
            if cut[i] {
                live[i].push(id);
            }
            if !matches!(def,Definition::Phi(n) if *n==node) {
                work.extend_from_slice(&pred[i]);
            }
        }
    }
    live
}

/// Keep disjoint states at joins until the path budget is exhausted. After
/// merging a partition all further incoming states monotonically grow it.
/// Only joins need retained inputs. Straight-line transfers consume their state.
pub fn analyze(body: &SsaBody, calls: &Calls, config: &FlowConfig) -> FlowResult {
    solve(body, calls, config, false)
}

/// Diagnose independent uses even after an earlier null fault. A dereference
/// in this query is an observation, not an assertion that it succeeded.
/// Explicit branch predicates and call preconditions still constrain paths.
/// Its summary is for propagation within this query only. Do not mix it
/// with executable summaries (e.g. resource transfer on exceptional exits).
pub fn analyze_null_diagnostics(body: &SsaBody, calls: &Calls, config: &FlowConfig) -> FlowResult {
    solve(body, calls, config, true)
}

fn solve(
    body: &SsaBody,
    calls: &Calls,
    config: &FlowConfig,
    continue_after_null: bool,
) -> FlowResult {
    let mut contracts = std::borrow::Cow::Borrowed(calls);
    if !body.bindings.ownership.is_empty() {
        for (&id, instruction) in &body.instructions {
            if instruction.op.arguments().is_none() {
                continue;
            }
            if let Some(contract) = body
                .cfg
                .node_to_local
                .get(&id)
                .and_then(|origin| body.bindings.ownership.get(origin))
            {
                let call = contracts
                    .to_mut()
                    .entry(id)
                    .or_insert_with(|| FunctionSummary {
                        unknown_effects: true,
                        ..Default::default()
                    });
                call.returns_owned |= contract.returns_owned;
                call.releases.extend(&contract.releases);
            }
        }
    }
    let mut engine = Engine {
        continue_after_null,
        body,
        calls: &contracts,
        config,
        result: FlowResult::default(),
    };
    let cfg = &body.cfg;
    let branches: BTreeMap<_, _> = cfg
        .branch_edges
        .iter()
        .map(|b| ((b.from, b.to), b.kind))
        .collect();
    let mut succ = vec![Vec::new(); cfg.node_count];
    let mut degree = vec![0; cfg.node_count];
    for e in &cfg.edges {
        succ[e.from.0 as usize].push((
            e.to,
            e.kind == CfgEdgeKind::Exceptional,
            branches.get(&(e.from, e.to)).copied(),
        ));
        degree[e.to.0 as usize] += 1;
    }
    let cuts: Vec<_> = (0..cfg.node_count)
        .map(|i| {
            degree[i] > 1
                || succ[i]
                    .iter()
                    .filter(|(to, _, _)| Some(*to) != cfg.exception_exit)
                    .count()
                    > 1
                || Node(i as u32) == cfg.normal_exit
        })
        .collect();
    let live = live_values(body, &cuts);
    let mut marks = LiveSet::new(body);
    let initial = State::entry(body, config);
    engine.result.values = initial
        .values
        .iter()
        .map(|(&id, v)| (id, (**v).clone()))
        .collect();
    let mut work = VecDeque::from([(cfg.entry, initial)]);
    let mut joins: BTreeMap<Node, Partition> = BTreeMap::new();
    let mut normal = Vec::new();
    let mut thrown = Vec::new();
    // Drain straight-line paths first. Schedule each join once, after its
    // forward predecessors, so a cascade of updates propagates only the
    // current partition. Loop backedges reschedule their header as needed.
    let mut pending = BTreeSet::new();
    loop {
        if work.is_empty() {
            let Some((_, node)) = pending.pop_first() else {
                break;
            };
            let join = joins.get_mut(&node).unwrap();
            work.extend(join.paths[join.sent..].iter().cloned().map(|s| (node, s)));
            join.sent = join.paths.len();
        }
        let Some((node, mut state)) = work.pop_front() else {
            continue;
        };
        engine.result.reachable.insert(node);
        if node == cfg.normal_exit || Some(node) == cfg.exception_exit {
            engine.obligations(&state, node);
            if node == cfg.normal_exit {
                normal.push(state);
            } else {
                thrown.push(state);
            }
            continue;
        }
        let successors = &succ[node.0 as usize];
        for (index, &(next, exception, branch)) in successors.iter().enumerate() {
            let escaping = Some(next) == cfg.exception_exit;
            let has_normal =
                exception && successors.iter().any(|&(_, exceptional, _)| !exceptional);
            if has_normal && engine.infallible(&state, node) {
                continue;
            }
            // An unbound call has no exported machine events. Its normal
            // transfer already records possible accesses and input facts.
            let unwind_only = has_normal
                && escaping
                && !body.phis.contains_key(&next)
                && engine.contract(node).is_none()
                && matches!(
                    body.instructions.get(&node).map(|i| &i.op),
                    Some(crate::Opcode::Call { .. } | crate::Opcode::Alloc { .. })
                );
            let mut out = if unwind_only {
                state.unwind_effects()
            } else if index + 1 == successors.len() {
                std::mem::take(&mut state)
            } else if escaping && exception {
                state.unwind_input(body, node)
            } else {
                state.clone()
            };
            if !unwind_only && !engine.step(&mut out, node, exception, branch) {
                continue;
            }
            engine.result.feasible_edges.insert((node, next));
            out.enter(body, next, node);
            if let Some(phis) = body.phis.get(&next) {
                for phi in phis.iter().filter(|p| p.slot != Slot::Memory) {
                    engine
                        .result
                        .observe_value(phi.result, &out.get(phi.result));
                }
            }
            if escaping {
                out = out.into_unwind_effects();
            } else if cuts[next.0 as usize] {
                out.retain_live(body, &live[next.0 as usize], &mut marks);
            }
            if degree[next.0 as usize] > 1 || next == cfg.entry {
                let back = cfg.dominates(next, node);
                if back && !cfg.pdom_intervals.contains_key(&next) {
                    engine.obligations(&out, node);
                }
                let join = joins.entry(next).or_default();
                let budget = if back {
                    config.path_budget.min(config.widen_after.max(1))
                } else {
                    config.path_budget
                };
                if join.admit(out, budget, config) {
                    pending.insert((cfg.rpo[next.0 as usize], next));
                }
                if join.merged {
                    engine.result.merged_at.insert(next);
                }
            } else {
                work.push_back((next, out));
            }
        }
    }
    infer(&mut engine.result.summary, body, &normal, &thrown);
    engine.result
}

fn unanimous<T: Eq>(mut it: impl Iterator<Item = T>) -> Option<T> {
    let first = it.next()?;
    it.all(|x| x == first).then_some(first)
}

fn infer(summary: &mut FunctionSummary, body: &SsaBody, normal: &[State], thrown: &[State]) {
    summary.is_static = body.signature.is_static;
    summary.never_returns = normal.is_empty();
    summary.no_throw = thrown.is_empty();
    for (target, loc) in std::iter::once((Target::Receiver, AbstractLoc::Receiver))
        .chain((0..body.parameters.len()).map(|i| (Target::Argument(i), AbstractLoc::Parameter(i))))
    {
        let key = (loc, OWNERSHIP.to_owned());
        let guaranteed = |exits: &[State], status: &str| {
            // A null argument carries no ownership. Only paths on which
            // the incoming object can exist constrain its disposition.
            // Still require a witness: a dead exit proves no effects.
            let mut observed = false;
            for state in exits {
                if let Target::Argument(i) = target
                    && state.get(body.parameters[i]).nullness == Nullness::Null
                {
                    continue;
                }
                if !state
                    .machines
                    .get(&key)
                    .is_some_and(|states| states.len() == 1 && states.contains(status))
                {
                    return false;
                }
                observed = true;
            }
            observed
        };
        match (
            guaranteed(normal, "released"),
            guaranteed(thrown, "released"),
        ) {
            (true, true) => {
                summary.releases.insert(target);
            }
            (true, false) => {
                summary.releases_on_return.insert(target);
            }
            (false, true) => {
                summary.releases_on_throw.insert(target);
            }
            _ => {}
        }
    }
    if normal.is_empty() {
        return;
    }
    summary.fresh_result = normal.iter().all(|s| s.fresh_result().is_some());
    summary.stores = normal[0].stores(summary.fresh_result);
    summary.captures = normal[0].captured.clone();
    for state in &normal[1..] {
        if !summary.stores.is_empty() {
            let stores = state.stores(summary.fresh_result);
            summary.stores.retain(|store| stores.contains(store));
        }
        summary.captures.retain(|t| state.captured.contains(t));
    }
    // Only effects shared by every completing path escape the body. A
    // common prefix of all exceptional paths also holds on failed calls.
    if let Some(Some(trace)) = unanimous(normal.iter().map(|s| s.events.as_ref())) {
        summary.events = trace.clone();
        if !thrown.is_empty() {
            for (i, event) in summary.events.iter_mut().enumerate() {
                event.on_attempt = thrown.iter().all(|s| {
                    s.events
                        .as_ref()
                        .is_some_and(|v| v.starts_with(&trace[..=i]))
                });
            }
        }
    }
    let mut subjects = BTreeMap::new();
    let mut conditions = BTreeSet::from([Target::Result]);
    for (i, &id) in body.parameters.iter().enumerate() {
        let t = Target::Argument(i);
        subjects.insert(t, body.outputs.get(&i).copied().unwrap_or(id));
        if body.signature.parameters[i].mode != ArgumentMode::Out {
            conditions.insert(t);
            if !thrown.is_empty()
                && normal
                    .iter()
                    .all(|s| s.get(id).nullness == Nullness::NonNull)
            {
                summary.throws_if_null.insert(t);
            }
            if let Some(Some(truth)) = unanimous(normal.iter().map(|s| s.get(id).truth)) {
                summary.requires_truth.insert(t, truth);
            }
        }
    }
    for (&t, &value) in &subjects {
        if let Some(n) = unanimous(normal.iter().map(|s| s.get(value).nullness))
            && n != Nullness::Maybe
        {
            summary.ensures.insert(t, n);
        }
    }
    let returned: Vec<_> = normal.iter().filter_map(|s| s.returned.as_ref()).collect();
    if returned.len() == normal.len() {
        summary.return_null = unanimous(returned.iter().map(|v| v.nullness)).unwrap_or_default();
        summary.return_truth = unanimous(returned.iter().map(|v| v.truth)).flatten();
        summary.returns_owned = normal.iter().all(|s| s.returned_owned);
        summary.return_alias = unanimous(returned.iter().map(|v| match v.points_to.first() {
            Some(AbstractLoc::Parameter(i)) if v.points_to.len() == 1 => Some(Target::Argument(*i)),
            Some(AbstractLoc::Receiver) if v.points_to.len() == 1 => Some(Target::Receiver),
            _ => None,
        }))
        .flatten();
        for v in returned {
            summary.taint_from.extend(&v.dependencies);
            if v.dependencies.is_empty() {
                summary.taint_source |= v.taint;
            }
        }
    }
    for condition in conditions {
        for truth in [false, true] {
            let mut candidates = Vec::new();
            for state in normal {
                let test = match condition {
                    Target::Result => state.returned.as_ref().and_then(|v| v.symbol),
                    Target::Argument(i) => Some(body.parameters[i]),
                    _ => None,
                };
                let Some(test) = test else {
                    continue;
                };
                let mut s = state.clone();
                if s.assume(test, truth) {
                    candidates.push(s);
                }
            }
            if candidates.is_empty() {
                continue;
            }
            for (&subject, &id) in &subjects {
                if condition == subject || summary.ensures.contains_key(&subject) {
                    continue;
                }
                if let Some(n) = unanimous(candidates.iter().map(|s| s.get(id).nullness))
                    && n != Nullness::Maybe
                {
                    summary.conditions.insert(Conditional {
                        condition,
                        truth,
                        subject,
                        nullness: n,
                    });
                }
            }
            if condition != Target::Result
                && summary.return_null == Nullness::Maybe
                && let Some(Some(n)) = unanimous(
                    candidates
                        .iter()
                        .map(|s| s.returned.as_ref().map(|v| v.nullness)),
                )
                && n != Nullness::Maybe
            {
                summary.conditions.insert(Conditional {
                    condition,
                    truth,
                    subject: Target::Result,
                    nullness: n,
                });
            }
        }
    }
}
