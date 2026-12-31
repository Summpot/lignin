//! Tuple values, managed references and field or index storage.

use super::*;

impl Engine<'_> {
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
        Some((inst.inputs[0], member, symbol))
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
            for i in 0..names.len() {
                let mut cell = Cell {
                    object,
                    member: Member::tuple(i),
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
            let (base, member, _) = self.address(s, inputs[0])?;
            self.dereference(
                s,
                node,
                base,
                exception,
                matches!(member, Member::AnyIndex | Member::Index(_)),
            )?;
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
                        self.event(
                            s,
                            node,
                            &inputs[1],
                            &Event::new(OWNERSHIP, "escape"),
                            !strong,
                        );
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

    pub(super) fn access(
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
        self.dereference(
            s,
            node,
            base_id,
            exception,
            matches!(member, Member::Index(_) | Member::AnyIndex),
        )?;
        if exception {
            return Some(Value::default());
        }
        let base = s.values.get(&base_id).cloned().unwrap_or_default();
        let paths = s.paths_for(&base, &member);
        if inst.op == Op::Store {
            let stored = s.values.get(&inst.inputs[1]).cloned().unwrap_or_default();
            self.result.summary.writes.extend(paths);
            let strong = base.points_to.len() == 1;
            for &object in &base.points_to {
                let cell = Cell {
                    object,
                    member: member.storage(self.body, object).into_owned(),
                };
                s.store(cell, &stored, strong);
            }
            if let Some(events) = symbol
                .as_ref()
                .and_then(|sym| self.config.store_events.get(sym))
            {
                for effect in events {
                    if effect.value.is_none() || stored.constant == effect.value {
                        self.event(s, node, &base, &effect.event, false);
                    }
                }
            }
            self.ownership(s, node, &stored, "escape");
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
