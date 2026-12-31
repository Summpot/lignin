use super::*;
use crate::{
    ArgumentMode, Binary,
    ssa::{Definition, Slot},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Predicate {
    Not(ValueId),
    Present(ValueId, bool),
    Compare(ValueId, Binary, ValueId),
    Type(ValueId),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Atom {
    Symbol(ValueId),
    Literal(crate::Constant),
}

impl Atom {
    fn of(v: &Value) -> Option<Self> {
        if let Some(c) = &v.constant {
            return Some(Self::Literal(c.clone()));
        }
        v.symbol.map(Self::Symbol)
    }
}

/// Normalize complements and exchanged operands to equality or strict order.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Relation(Atom, Binary, Atom);

impl Relation {
    fn new(a: &Value, op: Binary, b: &Value) -> Option<(Self, bool)> {
        use Binary::*;
        let (a, b) = (Atom::of(a)?, Atom::of(b)?);
        Some(match op {
            Eq | Ne if b < a => (Self(b, Eq, a), op == Eq),
            Eq | Ne => (Self(a, Eq, b), op == Eq),
            Lt | Ge => (Self(a, Lt, b), op == Lt),
            Gt | Le => (Self(b, Lt, a), op == Gt),
            _ => return None,
        })
    }
    fn references(&self, v: ValueId) -> bool {
        self.0 == Atom::Symbol(v) || self.2 == Atom::Symbol(v)
    }
}

impl AbstractLoc {
    fn is_root(self) -> bool {
        matches!(self, Self::Global | Self::Receiver | Self::Parameter(_))
    }
}

/// A field known on only some paths retains its sources and taint. The next
/// read gives it a fresh identity without importing a proof from one branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HeapValue {
    value: Value,
    partial: bool,
}

impl HeapValue {
    pub fn new(value: Value) -> Self {
        Self {
            value,
            partial: false,
        }
    }

    pub fn read(&mut self, id: ValueId) -> Value {
        if self.partial {
            self.value.symbol = Some(id);
            self.value.points_to.insert(AbstractLoc::External(id));
            self.partial = false;
        }
        self.value.clone()
    }

    fn weaken(&mut self) -> bool {
        if self.partial {
            return false;
        }
        *self = Self::possible(&self.value);
        true
    }

    fn possible(v: &Value) -> Self {
        let mut value = Value::default();
        value.join_sources(v);
        Self {
            value,
            partial: true,
        }
    }

    pub fn write_possible(&mut self, value: &Value, widen: bool) -> bool {
        if self.partial {
            self.value.join_sources(value)
        } else {
            self.value.join_assign(value, widen)
        }
    }

    fn join(&mut self, other: &Self, widen: bool) -> bool {
        let changed = other.partial && self.weaken();
        self.write_possible(&other.value, widen) || changed
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct State {
    pub values: BTreeMap<ValueId, Value>,
    relations: BTreeMap<Relation, bool>,
    pub predicates: BTreeMap<ValueId, Predicate>,
    pub implications: BTreeSet<(ValueId, bool, ValueId, Nullness)>,
    pub heap: BTreeMap<Cell, HeapValue>,
    pub paths: BTreeMap<AbstractLoc, BTreeSet<AccessPath>>,
    pub machines: BTreeMap<(AbstractLoc, String), BTreeSet<String>>,
    pub events: Option<Vec<CallEvent>>,
    pub returned: Option<Value>,
    pub returned_owned: bool,
}

impl State {
    pub fn entry(body: &SsaBody, config: &FlowConfig) -> Self {
        let mut s = State {
            events: Some(Vec::new()),
            ..Default::default()
        };
        for (&id, def) in &body.definitions {
            let value = match def {
                Definition::Entry(Slot::Global) => super::transfer::global(),
                Definition::Entry(Slot::Receiver) => super::transfer::receiver(),
                Definition::Entry(Slot::Local(p)) => {
                    if let Some(i) = body.parameters.iter().position(|v| *v == id) {
                        let loc = AbstractLoc::Parameter(i);
                        let target = Target::Argument(i);
                        s.paths
                            .insert(loc, BTreeSet::from([AccessPath::new(target)]));
                        Value {
                            symbol: Some(id),
                            points_to: BTreeSet::from([loc]),
                            dependencies: BTreeSet::from([target]),
                            taint: config.parameter_taint.get(&i).copied().unwrap_or_default(),
                            initialized: if body.signature.parameters[i].mode == ArgumentMode::Out {
                                Initialization::Uninitialized
                            } else {
                                Initialization::Initialized
                            },
                            ..Value::default()
                        }
                    } else if p.temporary.is_some() || p.declaration.is_some() {
                        Value {
                            initialized: Initialization::Uninitialized,
                            symbol: Some(id),
                            ..Value::default()
                        }
                    } else {
                        Value::unknown(id)
                    }
                }
                Definition::Unknown => Value::unknown(id),
                Definition::Uninitialized => Value {
                    initialized: Initialization::Uninitialized,
                    ..Value::default()
                },
                _ => continue,
            };
            s.values.insert(id, value);
        }
        s.paths.insert(
            AbstractLoc::Global,
            BTreeSet::from([AccessPath::new(Target::Global)]),
        );
        s.paths.insert(
            AbstractLoc::Receiver,
            BTreeSet::from([AccessPath::new(Target::Receiver)]),
        );
        s
    }

    pub fn get(&self, id: ValueId) -> Value {
        self.values.get(&id).cloned().unwrap_or_default()
    }

    /// An unhandled exception has no subsequent reads. Preserve the operands
    /// of the failing instruction and the effects observable by its caller.
    pub fn unwind_input(&self, body: &SsaBody, node: Node) -> Self {
        let mut out = Self {
            machines: self.machines.clone(),
            events: self.events.clone(),
            ..Self::default()
        };
        let Some(inst) = body.instructions.get(&node) else {
            return out;
        };
        let mut copy = |id| {
            if let Some(value) = self.values.get(&id) {
                out.values.insert(id, value.clone());
            }
        };
        for &id in &inst.inputs {
            copy(id);
        }
        if matches!(inst.op, crate::Opcode::Load | crate::Opcode::Store) {
            match body.definitions[&inst.inputs[0]] {
                Definition::FieldAddr { base, .. } => copy(base),
                Definition::Instruction(site) => {
                    for &arg in &body.instructions[&site].inputs {
                        copy(arg);
                    }
                }
                _ => {}
            }
        }
        if inst.op.arguments().is_some() {
            for loc in out
                .values
                .values()
                .flat_map(|v| v.points_to.iter().copied())
                .chain([AbstractLoc::Global, AbstractLoc::Receiver])
            {
                if let Some(paths) = self.paths.get(&loc) {
                    out.paths.insert(loc, paths.clone());
                }
            }
        }
        out
    }

    /// A caller observes the accumulated effects even if a pending return
    /// was cancelled by a throwing cleanup.
    pub fn into_unwind_effects(self) -> Self {
        Self {
            machines: self.machines,
            events: self.events,
            ..Self::default()
        }
    }

    /// Keep dynamic dependencies in addition to the static live set. A
    /// boolean copy can constrain an older symbol, and a field value can
    /// remain reachable after its originating temporary is dead.
    pub fn retain_live(&mut self, body: &SsaBody, live: &BTreeSet<ValueId>) {
        let mut keep = BTreeSet::new();
        let mut work: Vec<_> = live
            .iter()
            .copied()
            .chain(body.parameters.iter().copied())
            .chain(self.heap.values().filter_map(|v| v.value.symbol))
            .chain(self.returned.as_ref().and_then(|v| v.symbol))
            .collect();
        while let Some(v) = work.pop() {
            if !keep.insert(v) {
                continue;
            }
            if let Some(value) = self.values.get(&v) {
                work.extend(value.symbol);
            }
            match self.predicates.get(&v) {
                Some(Predicate::Not(x) | Predicate::Present(x, _) | Predicate::Type(x)) => {
                    work.push(*x)
                }
                Some(Predicate::Compare(x, _, y)) => work.extend([*x, *y]),
                None => {}
            }
            for &(source, _, subject, _) in &self.implications {
                if source == v {
                    work.push(subject);
                }
            }
            match &body.definitions[&v] {
                Definition::FieldAddr { base, .. } => work.push(*base),
                Definition::Instruction(site) => {
                    let i = &body.instructions[site];
                    if matches!(
                        i.op,
                        crate::Opcode::IndexAddr
                            | crate::Opcode::FieldAddr(_)
                            | crate::Opcode::Alloc { .. }
                            | crate::Opcode::Call { .. }
                    ) {
                        work.extend(&i.inputs);
                    }
                }
                _ => {}
            }
        }
        self.values.retain(|v, _| keep.contains(v));
        self.predicates.retain(|v, _| keep.contains(v));
        self.relations.retain(|r, _| {
            [&r.0, &r.2].iter().all(|atom| match atom {
                Atom::Literal(_) => true,
                Atom::Symbol(v) => keep.contains(v),
            })
        });
        self.implications
            .retain(|(source, _, _, _)| keep.contains(source));

        // A dead load can no longer be the base of an exported access. Keeping
        // its provenance would make unrelated paths distinct at every later join.
        if self.paths.len() > body.parameters.len() + 2 {
            let objects: BTreeSet<_> = self
                .values
                .values()
                .chain(self.heap.values().map(|v| &v.value))
                .chain(&self.returned)
                .flat_map(|v| v.points_to.iter().copied())
                .collect();
            self.paths
                .retain(|loc, _| loc.is_root() || objects.contains(loc));
        }
    }

    pub fn join(&mut self, other: &Self, widen: bool, config: &FlowConfig) -> bool {
        let mut changed = false;
        let size = |s: &Self| {
            s.values.len()
                + s.heap.len()
                + s.predicates.len()
                + s.implications.len()
                + s.relations.len()
        };
        let before = size(self);
        self.values.retain(|v, a| {
            if let Some(b) = other.values.get(v) {
                changed |= a.join_assign(b, widen);
                true
            } else {
                false
            }
        });
        // Roots identify the same storage across paths. A temporary allocation
        // or external result may belong to a different loop iteration.
        self.heap.retain(|cell, a| {
            if let Some(b) = other.heap.get(cell) {
                changed |= a.join(b, widen);
                true
            } else if cell.object.is_root() {
                changed |= a.weaken();
                true
            } else {
                false
            }
        });
        for (cell, b) in &other.heap {
            if cell.object.is_root() && !self.heap.contains_key(cell) {
                self.heap
                    .insert(cell.clone(), HeapValue::possible(&b.value));
                changed = true;
            }
        }
        self.predicates
            .retain(|v, p| other.predicates.get(v) == Some(p));
        self.implications.retain(|p| other.implications.contains(p));
        self.relations
            .retain(|r, v| other.relations.get(r) == Some(v));
        changed |= size(self) != before;
        for (loc, paths) in &other.paths {
            let known = self.paths.entry(*loc).or_default();
            for path in paths {
                if !known.contains(path) {
                    known.insert(path.clone());
                    changed = true;
                }
            }
        }
        // Missing events on one path leave the object in its initial state.
        // A release from the other path alone cannot establish a must-release.
        for (key, states) in &mut self.machines {
            if !other.machines.contains_key(key) {
                changed |= states.insert(config.machines[&key.1].initial.clone());
            }
        }
        for (key, states) in &other.machines {
            let known = self.machines.entry(key.clone()).or_insert_with(|| {
                changed = true;
                BTreeSet::from([config.machines[&key.1].initial.clone()])
            });
            let count = known.len();
            known.extend(states.iter().cloned());
            changed |= known.len() != count;
        }
        if self.events != other.events {
            changed |= self.events.take().is_some();
        }
        changed |= self.returned_owned && !other.returned_owned;
        self.returned_owned &= other.returned_owned;
        match (&mut self.returned, &other.returned) {
            (Some(a), Some(b)) => changed |= a.join_assign(b, widen),
            (Some(_), None) => {
                self.returned = None;
                changed = true;
            }
            _ => {}
        }
        changed
    }

    // Re-executing a definition in a loop gives a new dynamic value. Copies
    // of the previous iteration keep their facts but lose the shared symbol.
    pub fn forget(&mut self, id: ValueId) {
        if !self.values.contains_key(&id) {
            return;
        }
        for v in self
            .values
            .values_mut()
            .chain(self.heap.values_mut().map(|v| &mut v.value))
        {
            if v.symbol == Some(id) {
                v.symbol = None;
            }
        }
        self.predicates.retain(|&v, p| {
            v != id
                && match *p {
                    Predicate::Compare(a, _, b) => a != id && b != id,
                    Predicate::Not(a) | Predicate::Present(a, _) | Predicate::Type(a) => a != id,
                }
        });
        self.implications.retain(|&(a, _, b, _)| a != id && b != id);
        self.relations.retain(|r, _| !r.references(id));
    }

    pub fn enter(&mut self, body: &SsaBody, node: Node, pred: Node) {
        let Some(phis) = body.phis.get(&node) else {
            return;
        };
        let incoming: Vec<_> = phis
            .iter()
            .filter_map(|phi| {
                if phi.slot == Slot::Memory {
                    return None;
                }
                Some((phi.result, self.get(*phi.incoming.get(&pred)?)))
            })
            .collect();
        for (id, _) in &incoming {
            self.forget(*id);
        }
        for (id, mut value) in incoming {
            if value.symbol.is_none() {
                value.symbol = Some(id);
            }
            self.values.insert(id, value);
        }
    }

    fn refine(&mut self, id: ValueId, mut f: impl FnMut(&mut Value)) {
        let symbol = self.values.get(&id).and_then(|v| v.symbol);
        if symbol.is_some() {
            for value in self
                .values
                .values_mut()
                .chain(self.heap.values_mut().map(|v| &mut v.value))
                .filter(|v| v.symbol == symbol)
            {
                f(value);
            }
        } else if let Some(value) = self.values.get_mut(&id) {
            f(value);
        }
    }

    pub fn nullness(&mut self, id: ValueId, n: Nullness) -> bool {
        if n == Nullness::Maybe {
            return true;
        }
        if let Some(old) = self.values.get(&id) {
            if old.nullness != Nullness::Maybe && old.nullness != n {
                return false;
            }
            if old.nullness == Nullness::NonNull
                && old.points_to.len() == 1
                && matches!(
                    old.points_to.first(),
                    Some(AbstractLoc::Receiver | AbstractLoc::Global)
                )
            {
                return true;
            }
            if n == Nullness::Null {
                for loc in &old.points_to {
                    if let Some(states) = self.machines.get_mut(&(*loc, OWNERSHIP.into())) {
                        states.remove("owned");
                    }
                }
            }
        }
        self.refine(id, |v| v.nullness = n);
        true
    }

    pub fn imply(&mut self, source: ValueId, truth: bool, subject: ValueId, n: Nullness) -> bool {
        let test = self.get(source);
        if let Some(value) = test.truth {
            return value != truth || self.nullness(subject, n);
        }
        self.implications
            .insert((test.symbol.unwrap_or(source), truth, subject, n));
        true
    }

    pub fn assume(&mut self, id: ValueId, truth: bool) -> bool {
        let mut pending = vec![(id, truth)];
        let mut visited = BTreeSet::new();
        while let Some((id, truth)) = pending.pop() {
            let v = self.get(id);
            if v.truth.is_some_and(|x| x != truth) {
                return false;
            }
            let key = v.symbol.unwrap_or(id);
            if !visited.insert((key, truth)) {
                continue;
            }
            self.refine(id, |v| v.truth = Some(truth));
            let constraints: Vec<_> = self
                .implications
                .iter()
                .filter(|&&(source, b, _, _)| source == key && b == truth)
                .copied()
                .collect();
            for (_, _, subject, n) in constraints {
                if !self.nullness(subject, n) {
                    return false;
                }
            }
            match self.predicates.get(&key).copied() {
                Some(Predicate::Not(x)) => pending.push((x, !truth)),
                Some(Predicate::Present(x, positive)) => {
                    if !self.nullness(
                        x,
                        if truth == positive {
                            Nullness::NonNull
                        } else {
                            Nullness::Null
                        },
                    ) {
                        return false;
                    }
                }
                Some(Predicate::Type(x)) if truth => {
                    if !self.nullness(x, Nullness::NonNull) {
                        return false;
                    }
                }
                Some(Predicate::Compare(x, op, y))
                    if !self.constrain(x, op, y, truth, &mut pending) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        true
    }

    pub fn compare(&self, x: &Value, op: Binary, y: &Value) -> Option<bool> {
        x.compare(op, y).or_else(|| {
            let (key, positive) = Relation::new(x, op, y)?;
            self.relations.get(&key).map(|&v| v == positive)
        })
    }

    fn unify_objects(&mut self, a: &Value, b: &Value) -> BTreeSet<AbstractLoc> {
        let mut points: BTreeSet<_> = a.points_to.union(&b.points_to).copied().collect();
        if points.len() != 2 || a.points_to.len() != 1 || b.points_to.len() != 1 {
            return points;
        }
        let old = points.pop_last().unwrap();
        let loc = *points.first().unwrap();
        for v in self
            .values
            .values_mut()
            .chain(self.heap.values_mut().map(|v| &mut v.value))
        {
            if v.points_to.remove(&old) {
                v.points_to.insert(loc);
            }
        }
        if let Some(paths) = self.paths.remove(&old) {
            self.paths.entry(loc).or_default().extend(paths);
        }
        let cells: Vec<_> = self
            .heap
            .keys()
            .filter(|c| c.object == old)
            .cloned()
            .collect();
        for mut cell in cells {
            let v = self.heap.remove(&cell).unwrap();
            cell.object = loc;
            self.heap
                .entry(cell)
                .and_modify(|stored| {
                    stored.join(&v, false);
                })
                .or_insert(v);
        }
        let machines: Vec<_> = self
            .machines
            .keys()
            .filter(|(o, _)| *o == old)
            .cloned()
            .collect();
        for key in machines {
            let states = self.machines.remove(&key).unwrap();
            self.machines
                .entry((loc, key.1))
                .or_default()
                .extend(states);
        }
        points
    }

    fn constrain(
        &mut self,
        x: ValueId,
        op: Binary,
        y: ValueId,
        truth: bool,
        pending: &mut Vec<(ValueId, bool)>,
    ) -> bool {
        use Binary::*;
        let (a, b) = (self.get(x), self.get(y));
        if let Some(known) = self.compare(&a, op, &b) {
            return known == truth;
        }
        if let Some((key, positive)) = Relation::new(&a, op, &b) {
            self.relations.insert(key, truth == positive);
        }
        let op = if truth {
            op
        } else {
            match op {
                Eq => Ne,
                Ne => Eq,
                Lt => Ge,
                Le => Gt,
                Gt => Le,
                Ge => Lt,
                _ => return true,
            }
        };
        if matches!(op, Eq | Ne) {
            for (id, v) in [(x, &b), (y, &a)] {
                if v.nullness == Nullness::Null {
                    return self.nullness(
                        id,
                        if op == Eq {
                            Nullness::Null
                        } else {
                            Nullness::NonNull
                        },
                    );
                }
                if let Some(t) = v.truth {
                    pending.push((id, t == (op == Eq)));
                }
                if op == Eq
                    && v.nullness == Nullness::NonNull
                    && !self.nullness(id, Nullness::NonNull)
                {
                    return false;
                }
            }
        }
        let (mut l, mut r) = (a.range, b.range);
        match op {
            Eq => {
                let Some(i) = l.intersect(r) else {
                    return false;
                };
                l = i;
                r = i;
                if let (Some(sx), Some(sy)) = (a.symbol, b.symbol)
                    && sx != sy
                {
                    let points = self.unify_objects(&a, &b);
                    self.refine(x, |v| v.points_to = points.clone());
                    self.refine(y, |v| {
                        v.symbol = Some(sx);
                        v.points_to = points.clone();
                    });
                }
            }
            Ne => {
                let exclude = |i: &mut Interval, b: Interval| {
                    if let Some(v) = b.singleton() {
                        if i.min == v {
                            i.min = i.min.saturating_add(1);
                        } else if i.max == v {
                            i.max = i.max.saturating_sub(1);
                        }
                    }
                };
                exclude(&mut l, r);
                exclude(&mut r, l);
            }
            Lt | Le => {
                let delta = i64::from(op == Lt);
                l.max = l.max.min(r.max.saturating_sub(delta));
                r.min = r.min.max(l.min.saturating_add(delta));
            }
            Ge | Gt => {
                let delta = i64::from(op == Gt);
                l.min = l.min.max(r.min.saturating_add(delta));
                r.max = r.max.min(l.max.saturating_sub(delta));
            }
            _ => return true,
        }
        self.refine(x, |v| v.range = l);
        self.refine(y, |v| v.range = r);
        true
    }

    pub fn paths_for(&self, base: &Value, member: &Member) -> BTreeSet<AccessPath> {
        base.points_to
            .iter()
            .filter_map(|o| self.paths.get(o))
            .flatten()
            .map(|p| p.extend(member.clone()))
            .collect()
    }

    pub fn invalidate(&mut self, base: &Value, members: &[Member]) {
        let mut roots = base.points_to.clone();
        for (i, member) in members.iter().enumerate() {
            if *member == Member::Any {
                break;
            }
            if i + 1 == members.len() {
                self.heap
                    .retain(|key, _| !roots.contains(&key.object) || !overlap(&key.member, member));
                return;
            }
            roots = self
                .heap
                .iter()
                .filter(|(cell, _)| roots.contains(&cell.object) && overlap(&cell.member, member))
                .flat_map(|(_, v)| v.value.points_to.iter().copied())
                .collect();
        }
        loop {
            let prev = roots.len();
            for (cell, v) in &self.heap {
                if roots.contains(&cell.object) {
                    roots.extend(&v.value.points_to);
                }
            }
            if roots.len() == prev {
                break;
            }
        }
        self.heap.retain(|cell, _| !roots.contains(&cell.object));
    }
}

pub(super) fn overlap(a: &Member, b: &Member) -> bool {
    a == b
        || matches!(
            (a, b),
            (Member::Index(_), Member::AnyIndex) | (Member::AnyIndex, Member::Index(_))
        )
}
