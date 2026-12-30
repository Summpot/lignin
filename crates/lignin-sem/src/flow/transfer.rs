use super::state::{Predicate, State, overlap};
use super::*;
use crate::{
    ArgumentMode, Binary, CfgBranchKind, Instruction, Opcode as Op, Unary, ssa::Definition,
};

pub(super) fn global() -> Value {
    Value {
        nullness: Nullness::NonNull,
        points_to: BTreeSet::from([AbstractLoc::Global]),
        ..Value::default()
    }
}

pub(super) fn receiver() -> Value {
    Value {
        nullness: Nullness::NonNull,
        points_to: BTreeSet::from([AbstractLoc::Receiver]),
        dependencies: BTreeSet::from([Target::Receiver]),
        ..Value::default()
    }
}

fn actual(inst: &Instruction<ValueId>, target: Target) -> Option<ValueId> {
    let has_receiver = matches!(inst.op, Op::Call { receiver: true, .. });
    let index = match target {
        Target::Receiver if has_receiver => 0,
        Target::Argument(i) => i.checked_add(usize::from(has_receiver))?,
        _ => return None,
    };
    inst.inputs.get(index).copied()
}

fn target_value(s: &State, inst: &Instruction<ValueId>, t: Target, result: &Value) -> Value {
    if t == Target::Global {
        return global();
    }
    if t == Target::Result {
        return result.clone();
    }
    actual(inst, t).map(|id| s.get(id)).unwrap_or_else(|| {
        if t == Target::Receiver {
            if matches!(inst.op, Op::Alloc { .. }) {
                result.clone()
            } else {
                receiver()
            }
        } else {
            Value::default()
        }
    })
}

fn derive(inputs: &[Value]) -> Value {
    let mut value = Value {
        nullness: Nullness::NonNull,
        ..Value::default()
    };
    for input in inputs {
        value.taint |= input.taint;
        value.dependencies.extend(&input.dependencies);
    }
    value
}

