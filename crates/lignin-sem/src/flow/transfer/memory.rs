//! Tuple values, managed references and field or index storage.

use super::*;

impl Engine<'_> {
    fn address(&self, s: &State, addr: ValueId) -> Option<(ValueId, Member)> {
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
            return Some((*base, member));
        }
        let Definition::Instruction(site) = self.body.definitions.get(&addr)? else {
            return None;
        };
        let inst = self.body.instructions.get(site)?;
        let symbol = self.body.symbol(*site);
        let member = match &inst.op {
            Op::FieldAddr(name) => match (symbol, self.type_qualifier(inst.inputs[0])) {
                (Some(s), _) => Member::Bound(s.clone()),
                (_, Some(owner)) => Member::Static {
                    owner: owner.to_owned(),
                    name: name.clone(),
                },
                _ => Member::Field(name.clone()),
            },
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
        Some((inst.inputs[0], member))
    }

    pub(super) fn copy_tuple(&self, s: &mut State, node: Node, v: &mut Rc<Value>) {
        if !v
            .points_to
            .iter()
            .any(|o| matches!(o, AbstractLoc::Tuple { .. }))
        {
            return;
        }
        let value = Rc::make_mut(v);
        value.sources.extend(value.symbol.take());
        for object in std::mem::take(&mut value.points_to) {
            let AbstractLoc::Tuple { shape, .. } = object else {
                value.points_to.insert(object);
                continue;
            };
            let copy = AbstractLoc::Tuple { site: node, shape };
            value.points_to.insert(copy);
            if copy == object {
                continue;
            }
            let Op::Tuple(names) = &self.body.instructions[&shape].op else {
                continue;
            };
            for (field, _) in names {
                let mut cell = Cell {
                    object,
                    member: Member::Field(field.clone()),
                };
                let element = s.heap.get(&cell).cloned();
                cell.object = copy;
                if let Some(element) = element {
                    s.heap.insert(cell, element);
                } else {
                    s.heap.remove(&cell);
                }
            }
        }
    }

    pub(super) fn project(
        &self,
        s: &mut State,
        id: ValueId,
        base: &Value,
        member: &Member,
    ) -> Value {
        let mut loaded: Option<Value> = None;
        for &object in &base.points_to {
            let cell = Cell {
                object,
                member: member.storage(self.body, object).into_owned(),
            };
            let value = s
                .heap
                .get_mut(&cell)
                .map_or_else(|| Value::unknown(id), |v| v.read(id));
            if let Some(result) = &mut loaded {
                result.join_assign(&value, false);
            } else {
                loaded = Some(value);
            }
        }
        loaded.unwrap_or_else(|| Value::unknown(id))
    }

    /// Bounds are independent of receiver nullness. An array alias retains
    /// the dimensions of its allocation. Unknown indexers may always throw.
    fn in_bounds(&self, s: &State, base: ValueId, member: &Member) -> Option<bool> {
        let indices = match member {
            Member::Index(indices) => indices,
            Member::AnyIndex => return None,
            _ => return Some(true),
        };
        let mut valid = None;
        for loc in &s.values.get(&base)?.points_to {
            let AbstractLoc::Allocation(site) = loc else {
                return None;
            };
            let origin = self.body.cfg.node_to_local.get(site)?;
            let lengths = self.body.cfg.array_shapes.get(origin)?;
            if indices.len() != lengths.len() {
                return None;
            }
            let mut inside = true;
            for (index, length) in indices.iter().zip(lengths) {
                let crate::Constant::Int(i) = index else {
                    return None;
                };
                inside &= usize::try_from(*i).is_ok_and(|i| i < *length);
            }
            if valid.replace(inside).is_some_and(|v| v != inside) {
                return None;
            }
        }
        valid
    }

    fn access_receiver(
        &mut self,
        s: &mut State,
        node: Node,
        base: ValueId,
        member: &Member,
        exception: bool,
    ) -> Option<()> {
        let bounds = self.in_bounds(s, base, member);
        self.dereference(s, node, base, exception, bounds != Some(true))?;
        (exception || bounds != Some(false)).then_some(())
    }

    pub(super) fn reference(
        &mut self,
        s: &mut State,
        node: Node,
        local: &Option<crate::CfgPlace>,
        inputs: &[ValueId],
        exception: bool,
    ) -> Option<Value> {
        let mut targets = BTreeSet::new();
        if let Some(place) = local {
            targets.insert(Reference::Local(place.clone()));
        } else {
            let (base, member) = self.address(s, inputs[0])?;
            self.access_receiver(s, node, base, &member, exception)?;
            for object in s.get(base).points_to {
                targets.insert(Reference::Member(Cell {
                    object,
                    member: member.storage(self.body, object).into_owned(),
                }));
            }
        }
        Some(Value {
            nullness: Nullness::NonNull,
            references: Some(targets.into()),
            ..Value::default()
        })
    }

    pub(super) fn indirect(
        &mut self,
        s: &mut State,
        node: Node,
        inst: &Instruction<ValueId>,
        inputs: &[Rc<Value>],
    ) -> Value {
        let id = self.body.results[&node];
        let targets = inputs[0].references.as_deref();
        let strong = targets.is_some_and(|targets| targets.len() == 1);
        if inst.op == Op::RefWriteBack {
            let selected = targets.is_some_and(|targets| {
                targets.contains(&Reference::Local(inst.target.clone().unwrap()))
            });
            return match (selected, strong) {
                (true, true) => (*inputs[1]).clone(),
                (true, false) => inputs[2].join(&inputs[1], false),
                _ => (*inputs[2]).clone(),
            };
        }
        let mut result: Option<Value> = None;
        for target in targets.into_iter().flatten() {
            let value = match target {
                Reference::Local(place) => {
                    let Op::RefRead(candidates) = &inst.op else {
                        continue;
                    };
                    let Ok(index) = candidates.binary_search(place) else {
                        continue;
                    };
                    (*inputs[index + 1]).clone()
                }
                Reference::Member(cell) => {
                    let paths = s
                        .paths
                        .get(&cell.object)
                        .map(Rc::as_ref)
                        .into_iter()
                        .flatten()
                        .map(|path| path.extend(cell.member.clone()));
                    if inst.op == Op::RefStore {
                        self.result.summary.writes.extend(paths);
                        s.store(cell.clone(), &inputs[1], strong);
                        if !self.config.store_events.is_empty() {
                            let base = Value {
                                points_to: BTreeSet::from([cell.object]),
                                nullness: Nullness::NonNull,
                                ..Default::default()
                            };
                            self.store_events(s, node, &base, &cell.member, &inputs[1], !strong);
                        }
                        if self.config.transfer_on_store && strong && s.external(cell.object) {
                            self.escape(s, node, &inputs[1], false);
                        }
                        continue;
                    }
                    self.result.summary.reads.extend(paths);
                    s.heap
                        .entry(cell.clone())
                        .or_insert_with(|| HeapValue::new(Value::unknown(id)))
                        .read(id)
                }
            };
            if let Some(result) = &mut result {
                result.join_assign(&value, false);
            } else {
                result = Some(value);
            }
        }
        if inst.op == Op::RefStore {
            (*inputs[1]).clone()
        } else {
            result.unwrap_or_else(|| Value::unknown(id))
        }
    }

    fn store_events(
        &mut self,
        s: &mut State,
        node: Node,
        base: &Value,
        member: &Member,
        stored: &Value,
        may_skip: bool,
    ) {
        if let Some(events) = self.config.store_events.get(member) {
            for effect in events {
                let matches = match &effect.value {
                    None => true,
                    Some(crate::Constant::Bool(value)) => stored.truth == Some(*value),
                    Some(c) => stored.constant.as_ref() == Some(c),
                };
                if matches {
                    self.event(s, node, base, &effect.event, may_skip);
                }
            }
        }
    }

    pub(super) fn store_member(
        &mut self,
        s: &mut State,
        node: Node,
        base: &Value,
        member: &Member,
        stored: &Rc<Value>,
    ) {
        let strong = base.points_to.len() == 1;
        for &object in &base.points_to {
            let cell = Cell {
                object,
                member: member.storage(self.body, object).into_owned(),
            };
            s.store(cell, stored, strong);
        }
        self.store_events(s, node, base, member, stored, false);
        if self.config.transfer_on_store
            && !base.points_to.is_empty()
            && base.points_to.iter().all(|&object| s.external(object))
        {
            self.escape(s, node, stored, false);
        }
    }

    pub(super) fn access(
        &mut self,
        s: &mut State,
        node: Node,
        inst: &Instruction<ValueId>,
        exception: bool,
    ) -> Option<Value> {
        let id = self.body.results[&node];
        let Some((base_id, member)) = self.address(s, inst.inputs[0]) else {
            return Some(Value::unknown(id));
        };
        self.access_receiver(s, node, base_id, &member, exception)?;
        if exception {
            return Some(Value::default());
        }
        let base = s.values.get(&base_id).cloned().unwrap_or_default();
        if inst.op == Op::Load {
            match self.value_receiver(node) {
                Some(ValueReceiver::Presence) => {
                    let mut value = derive(std::slice::from_ref(&base));
                    value.truth = presence(&base, true);
                    s.predicates.insert(id, Predicate::Present(base_id, true));
                    return Some(value);
                }
                Some(ValueReceiver::Unwrap) => return Some((*base).clone()),
                _ => {}
            }
        }
        let paths = s.paths_for(&base, &member);
        if inst.op == Op::Store {
            let stored = s.values.get(&inst.inputs[1]).cloned().unwrap_or_default();
            self.result.summary.writes.extend(paths);
            self.store_member(s, node, &base, &member, &stored);
            return Some((*stored).clone());
        }
        self.result.summary.reads.extend(paths.iter().cloned());
        let mut loaded: Option<Value> = None;
        for &object in &base.points_to {
            let cell = Cell {
                object,
                member: member.storage(self.body, object).into_owned(),
            };
            let v = if member == Member::AnyIndex {
                let mut v = Value::unknown(id);
                s.element_callbacks(&base, &member, &mut v);
                v
            } else {
                if matches!(member, Member::Index(_))
                    && !s.heap.contains_key(&cell)
                    && let Some(possible) = s
                        .heap
                        .get(&Cell {
                            object,
                            member: Member::AnyIndex,
                        })
                        .cloned()
                {
                    s.heap.insert(cell.clone(), possible);
                }
                s.heap
                    .entry(cell)
                    .or_insert_with(|| HeapValue::new(Value::unknown(id)))
                    .read(id)
            };
            if let Some(result) = &mut loaded {
                result.join_assign(&v, false);
            } else {
                loaded = Some(v);
            }
        }
        let loaded = loaded.unwrap_or_else(|| Value::unknown(id));
        if !paths.is_empty() {
            for &loc in &loaded.points_to {
                Rc::make_mut(s.paths.entry(loc).or_default()).extend(paths.iter().cloned());
            }
        }
        Some(loaded)
    }
}
