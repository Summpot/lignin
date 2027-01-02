//! Body-scoped SSA, data-flow and summary relations. Value identities occupy
//! a disjoint range from syntax and synthetic CFG nodes within each boundary.

use crate::fact::{
    CanonicalPredicateSet, SessionAgnosticFactSink, SessionAgnosticRow, SessionAgnosticValue as F,
    cfg_node_value, pred_key,
};
use lignin_base::{CanonicalPredicateKey, LocalNodeIndex};
use lignin_sem::{
    Constant, Opcode as Op,
    flow::{AbstractLoc, FlowResult, Member, Nullness, OWNERSHIP, Target},
    ssa::{SsaBody, Symbol, ValueId},
};
use smallvec::smallvec;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

const RELATIONS: &[(&str, u16)] = &[
    ("ssa_op", 2),
    ("ssa_result", 2),
    ("ssa_operand", 3),
    ("ssa_phi", 3),
    ("ssa_def_use", 2),
    ("ssa_flow", 2),
    ("ssa_memory", 3),
    ("ssa_parameter", 3),
    ("ssa_member", 2),
    ("ssa_call", 2),
    ("ssa_type", 2),
    ("ssa_target", 2),
    ("ssa_constant", 3),
    ("flow_reachable", 1),
    ("flow_edge", 2),
    ("flow_value", 2),
    ("flow_deref", 2),
    ("flow_null", 3),
    ("flow_range", 4),
    ("flow_taint", 3),
    ("flow_points_to", 3),
    ("flow_uninitialized", 1),
    ("flow_state", 4),
    ("flow_violation", 4),
    ("flow_obligation", 4),
    ("flow_acquire", 2),
    ("flow_release", 2),
    ("flow_escape", 2),
    ("flow_leak", 2),
    ("summary_return", 2),
    ("summary_effect", 3),
    ("summary_access", 4),
    ("summary_segment", 4),
    ("summary_index", 5),
    ("summary_event", 4),
    ("summary_ensures", 3),
    ("summary_condition", 5),
];

pub(crate) fn is_flow_name(name: &str) -> bool {
    (name.starts_with("ssa_") || name.starts_with("summary_") || name.starts_with("flow_"))
        && RELATIONS.iter().any(|(n, _)| *n == name)
}

pub fn is_flow_predicate(key: CanonicalPredicateKey) -> bool {
    static KEYS: LazyLock<BTreeSet<CanonicalPredicateKey>> =
        LazyLock::new(|| RELATIONS.iter().map(|&(n, a)| pred_key(n, a)).collect());
    KEYS.contains(&key)
}

fn value(id: ValueId) -> F {
    F::LocalNode(LocalNodeIndex(0x4000_0000 | id.0))
}
fn text(t: &str) -> F {
    F::Str(t.into())
}
fn nullness(n: Nullness) -> F {
    text(match n {
        Nullness::NonNull => "NonNull",
        Nullness::Null => "Null",
        Nullness::Maybe => "Maybe",
    })
}
fn target(t: Target) -> F {
    match t {
        Target::Receiver => text("receiver"),
        Target::Global => text("global"),
        Target::Result => text("result"),
        Target::Argument(i) => F::Int(i as i64),
        Target::Capture(i) => text(&format!("capture:{i}")),
    }
}

fn symbol(s: &Symbol) -> F {
    match s {
        Symbol::Source(id) => F::CanonicalAst(*id),
        Symbol::External(key) => text(key),
    }
}
fn constant(c: &Constant) -> (&'static str, F) {
    match c {
        Constant::Null => ("Null", text("null")),
        Constant::Bool(b) => ("Bool", F::Int(i64::from(*b))),
        Constant::Int(i) => ("Int", F::Int(*i)),
        Constant::Text(s) => ("Text", text(s)),
        Constant::Other(s) => ("Other", text(s)),
    }
}

fn opcode(op: &Op) -> &'static str {
    match op {
        Op::Const(_) => "Const",
        Op::Copy => "Copy",
        Op::Receiver => "Receiver",
        Op::TypeReference(_) => "TypeReference",
        Op::CaughtException => "CaughtException",
        Op::Interpolate => "Interpolate",
        Op::Unary(_) => "Unary",
        Op::Binary(_) => "Binary",
        Op::Cast { .. } => "Cast",
        Op::TypeTest(_) => "TypeTest",
        Op::Tuple(_) => "Tuple",
        Op::TupleElement(_) => "TupleElement",
        Op::FieldAddr(_) => "FieldAddr",
        Op::IndexAddr => "IndexAddr",
        Op::Reference(_) => "Reference",
        Op::RefRead(_) => "RefRead",
        Op::RefStore => "RefStore",
        Op::RefWriteBack => "RefWriteBack",
        Op::Load => "Load",
        Op::Store => "Store",
        Op::Call { .. } => "Call",
        Op::Alloc { .. } => "Alloc",
        Op::CallResult => "CallResult",
        Op::WriteBack(_) => "WriteBack",
        Op::Capture => "Capture",
        Op::MethodGroup => "MethodGroup",
        Op::CallbackTargets { .. } => "CallbackTargets",
        Op::CallbackWrite { .. } => "CallbackWrite",
        Op::CallbackTarget(_) => "CallbackTarget",
        Op::MonitorEnter => "MonitorEnter",
        Op::MonitorExit => "MonitorExit",
        Op::IterationStart { .. } => "IterationStart",
        Op::IterationNext { .. } => "IterationNext",
        Op::IterationValue => "IterationValue",
        Op::IterationEnd { .. } => "IterationEnd",
        Op::ScopeEnter => "ScopeEnter",
        Op::Cleanup { .. } => "Cleanup",
        Op::Await => "Await",
        Op::Branch => "Branch",
        Op::Switch => "Switch",
        Op::Return => "Return",
        Op::ReturnCompleted => "ReturnCompleted",
        Op::Throw => "Throw",
        Op::Unknown => "Unknown",
    }
}

