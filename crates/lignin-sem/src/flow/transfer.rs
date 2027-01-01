mod memory;

use super::state::{HeapValue, Predicate, State};
use super::*;
use crate::{
    ArgumentMode, Binary, CfgBranchKind, Instruction, Opcode as Op, Unary, cfg::ValueReceiver,
    ssa::Definition,
};
use std::rc::Rc;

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

fn presence(value: &Value, positive: bool) -> Option<bool> {
    match value.nullness {
        Nullness::NonNull => Some(positive),
        Nullness::Null => Some(!positive),
        Nullness::Maybe if value.initialized == Initialization::Uninitialized => Some(!positive),
        _ => None,
    }
}

fn derive(inputs: &[Rc<Value>]) -> Value {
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

impl<'a> Engine<'a> {
    pub fn contract(&self, node: Node) -> Option<&'a FunctionSummary> {
        self.calls.get(&node).or_else(|| {
            let cfg = &self.body.cfg;
            if cfg.intrinsic_calls.is_empty() || self.body.symbol(node).is_some() {
                return None;
            }
            cfg.intrinsic_calls.get(cfg.node_to_local.get(&node)?)
        })
    }

    fn event(&mut self, s: &mut State, node: Node, v: &Value, e: &Event, may_skip: bool) {
        let Some(machine) = self.config.machines.get(&e.machine) else {
            return;
        };
        let accepts = |object| {
            machine
                .objects
                .as_ref()
                .is_none_or(|set| set.contains(&object))
        };
        if v.nullness == Nullness::Null || !v.points_to.iter().copied().any(accepts) {
            return;
        }
        // Preserve the order of exported machine events. Unbounded traces
        // in loops and path-dependent events are not unconditional contracts.
        if e.machine != OWNERSHIP && may_skip {
            s.events = None;
        } else if e.machine != OWNERSHIP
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
        for object in v
            .points_to
            .iter()
            .copied()
            .filter(|&object| accepts(object))
        {
            let states = s
                .machines
                .entry((object, e.machine.clone()))
                .or_insert_with(|| BTreeSet::from([machine.initial.clone()]));
            let old = std::mem::take(states);
            for from in old {
                let discharges = e.machine == OWNERSHIP
                    && from == "owned"
                    && matches!(e.name.as_str(), "release" | "escape")
                    && v.covers(object);
                if may_skip || (v.points_to.len() > 1 && !discharges) {
                    states.insert(from.clone());
                }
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
        self.event(s, node, v, &Event::new(OWNERSHIP, event), false);
    }

    /// Only actual escape roots transfer obligations. A local heap edge alone
    /// cannot discharge one. Publishing a root exposes its current object graph.
    fn escape(&mut self, s: &mut State, node: Node, value: &Value, sink: bool) {
        let mut pending = Vec::new();
        s.publish(value, &mut pending, sink);
        self.ownership(s, node, value, "escape");
        while let Some(child) = pending.pop() {
            s.publish(&child, &mut pending, sink);
            self.ownership(s, node, &child, "escape");
        }
    }

    fn acquire(&mut self, s: &mut State, node: Node, value: &mut Value) {
        if value.points_to.len() == 1
            && let Some(&object) = value.points_to.first()
        {
            s.forget_handle(object);
            value.owned_targets = Some(value.points_to.clone().into());
        }
        self.ownership(s, node, value, "acquire");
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

    fn type_qualifier(&self, id: ValueId) -> Option<&str> {
        let Definition::Instruction(site) = self.body.definitions.get(&id)? else {
            return None;
        };
        match &self.body.instructions.get(site)?.op {
            Op::TypeReference(ty) => Some(ty),
            _ => None,
        }
    }

    fn value_receiver(&self, node: Node) -> Option<ValueReceiver> {
        let receivers = &self.body.bindings.context.operations.value_receivers;
        if receivers.is_empty() {
            return None;
        }
        let inst = &self.body.instructions[&node];
        // A store may have a different source origin than the member whose
        // address was evaluated before its right hand side.
        let site = match inst.op {
            Op::Load | Op::Store | Op::Reference(None) => {
                let Definition::Instruction(addr) = self.body.definitions[&inst.inputs[0]] else {
                    return None;
                };
                addr
            }
            _ => node,
        };
        receivers
            .get(self.body.cfg.node_to_local.get(&site)?)
            .copied()
    }

    /// Return the receiver state on this edge. A null receiver throws before
    /// dispatch, so none of the callee's effects can have happened.
    fn dereference(
        &mut self,
        s: &mut State,
        node: Node,
        id: ValueId,
        exception: bool,
        other_fault: bool,
    ) -> Option<Nullness> {
        if self.type_qualifier(id).is_some() {
            return (!exception || other_fault).then_some(Nullness::NonNull);
        }
        if let Some(receiver) = self.value_receiver(node) {
            self.result.dereferences.insert(node, Nullness::NonNull);
            if receiver == ValueReceiver::Unwrap {
                // This is a payload check, never a null reference fault.
                let required = if exception {
                    Nullness::Null
                } else {
                    Nullness::NonNull
                };
                return s.nullness(id, required).then_some(Nullness::NonNull);
            }
            return (!exception || other_fault).then_some(Nullness::NonNull);
        }
        let n = s.values.get(&id).map(|v| v.nullness).unwrap_or_default();
        self.result
            .dereferences
            .entry(node)
            .and_modify(|old| {
                if *old != n {
                    *old = Nullness::Maybe
                }
            })
            .or_insert(n);
        if (exception && other_fault) || (!exception && self.continue_after_null) {
            return Some(n);
        }
        let required = if exception {
            Nullness::Null
        } else {
            Nullness::NonNull
        };
        s.nullness(id, required).then_some(required)
    }

    /// Only a fully resolved invocation list can rule out calls to a supplied
    /// delegate. Unknown alternatives may execute any of the arguments.
    fn delegate_arguments(
        &self,
        inst: &Instruction<ValueId>,
        receiver: &Value,
    ) -> Option<BTreeSet<AccessPath>> {
        if !matches!(&inst.op, Op::Call { receiver: true, name, arguments }
            if (name == "Invoke" || name.is_empty()) && !arguments.is_empty())
            || receiver.points_to.is_empty()
        {
            return None;
        }
        let mut paths = BTreeSet::new();
        for loc in &receiver.points_to {
            let AbstractLoc::Closure(site) = loc else {
                return None;
            };
            let contract = self.calls.get(site).filter(|s| !s.unknown_effects)?;
            paths.extend(
                contract
                    .invokes
                    .iter()
                    .filter(|p| matches!(p.root, Target::Argument(_)))
                    .cloned(),
            );
        }
        Some(paths)
    }

    /// Resolve formal invocation paths against the actual operands. The
    /// enclosing summary and local callback writes use the same projection.
    fn project_invocations(
        &mut self,
        s: &State,
        inst: &Instruction<ValueId>,
        summary: Option<&FunctionSummary>,
        ret: &Value,
        targets: &mut Value,
    ) -> bool {
        let delegated;
        let paths = if let Some(summary) = summary {
            &summary.invokes
        } else if let Some(paths) = inst
            .inputs
            .first()
            .and_then(|id| s.values.get(id))
            .and_then(|receiver| self.delegate_arguments(inst, receiver))
        {
            delegated = paths;
            &delegated
        } else {
            return false;
        };
        for path in paths {
            let root = target_value(s, inst, path.root, ret);
            s.callback_path(
                self.body,
                &root,
                &path.members,
                targets,
                &mut self.result.summary.invokes,
            );
        }
        true
    }

    fn apply_accesses(
        &mut self,
        s: &mut State,
        inst: &Instruction<ValueId>,
        summary: Option<&FunctionSummary>,
        ret: &Value,
    ) {
        if let Op::Call {
            receiver: true,
            name,
            ..
        } = &inst.op
            && let Some(base) = s.values.get(&inst.inputs[0])
        {
            let original = match self.body.definitions[&inst.inputs[0]] {
                Definition::Instruction(site)
                    if matches!(self.body.instructions[&site].op, Op::CallbackTarget(_)) =>
                {
                    s.values.get(&self.body.instructions[&site].inputs[0])
                }
                _ => None,
            };
            for loc in &base.points_to {
                if let Some(paths) = s.paths.get(loc) {
                    let stored = original.is_some_and(|v| !v.points_to.contains(loc));
                    if name == "Invoke" || name.is_empty() || stored {
                        self.result.summary.invokes.extend(paths.iter().cloned());
                    } else if summary.is_none() {
                        // A member call can be a delegate-valued field on the
                        // actual receiver. Only that member is a candidate.
                        self.result
                            .summary
                            .invokes
                            .extend(paths.iter().map(|p| p.extend(Member::Field(name.clone()))));
                    }
                }
            }
        }
        let known = (summary.is_some() || !self.calls.is_empty())
            && self.project_invocations(s, inst, summary, ret, &mut Value::default());
        if let Some(summary) = summary {
            for (write, paths) in [(false, &summary.reads), (true, &summary.writes)] {
                for path in paths {
                    let base = target_value(s, inst, path.root, ret);
                    for object in &base.points_to {
                        for prefix in s.paths.get(object).map(Rc::as_ref).into_iter().flatten() {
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
                        s.invalidate(self.body, &base, &path.members);
                    }
                }
            }
        } else {
            // Unknown code can touch its receiver and the reachable arguments,
            // but has no handle to an unrelated fresh local allocation.
            let mut expose = |s: &mut State, value: &Value| {
                let paths = s.paths_for(value, &Member::Any);
                self.result.summary.reads.extend(paths.iter().cloned());
                self.result.summary.writes.extend(paths);
                s.invalidate(self.body, value, &[Member::Any]);
            };
            let args_start = usize::from(matches!(inst.op, Op::Call { receiver: true, .. }));
            for (index, id) in inst.inputs.iter().enumerate() {
                if let Some(value) = s.values.get(id).cloned() {
                    if !known && index >= args_start {
                        for loc in &value.points_to {
                            if let Some(paths) = s.paths.get(loc) {
                                self.result.summary.invokes.extend(paths.iter().cloned());
                            }
                        }
                    }
                    expose(s, &value);
                }
            }
            if matches!(
                inst.op,
                Op::Call {
                    receiver: false,
                    ..
                }
            ) {
                expose(s, &receiver());
            }
            expose(s, &global());
        }
    }

    fn callback_targets(
        &mut self,
        s: &State,
        call: Node,
        inputs: &[Rc<Value>],
        indirect: &[crate::cfg::CallbackInput],
    ) -> Value {
        let (direct, roots) = inputs.split_at(inputs.len() - indirect.len());
        let mut targets = Value::default();
        let inst = &self.body.instructions[&call];
        let contract = self.contract(call).filter(|c| !c.unknown_effects);
        let known = self.project_invocations(s, inst, contract, &Value::default(), &mut targets);
        for (i, value) in direct.iter().enumerate() {
            // The callable operand of a local function is separate from
            // actual arguments. Known callees describe which arguments run.
            if !known
                || i >= inst.inputs.len()
                || (i == 0 && matches!(inst.op, Op::Call { receiver: true, .. }))
            {
                targets.include_callbacks(value);
            }
        }
        // A closure can invoke another closure through a captured variable.
        // Expand each reachable site once, even in a cycle of delegates.
        let mut pending = Vec::from_iter(targets.points_to.iter().copied());
        while let Some(loc) = pending.pop() {
            let AbstractLoc::Closure(site) = loc else {
                continue;
            };
            let mut nested = Value::default();
            let mut follow = |root: &Value, members: &[Member]| {
                s.callback_path(
                    self.body,
                    root,
                    members,
                    &mut nested,
                    &mut self.result.summary.invokes,
                );
            };
            let slots = || {
                indirect
                    .iter()
                    .zip(roots)
                    .filter(|(input, _)| input.site == site)
            };
            if let Some(summary) = self.calls.get(&site).filter(|c| !c.unknown_effects) {
                let slot = |index| {
                    slots()
                        .find(|(input, _)| input.slot == index)
                        .map(|(_, v)| v)
                };
                for path in &summary.invokes {
                    match path.root {
                        Target::Capture(i) => {
                            if let Some(root) = slot(i) {
                                follow(root, &path.members);
                            }
                        }
                        Target::Receiver if self.body.instructions[&site].op == Op::MethodGroup => {
                            if let Some(root) = slot(0) {
                                follow(root, &path.members);
                            }
                        }
                        Target::Receiver => follow(&receiver(), &path.members),
                        Target::Global => follow(&global(), &path.members),
                        Target::Argument(_) | Target::Result => {}
                    }
                }
            } else {
                for (input, root) in slots() {
                    for path in &input.paths {
                        follow(root, path);
                    }
                }
            }
            for candidate in nested.points_to {
                if targets.points_to.insert(candidate) {
                    pending.push(candidate);
                }
            }
        }
        for value in inputs {
            if !value.points_to.is_disjoint(&targets.points_to) {
                targets.taint |= value.taint;
                targets.dependencies.extend(&value.dependencies);
            }
        }
        targets
    }

    fn call(
        &mut self,
        s: &mut State,
        node: Node,
        inst: &Instruction<ValueId>,
        exception: bool,
    ) -> Option<Value> {
        let id = self.body.results[&node];
        let summary = self.contract(node);
        let alloc = matches!(inst.op, Op::Alloc { .. });
        let mut ret = Value::unknown(id);
        if alloc || summary.is_some_and(|c| c.returns_owned || c.fresh_result) {
            if !exception {
                s.fresh(AbstractLoc::Allocation(node));
            }
            ret.points_to = BTreeSet::from([AbstractLoc::Allocation(node)]);
        }
        if alloc {
            ret.nullness = Nullness::NonNull;
        }
        let mut may_skip_dispatch = false;
        if matches!(inst.op, Op::Call { receiver: true, .. })
            && !summary.is_some_and(|s| s.is_static)
        {
            match self.dereference(
                s,
                node,
                inst.inputs[0],
                exception,
                summary.is_none_or(|c| !c.no_throw),
            )? {
                Nullness::Null => return Some(Value::default()),
                Nullness::Maybe => may_skip_dispatch = true,
                Nullness::NonNull => {}
            }
        } else if exception && summary.is_some_and(|c| c.no_throw) {
            return None;
        }
        // A successful ownership sink receives the graph as it was passed.
        // Capture those edges before unknown writes invalidate the caller's
        // heap. A failed dispatch or exceptional exit transfers nothing.
        if !exception && let Some(c) = summary {
            for &target in &c.captures {
                if target != Target::Result {
                    self.escape(s, node, &target_value(s, inst, target, &ret), true);
                }
            }
        }
        self.apply_accesses(s, inst, summary.filter(|c| !c.unknown_effects), &ret);
        let Some(c) = summary else {
            if !alloc {
                for v in inst.inputs.iter().filter_map(|arg| s.values.get(arg)) {
                    ret.taint |= v.taint;
                    ret.dependencies.extend(&v.dependencies);
                }
            }
            return Some(ret);
        };
        let releases = if exception {
            &c.releases_on_throw
        } else {
            &c.releases_on_return
        };
        // A tracked receiver object exists only on the dispatch path. Other
        // objects can remain live when the receiver itself was null.
        let may_skip = |target| may_skip_dispatch && target != Target::Receiver;
        for &t in c.releases.iter().chain(releases) {
            let value = target_value(s, inst, t, &ret);
            self.event(
                s,
                node,
                &value,
                &Event::new(OWNERSHIP, "release"),
                may_skip(t),
            );
        }
        for e in c.events.iter().filter(|e| e.on_attempt) {
            let v = target_value(s, inst, e.target, &ret);
            self.event(s, node, &v, &e.event, may_skip(e.target));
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
            self.acquire(s, node, &mut ret);
        }
        // Replay only guaranteed postconditions, after potential writes have
        // invalidated earlier cells. The caller decides which roots escape.
        for store in &c.stores {
            let base = target_value(s, inst, store.base, &ret);
            let value = Rc::new(target_value(s, inst, store.value, &ret));
            self.store_member(s, node, &base, &store.member, &value);
        }
        if c.captures.contains(&Target::Result) {
            self.escape(s, node, &ret, true);
        }
        for e in c.events.iter().filter(|e| !e.on_attempt) {
            let v = target_value(s, inst, e.target, &ret);
            self.event(s, node, &v, &e.event, false);
        }
        Some(ret)
    }

    /// Out/ref constraints attach to the writeback SSA value, never to the
    /// value that happened to be in the destination before the call.
    fn postconditions(&self, s: &mut State, call: Node, output: Option<(usize, ValueId)>) -> bool {
        let Some(c) = self.contract(call) else {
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

    fn indexed_iteration(&self, node: Node) -> bool {
        let start = &self.body.instructions[&node];
        matches!(
            start.op,
            Op::IterationStart {
                asynchronous: false
            }
        ) && self
            .body
            .type_name(start.inputs[0])
            .is_some_and(|ty| ty.ends_with(']') || matches!(ty, "string" | "System.String"))
    }

    /// The normal edge observes the same inputs and dereference. A field
    /// access on a known non-null object cannot take its null-fault edge.
    pub fn infallible(&self, s: &State, node: Node) -> bool {
        let Some(inst) = self.body.instructions.get(&node) else {
            return false;
        };
        let non_null = |v| {
            s.values
                .get(&v)
                .is_some_and(|x| x.nullness == Nullness::NonNull)
        };
        match inst.op {
            Op::Load | Op::Store | Op::Reference(None) => {
                match self.body.definitions[&inst.inputs[0]] {
                    Definition::FieldAddr { base, .. } => non_null(base),
                    Definition::Instruction(site) => {
                        let address = &self.body.instructions[&site];
                        matches!(address.op, Op::FieldAddr(_)) && non_null(address.inputs[0])
                    }
                    _ => false,
                }
            }
            Op::MonitorEnter => non_null(inst.inputs[0]),
            Op::MethodGroup => inst.inputs.first().is_none_or(|&v| non_null(v)),
            Op::IterationStart { .. } => self.indexed_iteration(node) && non_null(inst.inputs[0]),
            Op::IterationNext { .. } | Op::IterationValue | Op::IterationEnd { .. } => {
                matches!(self.body.definitions[&inst.inputs[0]], Definition::Instruction(start) if self.indexed_iteration(start))
            }
            _ => false,
        }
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
                let value = s.values.get(&arg).cloned().unwrap_or_default();
                observe(&mut self.result.operands, (node, index), &value);
                value
            })
            .collect();
        s.forget(id);
        let mut predicate = None;
        let mut v = match &inst.op {
            Op::Const(c) => Value::constant(c.clone()),
            Op::Receiver => receiver(),
            Op::TypeReference(_) => global(),
            Op::CaughtException | Op::Interpolate => {
                let mut v = derive(&inputs);
                v.points_to.insert(AbstractLoc::External(id));
                v
            }
            Op::Await => {
                // Only result facts from GetResult apply here. Obtaining the
                // awaiter and suspending can still throw independently.
                let mut v = derive(&inputs);
                v.nullness = Nullness::Maybe;
                let mut object = AbstractLoc::External(id);
                if let Some(result) = self.contract(node) {
                    if !exception && result.never_returns {
                        return false;
                    }
                    v.nullness = result.return_null;
                    v.truth = result.return_truth;
                    v.taint = (v.taint | result.taint_source) & !result.sanitizes;
                    if !exception && result.returns_owned {
                        object = AbstractLoc::Allocation(node);
                    }
                }
                v.points_to.insert(object);
                if matches!(object, AbstractLoc::Allocation(_)) {
                    self.acquire(s, node, &mut v);
                }
                v
            }
            Op::Copy | Op::ScopeEnter | Op::CallResult | Op::Return => {
                let mut v = inputs.first().cloned().unwrap_or_default();
                if inst.op == Op::Copy && inst.target.is_some() {
                    self.copy_tuple(s, node, &mut v);
                }
                if inst.op == Op::ScopeEnter
                    && !v
                        .points_to
                        .iter()
                        .any(|o| s.machines.contains_key(&(*o, OWNERSHIP.to_owned())))
                {
                    self.acquire(s, node, Rc::make_mut(&mut v));
                }
                if inst.op == Op::Copy
                    && inst.target.is_none()
                    && v.initialized != Initialization::Initialized
                {
                    self.result.uninitialized_reads.insert(node);
                }
                if !exception {
                    if v.symbol.is_none() {
                        Rc::make_mut(&mut v).symbol = Some(id);
                    }
                    self.result.observe_value(id, &v);
                    s.values.insert(id, v);
                }
                return true;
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
                        v.truth = presence(x, positive);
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
                    // Scalar literals and non-reference results cannot be
                    // delegate operands. Null is valid on either side.
                    if matches!(op, Binary::Add | Binary::Sub)
                        && inputs
                            .iter()
                            .all(|v| v.nullness != Nullness::NonNull || !v.points_to.is_empty())
                    {
                        v.multicast(x, *op, y);
                        let count = if *op == Binary::Add { 2 } else { 1 };
                        s.multicast_paths(id, &inputs[..count], &mut v);
                    }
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
                let mut v = (*inputs[0]).clone();
                if *safe && v.nullness != Nullness::Null {
                    v.nullness = Nullness::Maybe;
                    v.symbol = None;
                }
                v
            }
            Op::FieldAddr(_) | Op::IndexAddr => derive(&inputs),
            Op::Reference(local) => {
                let Some(v) = self.reference(s, node, local, args, exception) else {
                    return false;
                };
                v
            }
            Op::RefRead(_) | Op::RefStore | Op::RefWriteBack => {
                self.indirect(s, node, inst, &inputs)
            }
            Op::Tuple(_) => {
                let mut value = derive(&inputs);
                let object = AbstractLoc::Tuple {
                    site: node,
                    shape: node,
                };
                s.fresh(object);
                value.points_to.insert(object);
                for (i, element) in inputs.iter().enumerate() {
                    s.heap.insert(
                        Cell {
                            object,
                            member: Member::tuple(i),
                        },
                        HeapValue::new(element.clone()),
                    );
                }
                value
            }
            Op::TupleElement(index) => self.project(s, id, &inputs[0], &Member::tuple(*index)),
            Op::CallbackTarget(name) => {
                let member = self.body.symbol(node).map_or_else(
                    || Member::Field(name.clone()),
                    |symbol| Member::Bound(symbol.clone()),
                );
                let stored = self.project(s, id, &inputs[0], &member);
                if stored.has_callbacks()
                    || stored.points_to.iter().any(|loc| s.paths.contains_key(loc))
                {
                    stored
                } else {
                    (*inputs[0]).clone()
                }
            }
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
            Op::CallbackTargets { call, indirect } => {
                self.callback_targets(s, *call, &inputs, indirect)
            }
            Op::CallbackWrite { sites, members } => {
                let mut value = (*inputs[0]).clone();
                let targets = &inputs[1];
                if targets
                    .points_to
                    .iter()
                    .any(|loc| matches!(loc, AbstractLoc::Closure(site) if sites.contains(site)))
                {
                    if members.is_empty() {
                        value.join_assign(&Value::unknown(id), false);
                        value.taint |= targets.taint;
                        value.dependencies.extend(&targets.dependencies);
                    } else {
                        for object in &value.points_to {
                            for prefix in s.paths.get(object).map(Rc::as_ref).into_iter().flatten()
                            {
                                self.result.summary.writes.insert(
                                    members.iter().fold(prefix.clone(), |path, member| {
                                        path.extend(member.clone())
                                    }),
                                );
                            }
                        }
                        s.invalidate(self.body, &value, members);
                    }
                }
                value
            }
            Op::MonitorEnter => {
                if self
                    .dereference(s, node, args[0], exception, false)
                    .is_none()
                {
                    return false;
                }
                Value::default()
            }
            Op::MonitorExit => Value::default(),
            Op::IterationStart { .. } => {
                if self
                    .dereference(s, node, args[0], exception, !self.indexed_iteration(node))
                    .is_none()
                {
                    return false;
                }
                let mut iterator = derive(&inputs);
                iterator.points_to.clone_from(&inputs[0].points_to);
                iterator
            }
            Op::IterationNext { .. } | Op::IterationValue | Op::IterationEnd { .. } => {
                // Array and string iteration uses a bounds-checked index.
                // User enumerators can throw while advancing, reading or disposing.
                if exception
                    && let Definition::Instruction(start) = self.body.definitions[&args[0]]
                    && self.indexed_iteration(start)
                {
                    return false;
                }
                let mut value = derive(&inputs);
                if inst.op == Op::IterationValue {
                    value.nullness = if self
                        .body
                        .cfg
                        .node_to_local
                        .get(&node)
                        .and_then(|site| self.body.bindings.context.operations.elements.get(site))
                        .is_some_and(|ty| ty.non_null)
                    {
                        Nullness::NonNull
                    } else {
                        Nullness::Maybe
                    };
                    value.points_to.insert(AbstractLoc::External(id));
                    s.element_callbacks(&inputs[0], &Member::AnyIndex, &mut value);
                    let paths = s.paths_for(&inputs[0], &Member::AnyIndex);
                    if !paths.is_empty() {
                        s.paths.insert(AbstractLoc::External(id), Rc::new(paths));
                    }
                }
                value
            }
            Op::Cleanup { .. } => {
                self.ownership(s, node, &inputs[0], "release");
                s.invalidate(self.body, &inputs[0], &[Member::Any]);
                Value::default()
            }
            Op::Capture | Op::MethodGroup => {
                if inst.op == Op::MethodGroup
                    && !args.is_empty()
                    && self
                        .dereference(s, node, args[0], exception, false)
                        .is_none()
                {
                    return false;
                }
                let mut v = derive(&inputs);
                let loc = AbstractLoc::Closure(node);
                v.points_to.insert(loc);
                v.invocation_list = Some([loc].into());
                v
            }
            Op::ReturnCompleted => {
                let value = inputs[0].as_ref();
                s.returned_owned = !value.points_to.is_empty()
                    && value.points_to.iter().all(|loc| {
                        s.machines
                            .get(&(*loc, OWNERSHIP.into()))
                            .is_some_and(|states| states.contains("owned"))
                    });
                for &loc in &value.points_to {
                    if let AbstractLoc::Allocation(site) = loc
                        && s.machines
                            .get(&(loc, OWNERSHIP.into()))
                            .is_some_and(|states| states.contains("owned"))
                    {
                        self.result.returned_allocations.insert(site);
                    }
                }
                s.returned = Some(value.clone());
                self.escape(s, node, value, false);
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
        s.values.insert(id, Rc::new(v));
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