impl Engine<'_> {
    fn event(&mut self, s: &mut State, node: Node, v: &Value, e: &Event) {
        let Some(machine) = self.config.machines.get(&e.machine) else {
            return;
        };
        if v.nullness == Nullness::Null {
            return;
        }
        // Preserve the order of exported machine events. Unbounded traces
        // in loops and path-dependent events are not unconditional contracts.
        if e.machine != OWNERSHIP
            && v.points_to.len() == 1
            && let Some(trace) = s.events.as_mut()
        {
            let target = match v.points_to.first() {
                Some(AbstractLoc::Receiver) => Some(Target::Receiver),
                Some(AbstractLoc::Parameter(i)) => Some(Target::Argument(*i)),
                _ => None,
            };
            if let Some(target) = target {
                if trace.len() < 32 {
                    trace.push(CallEvent {
                        target,
                        event: e.clone(),
                        on_attempt: false,
                    });
                } else {
                    s.events = None;
                }
            }
        }
        for &object in &v.points_to {
            let states = s
                .machines
                .entry((object, e.machine.clone()))
                .or_insert_with(|| BTreeSet::from([machine.initial.clone()]));
            let old = std::mem::take(states);
            if v.points_to.len() > 1 {
                states.extend(old.iter().cloned());
            }
            for from in old {
                let key = (from.clone(), e.name.clone());
                let transition = |state| Transition {
                    site: node,
                    object,
                    event: e.clone(),
                    state,
                };
                if let Some(to) = machine.transitions.get(&key) {
                    if e.machine == OWNERSHIP && e.name == "acquire" && from == "owned" {
                        self.result.obligations.insert(Obligation {
                            object,
                            machine: e.machine.clone(),
                            state: from,
                            exit: node,
                        });
                    }
                    states.insert(to.clone());
                    self.result.transitions.insert(transition(to.clone()));
                } else {
                    if machine.strict {
                        self.result.violations.insert(transition(from.clone()));
                    }
                    states.insert(from);
                }
            }
        }
    }

    fn ownership(&mut self, s: &mut State, node: Node, v: &Value, event: &str) {
        self.event(s, node, v, &Event::new(OWNERSHIP, event));
    }

    pub fn obligations(&mut self, s: &State, node: Node) {
        for ((object, machine), states) in &s.machines {
            let Some(spec) = self.config.machines.get(machine) else {
                continue;
            };
            for state in states.intersection(&spec.obligations) {
                self.result.obligations.insert(Obligation {
                    object: *object,
                    machine: machine.clone(),
                    state: state.clone(),
                    exit: node,
                });
            }
        }
    }

    fn dereference(
        &mut self,
        s: &mut State,
        node: Node,
        id: ValueId,
        exception: bool,
        other_fault: bool,
    ) -> bool {
        let n = s.get(id).nullness;
        self.result
            .dereferences
            .entry(node)
            .and_modify(|old| {
                if *old != n {
                    *old = Nullness::Maybe
                }
            })
            .or_insert(n);
        if exception {
            other_fault || s.nullness(id, Nullness::Null)
        } else {
            s.nullness(id, Nullness::NonNull)
        }
    }

    fn address(&self, s: &State, addr: ValueId) -> Option<(ValueId, Member, Option<&Symbol>)> {
        if let Definition::FieldAddr {
            base,
            field,
            global,
        } = self.body.definitions.get(&addr)?
        {
            let member = if *global {
                Member::Static {
                    owner: self.body.signature.owner.clone(),
                    name: field.clone(),
                }
            } else {
                Member::Field(field.clone())
            };
            return Some((*base, member, None));
        }
        let Definition::Instruction(site) = self.body.definitions.get(&addr)? else {
            return None;
        };
        let inst = self.body.instructions.get(site)?;
        let symbol = self.body.symbol(*site);
        let member = match &inst.op {
            Op::FieldAddr(name) => symbol
                .cloned()
                .map_or_else(|| Member::Field(name.clone()), Member::Bound),
            Op::IndexAddr => {
                let indices: Option<Vec<_>> = inst.inputs[1..]
                    .iter()
                    .map(|&id| {
                        let v = s.get(id);
                        v.constant
                            .or_else(|| v.range.singleton().map(crate::Constant::Int))
                    })
                    .collect();
                indices.map_or(Member::AnyIndex, Member::Index)
            }
            _ => return None,
        };
        Some((inst.inputs[0], member, symbol))
    }

    fn access(
        &mut self,
        s: &mut State,
        node: Node,
        inst: &Instruction<ValueId>,
        exception: bool,
    ) -> Option<Value> {
        let id = self.body.results[&node];
        let Some((base_id, member, symbol)) = self.address(s, inst.inputs[0]) else {
            return Some(Value::unknown(id));
        };
        let symbol = symbol.cloned();
        if !self.dereference(
            s,
            node,
            base_id,
            exception,
            matches!(member, Member::Index(_) | Member::AnyIndex),
        ) {
            return None;
        }
        if exception {
            return Some(Value::default());
        }
        let base = s.get(base_id);
        let paths = s.paths_for(&base, &member);
        if inst.op == Op::Store {
            let stored = s.get(inst.inputs[1]);
            self.result.summary.writes.extend(paths);
            let strong = base.points_to.len() == 1 && member != Member::AnyIndex;
            for &object in &base.points_to {
                let cell = Cell {
                    object,
                    member: member.clone(),
                };
                if strong {
                    s.heap.insert(cell, stored.clone());
                } else {
                    for (key, v) in &mut s.heap {
                        if key.object == object && overlap(&key.member, &member) {
                            *v = v.join(&stored, false);
                        }
                    }
                }
            }
            if let Some(events) = symbol
                .as_ref()
                .and_then(|sym| self.config.store_events.get(sym))
            {
                for effect in events {
                    if effect.value.is_none() || stored.constant == effect.value {
                        self.event(s, node, &base, &effect.event);
                    }
                }
            }
            self.ownership(s, node, &stored, "escape");
            return Some(stored);
        }
        self.result.summary.reads.extend(paths.iter().cloned());
        let mut loaded: Option<Value> = None;
        for &object in &base.points_to {
            let cell = Cell {
                object,
                member: member.clone(),
            };
            let v = if member == Member::AnyIndex {
                Value::unknown(id)
            } else {
                s.heap
                    .entry(cell)
                    .or_insert_with(|| Value::unknown(id))
                    .clone()
            };
            loaded = Some(loaded.map_or_else(|| v.clone(), |other| other.join(&v, false)));
        }
        let loaded = loaded.unwrap_or_else(|| Value::unknown(id));
        for &loc in &loaded.points_to {
            s.paths
                .entry(loc)
                .or_default()
                .extend(paths.iter().cloned());
        }
        Some(loaded)
    }

    fn apply_accesses(
        &mut self,
        s: &mut State,
        inst: &Instruction<ValueId>,
        summary: Option<&FunctionSummary>,
        ret: &Value,
    ) {
        if let Some(summary) = summary {
            for (write, paths) in [(false, &summary.reads), (true, &summary.writes)] {
                for path in paths {
                    let base = target_value(s, inst, path.root, ret);
                    for object in &base.points_to {
                        for prefix in s.paths.get(object).into_iter().flatten() {
                            let path = path
                                .members
                                .iter()
                                .fold(prefix.clone(), |p, m| p.extend(m.clone()));
                            if write {
                                self.result.summary.writes.insert(path);
                            } else {
                                self.result.summary.reads.insert(path);
                            }
                        }
                    }
                    if write {
                        s.invalidate(&base, &path.members);
                    }
                }
            }
        } else {
            // Unknown code can touch its receiver and the reachable arguments,
            // but has no handle to an unrelated fresh local allocation.
            let mut exposed: Vec<_> = inst.inputs.iter().map(|&id| s.get(id)).collect();
            if matches!(
                inst.op,
                Op::Call {
                    receiver: false,
                    ..
                }
            ) {
                exposed.push(receiver());
            }
            exposed.push(global());
            for value in exposed {
                let paths = s.paths_for(&value, &Member::Any);
                self.result.summary.reads.extend(paths.iter().cloned());
                self.result.summary.writes.extend(paths);
                s.invalidate(&value, &[Member::Any]);
            }
        }
    }

    fn call(
        &mut self,
        s: &mut State,
        node: Node,
        inst: &Instruction<ValueId>,
        exception: bool,
    ) -> Option<Value> {
        let id = self.body.results[&node];
        let summary = self.calls.get(&node);
        let alloc = matches!(inst.op, Op::Alloc { .. });
        let mut ret = Value::unknown(id);
        if alloc || summary.is_some_and(|c| c.returns_owned) {
            ret.points_to = BTreeSet::from([AbstractLoc::Allocation(node)]);
        }
        if alloc {
            ret.nullness = Nullness::NonNull;
        }
        if matches!(inst.op, Op::Call { receiver: true, .. })
            && !summary.is_some_and(|s| s.is_static)
        {
            if !self.dereference(
                s,
                node,
                inst.inputs[0],
                exception,
                summary.is_none_or(|c| !c.no_throw),
            ) {
                return None;
            }
        } else if exception && summary.is_some_and(|c| c.no_throw) {
            return None;
        }
        self.apply_accesses(s, inst, summary.filter(|c| !c.unknown_effects), &ret);
        let Some(c) = summary else {
            if !alloc {
                for &arg in &inst.inputs {
                    let v = s.get(arg);
                    ret.taint |= v.taint;
                    ret.dependencies.extend(v.dependencies);
                }
            }
            return Some(ret);
        };
        for &t in &c.releases {
            let value = target_value(s, inst, t, &ret);
            self.ownership(s, node, &value, "release");
        }
        for e in c.events.iter().filter(|e| e.on_attempt) {
            let v = target_value(s, inst, e.target, &ret);
            self.event(s, node, &v, &e.event);
        }
        if exception {
            return Some(Value::default());
        }
        if c.never_returns {
            return None;
        }
        for &t in &c.throws_if_null {
            if let Some(value) = actual(inst, t)
                && !s.nullness(value, Nullness::NonNull)
            {
                return None;
            }
        }
        for (&t, &truth) in &c.requires_truth {
            if let Some(value) = actual(inst, t)
                && !s.assume(value, truth)
            {
                return None;
            }
        }
        if let Some(alias) = c.return_alias {
            ret = target_value(s, inst, alias, &ret);
        }
        if !alloc && c.return_null != Nullness::Maybe {
            ret.nullness = c.return_null;
        }
        if c.return_truth.is_some() {
            ret.truth = c.return_truth;
        }
        ret.taint |= c.taint_source;
        for &t in &c.taint_from {
            let value = target_value(s, inst, t, &ret);
            ret.taint |= value.taint;
            ret.dependencies.extend(value.dependencies);
        }
        ret.taint &= !c.sanitizes;
        if c.returns_owned {
            self.ownership(s, node, &ret, "acquire");
        }
        for &t in &c.captures {
            let v = target_value(s, inst, t, &ret);
            self.ownership(s, node, &v, "escape");
        }
        for e in c.events.iter().filter(|e| !e.on_attempt) {
            let v = target_value(s, inst, e.target, &ret);
            self.event(s, node, &v, &e.event);
        }
        Some(ret)
    }

    /// Out/ref constraints attach to the writeback SSA value, never to the
    /// value that happened to be in the destination before the call.
    fn postconditions(&self, s: &mut State, call: Node, output: Option<(usize, ValueId)>) -> bool {
        let Some(c) = self.calls.get(&call) else {
            return true;
        };
        let inst = &self.body.instructions[&call];
        let subject =
            |t: Target| match (output, t) {
                (Some((i, id)), Target::Argument(j)) if i == j => Some(id),
                (Some(_), _) => None,
                (None, Target::Result) => Some(self.body.results[&call]),
                (None, Target::Argument(i))
                    if inst.op.arguments()?.get(i).is_some_and(|a| {
                        matches!(a.mode, ArgumentMode::Ref | ArgumentMode::Out)
                    }) =>
                {
                    None
                }
                _ => actual(inst, t),
            };
        for (&t, &nullness) in &c.ensures {
            if let Some(id) = subject(t)
                && !s.nullness(id, nullness)
            {
                return false;
            }
        }
        for cond in &c.conditions {
            let source = if cond.condition == Target::Result {
                Some(self.body.results[&call])
            } else {
                actual(inst, cond.condition)
            };
            if let (Some(source), Some(id)) = (source, subject(cond.subject))
                && !s.imply(source, cond.truth, id, cond.nullness)
            {
                return false;
            }
        }
        true
    }

    pub fn step(
        &mut self,
        s: &mut State,
        node: Node,
        exception: bool,
        branch: Option<CfgBranchKind>,
    ) -> bool {
        let Some(inst) = self.body.instructions.get(&node) else {
            return true;
        };
        let id = self.body.results[&node];
        let args = &inst.inputs;
        let inputs: Vec<_> = args
            .iter()
            .enumerate()
            .map(|(index, &arg)| {
                let value = s.get(arg);
                observe(&mut self.result.operands, (node, index), &value);
                value
            })
            .collect();
        s.forget(id);
        let mut predicate = None;
        let mut v = match &inst.op {
            Op::Const(c) => Value::constant(c.clone()),
            Op::Receiver => receiver(),
            Op::Copy | Op::ScopeEnter | Op::CallResult | Op::Return | Op::Await => {
                let v = inputs.first().cloned().unwrap_or_default();
                if inst.op == Op::ScopeEnter
                    && !v
                        .points_to
                        .iter()
                        .any(|o| s.machines.contains_key(&(*o, OWNERSHIP.to_owned())))
                {
                    self.ownership(s, node, &v, "acquire");
                }
                if inst.op == Op::Copy
                    && inst.target.is_none()
                    && v.initialized != Initialization::Initialized
                {
                    self.result.uninitialized_reads.insert(node);
                }
                v
            }
            Op::Unary(op) => {
                let x = &inputs[0];
                let mut v = derive(&inputs);
                match op {
                    Unary::Not => {
                        v.truth = x.truth.map(|t| !t);
                        predicate = Some(Predicate::Not(args[0]));
                    }
                    Unary::Neg => v.range = Interval::exact(0).arithmetic(Binary::Sub, x.range),
                    Unary::Present | Unary::IsNull => {
                        let positive = *op == Unary::Present;
                        v.truth = match x.nullness {
                            Nullness::NonNull => Some(positive),
                            Nullness::Null => Some(!positive),
                            Nullness::Maybe if x.initialized == Initialization::Uninitialized => {
                                Some(!positive)
                            }
                            _ => None,
                        };
                        predicate = Some(Predicate::Present(args[0], positive));
                    }
                    _ => {}
                }
                v
            }
            Op::Binary(op) => {
                let (x, y) = (&inputs[0], &inputs[1]);
                let mut v = derive(&inputs);
                if matches!(
                    op,
                    Binary::Eq | Binary::Ne | Binary::Lt | Binary::Le | Binary::Gt | Binary::Ge
                ) {
                    v.truth = s.compare(x, *op, y);
                    predicate = Some(Predicate::Compare(args[0], *op, args[1]));
                } else {
                    if matches!(op, Binary::Div | Binary::Rem)
                        && ((exception && (y.range.min > 0 || y.range.max < 0))
                            || (!exception && y.range.singleton() == Some(0)))
                    {
                        return false;
                    }
                    v.range = x.range.arithmetic(*op, y.range);
                }
                v
            }
            Op::TypeTest(_) => {
                let mut v = derive(&inputs);
                if inputs[0].nullness == Nullness::Null {
                    v.truth = Some(false);
                }
                predicate = Some(Predicate::Type(args[0]));
                v
            }
            Op::Cast { safe, .. } => {
                let mut v = inputs[0].clone();
                if *safe && v.nullness != Nullness::Null {
                    v.nullness = Nullness::Maybe;
                    v.symbol = None;
                }
                v
            }
            Op::FieldAddr(_) | Op::IndexAddr => derive(&inputs),
            Op::Load | Op::Store => {
                let Some(v) = self.access(s, node, inst, exception) else {
                    return false;
                };
                v
            }
            Op::Call { .. } | Op::Alloc { .. } => {
                let Some(v) = self.call(s, node, inst, exception) else {
                    return false;
                };
                v
            }
            Op::WriteBack(_) => Value::unknown(id),
            Op::Cleanup { .. } => {
                self.ownership(s, node, &inputs[0], "release");
                s.invalidate(&inputs[0], &[Member::Any]);
                Value::default()
            }
            Op::Capture => {
                let mut v = derive(&inputs);
                v.points_to.insert(AbstractLoc::Allocation(node));
                v
            }
            Op::ReturnCompleted => {
                let value = &inputs[0];
                s.returned_owned = !value.points_to.is_empty()
                    && value.points_to.iter().all(|loc| {
                        s.machines
                            .get(&(*loc, OWNERSHIP.into()))
                            .is_some_and(|states| states.contains("owned"))
                    });
                s.returned = Some(value.clone());
                self.ownership(s, node, value, "escape");
                value.clone()
            }
            Op::Branch => {
                if let Some(which @ (CfgBranchKind::True | CfgBranchKind::False)) = branch {
                    return s.assume(args[0], which == CfgBranchKind::True);
                }
                return true;
            }
            Op::Switch | Op::Throw => return true,
            Op::Unknown => Value {
                nullness: Nullness::Maybe,
                ..derive(&inputs)
            },
        };
        if exception {
            return true;
        }
        if let Some(p) = predicate {
            s.predicates.insert(id, p);
        }
        v.symbol.get_or_insert(id);
        s.values.insert(id, v);
        match inst.op {
            Op::Call { .. } | Op::Alloc { .. } if !self.postconditions(s, node, None) => {
                return false;
            }
            Op::WriteBack(i)
                if let Definition::Instruction(call) = self.body.definitions[&args[0]]
                    && !self.postconditions(s, call, Some((i, id))) =>
            {
                return false;
            }
            _ => {}
        }
        self.result.observe_value(id, &s.values[&id]);
        true
    }
}