/// Report a directly assigned result at its binding. Keep the allocation
/// site for temporaries, unbound results and ambiguous uses.
fn leak_origin(ssa: &SsaBody, allocation: ValueId) -> Option<LocalNodeIndex> {
    let sole_use = |value| {
        let [usage] = ssa.uses.get(&value)?.as_slice() else {
            return None;
        };
        Some((usage.result, ssa.instructions.get(&usage.node)?))
    };
    if let Some((result, call)) = sole_use(allocation)
        && call.op == Op::CallResult
        && let Some((binding, copy)) = sole_use(result)
        && copy.op == Op::Copy
        && copy.target.as_ref().is_some_and(|p| p.temporary.is_none())
        && let Some(origin) = ssa.origin(binding)
    {
        return Some(origin);
    }
    ssa.origin(allocation)
}

pub fn project_flow_facts(
    ssa: &SsaBody,
    flow: &FlowResult,
    active: &CanonicalPredicateSet,
    out: &mut SessionAgnosticFactSink,
) {
    let keys: BTreeMap<_, _> = RELATIONS
        .iter()
        .filter_map(|&(name, arity)| {
            let key = pred_key(name, arity);
            active.contains(key).then_some((name, key))
        })
        .collect();
    if keys.is_empty() {
        return;
    }
    macro_rules! emit{
        ($name:expr,$($arg:expr),+)=>{if let Some(&key)=keys.get($name){
            out.push(key,SessionAgnosticRow(smallvec![$($arg),+]));
        }};
    }
    let body = || F::LocalNode(LocalNodeIndex(0));
    let node = |n| cfg_node_value(&ssa.cfg, n);
    let object = |loc| match loc {
        AbstractLoc::Allocation(n)
        | AbstractLoc::Closure(n)
        | AbstractLoc::Tuple { site: n, .. } => node(n),
        AbstractLoc::External(v) => value(v),
        AbstractLoc::Parameter(i) => value(ssa.parameters[i]),
        AbstractLoc::Capture(i) => target(Target::Capture(i)),
        AbstractLoc::Receiver => body(),
        AbstractLoc::Global => text("global"),
    };
    for (i, &id) in ssa.parameters.iter().enumerate() {
        emit!("ssa_parameter", body(), F::Int(i as i64), value(id));
    }
    for (&id, definition) in &ssa.definitions {
        if let lignin_sem::ssa::Definition::FieldAddr { base, field, .. } = definition {
            emit!("ssa_op", value(id), text("FieldAddr"));
            emit!("ssa_member", value(id), text(field));
            emit!("ssa_operand", value(id), F::Int(0), value(*base));
            emit!("ssa_result", value(id), value(id));
        }
    }
    for (&site, inst) in &ssa.instructions {
        let result = ssa.results[&site];
        emit!("ssa_op", node(site), text(opcode(&inst.op)));
        emit!("ssa_result", node(site), value(result));
        for (i, &operand) in inst.inputs.iter().enumerate() {
            emit!("ssa_operand", node(site), F::Int(i as i64), value(operand));
        }
        if keys.contains_key("ssa_type")
            && let Some(ty) = ssa.type_name(result)
        {
            emit!("ssa_type", value(result), text(ty));
        }
        match &inst.op {
            Op::Call { name, .. } | Op::Alloc { ty: name, .. } => {
                emit!("ssa_call", node(site), text(name));
                if let Some(target) = ssa.symbol(site) {
                    emit!("ssa_target", node(site), symbol(target));
                }
            }
            Op::Const(c) if keys.contains_key("ssa_constant") => {
                let (kind, literal) = constant(c);
                emit!("ssa_constant", value(result), text(kind), literal);
            }
            Op::FieldAddr(field) => {
                emit!("ssa_member", node(site), text(field));
            }
            _ => {}
        }
    }
    for (&site, phis) in &ssa.phis {
        for phi in phis {
            emit!("ssa_op", node(site), text("Phi"));
            emit!("ssa_result", node(site), value(phi.result));
            for (&pred, &v) in &phi.incoming {
                emit!("ssa_phi", value(phi.result), node(pred), value(v));
            }
        }
    }
    for (&v, uses) in &ssa.uses {
        for u in uses {
            emit!("ssa_def_use", value(v), node(u.node));
            emit!("ssa_flow", value(v), value(u.result));
        }
    }
    for (&site, m) in &ssa.memory {
        emit!(
            "ssa_memory",
            node(site),
            value(m.input),
            value(m.output.unwrap_or(m.input))
        );
    }
    for &site in &flow.reachable {
        emit!("flow_reachable", node(site));
    }
    for &(source, dest) in &flow.value_flow {
        emit!("flow_value", value(source), value(dest));
    }
    for &(a, b) in &flow.feasible_edges {
        emit!("flow_edge", node(a), node(b));
    }
    for (&site, &n) in &flow.dereferences {
        emit!("flow_deref", node(site), nullness(n));
    }
    for &site in &flow.uninitialized_reads {
        emit!("flow_uninitialized", node(site));
    }
    for (&(site, index), v) in &flow.operands {
        let i = F::Int(index as i64);
        emit!("flow_null", node(site), i.clone(), nullness(v.nullness));
        emit!(
            "flow_range",
            node(site),
            i.clone(),
            F::Int(v.range.min),
            F::Int(v.range.max)
        );
        if v.taint != 0 {
            emit!("flow_taint", node(site), i.clone(), F::Int(v.taint as i64));
        }
        for &loc in &v.points_to {
            emit!("flow_points_to", node(site), i.clone(), object(loc));
        }
    }
    for t in &flow.transitions {
        emit!(
            "flow_state",
            node(t.site),
            object(t.object),
            text(&t.event.machine),
            text(&t.state)
        );
        if t.event.machine == OWNERSHIP {
            let name = match t.event.name.as_str() {
                "acquire" => "flow_acquire",
                "release" => "flow_release",
                "escape" => "flow_escape",
                _ => continue,
            };
            emit!(name, node(t.site), object(t.object));
        }
    }
    for t in &flow.violations {
        emit!(
            "flow_violation",
            node(t.site),
            object(t.object),
            text(&t.event.machine),
            text(&t.event.name)
        );
    }
    for o in &flow.obligations {
        emit!(
            "flow_obligation",
            object(o.object),
            node(o.exit),
            text(&o.machine),
            text(&o.state)
        );
        if o.machine == OWNERSHIP
            && let AbstractLoc::Allocation(n) = o.object
            && let Some(origin) = leak_origin(ssa, ssa.results[&n])
        {
            emit!("flow_leak", F::LocalNode(origin), node(o.exit));
        }
    }
    let s = &flow.summary;
    emit!("summary_return", body(), nullness(s.return_null));
    for (name, enabled) in [
        ("returns_owned", s.returns_owned),
        ("never_returns", s.never_returns),
        ("no_throw", s.no_throw),
    ] {
        if enabled {
            emit!("summary_effect", body(), text(name), target(Target::Result));
        }
    }
    for (name, targets) in [
        ("releases", &s.releases),
        ("releases_on_return", &s.releases_on_return),
        ("releases_on_throw", &s.releases_on_throw),
        ("captures", &s.captures),
        ("throws_if_null", &s.throws_if_null),
        ("taint_from", &s.taint_from),
    ] {
        for &t in targets {
            emit!("summary_effect", body(), text(name), target(t));
        }
    }
    let mut path_id = 0u32;
    for (name, paths) in [("read", &s.reads), ("write", &s.writes)] {
        for p in paths {
            let path = F::LocalNode(LocalNodeIndex(0x6000_0000 | path_id));
            path_id += 1;
            emit!(
                "summary_access",
                body(),
                text(name),
                target(p.root),
                path.clone()
            );
            for (step, member) in p.members.iter().enumerate() {
                let i = F::Int(step as i64);
                let (kind, key) = match member {
                    Member::Field(f) => ("Field", text(f)),
                    Member::Bound(member) => ("Bound", symbol(member)),
                    Member::Static { owner, name } => ("Static", text(&format!("{owner}.{name}"))),
                    Member::AnyIndex => ("AnyIndex", text("*")),
                    Member::Any => ("Any", text("*")),
                    Member::Index(indices) => {
                        for (dimension, c) in indices.iter().enumerate() {
                            let (kind, literal) = constant(c);
                            emit!(
                                "summary_index",
                                path.clone(),
                                i.clone(),
                                F::Int(dimension as i64),
                                text(kind),
                                literal
                            );
                        }
                        ("Index", F::Int(indices.len() as i64))
                    }
                };
                emit!("summary_segment", path.clone(), i, text(kind), key);
            }
        }
    }
    for event in &s.events {
        emit!(
            "summary_event",
            body(),
            target(event.target),
            text(&event.event.machine),
            text(&event.event.name)
        );
    }
    for (&t, &n) in &s.ensures {
        emit!("summary_ensures", body(), target(t), nullness(n));
    }
    for c in &s.conditions {
        emit!(
            "summary_condition",
            body(),
            target(c.condition),
            F::Int(i64::from(c.truth)),
            target(c.subject),
            nullness(c.nullness)
        );
    }
}
