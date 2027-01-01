use super::*;
use crate::Operand;
use std::collections::{BTreeSet, VecDeque};

#[derive(Default)]
struct Builder {
    next: u32,
    definitions: BTreeMap<ValueId, Definition>,
    predecessors: BTreeMap<Node, Vec<Node>>,
    entries: BTreeMap<Slot, ValueId>,
    joins: BTreeMap<(Node, Slot), ValueId>,
    end: BTreeMap<(Node, Slot), ValueId>,
    incomplete: VecDeque<(Node, Slot, ValueId)>,
}

impl Builder {
    fn define(&mut self, def: Definition) -> ValueId {
        let v = ValueId(self.next);
        self.next += 1;
        self.definitions.insert(v, def);
        v
    }

    fn entry(&mut self, slot: Slot) -> ValueId {
        if let Some(&v) = self.entries.get(&slot) {
            return v;
        }
        let v = self.define(Definition::Entry(slot.clone()));
        self.entries.insert(slot, v);
        v
    }

    // Read only slots demanded by a use. A provisional definition at a
    // join breaks cycles. Straight-line runs use a stack-safe backwards walk.
    fn read(&mut self, mut node: Node, slot: Slot) -> ValueId {
        let mut path = Vec::new();
        let value = loop {
            match self
                .predecessors
                .get(&node)
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                [] => break self.entry(slot.clone()),
                [pred] => {
                    node = *pred;
                    if let Some(&value) = self.end.get(&(node, slot.clone())) {
                        break value;
                    }
                    path.push(node);
                }
                _ => {
                    if let Some(&v) = self.joins.get(&(node, slot.clone())) {
                        break v;
                    }
                    let value = self.define(Definition::Phi(node));
                    self.joins.insert((node, slot.clone()), value);
                    self.incomplete.push_back((node, slot.clone(), value));
                    break value;
                }
            }
        };
        for site in path {
            self.end.insert((site, slot.clone()), value);
        }
        value
    }

    fn complete(&mut self) -> BTreeMap<ValueId, (Node, Phi)> {
        let mut all = BTreeMap::new();
        while let Some((node, slot, result)) = self.incomplete.pop_front() {
            let mut incoming = BTreeMap::new();
            for pred in self.predecessors[&node].clone() {
                let key = (pred, slot.clone());
                let value = if let Some(&v) = self.end.get(&key) {
                    v
                } else {
                    let v = self.read(pred, slot.clone());
                    self.end.insert(key, v);
                    v
                };
                incoming.insert(pred, value);
            }
            all.insert(
                result,
                (
                    node,
                    Phi {
                        slot,
                        result,
                        incoming,
                    },
                ),
            );
        }
        all
    }
}

fn root(aliases: &BTreeMap<ValueId, ValueId>, mut id: ValueId) -> ValueId {
    while let Some(&target) = aliases.get(&id) {
        id = target;
    }
    id
}

// Removing a trivial phi can make any of its phi users trivial, including
// the backedge of a loop whose body does not change this slot.
fn simplify(phis: &mut BTreeMap<ValueId, (Node, Phi)>) -> BTreeMap<ValueId, ValueId> {
    let mut users: BTreeMap<ValueId, BTreeSet<ValueId>> = BTreeMap::new();
    for (&v, (_, phi)) in phis.iter() {
        for &arg in phi.incoming.values() {
            users.entry(arg).or_default().insert(v);
        }
    }
    let mut aliases = BTreeMap::new();
    let mut work: VecDeque<_> = phis.keys().copied().collect();
    while let Some(id) = work.pop_front() {
        let Some((_, phi)) = phis.get(&id) else {
            continue;
        };
        let mut values = phi
            .incoming
            .values()
            .map(|&v| root(&aliases, v))
            .filter(|&v| v != id);
        if let Some(first) = values.next()
            && values.all(|v| v == first)
        {
            aliases.insert(id, first);
            phis.remove(&id);
            if let Some(dependents) = users.remove(&id) {
                work.extend(dependents.iter().copied());
                users.entry(first).or_default().extend(dependents);
            }
        }
    }
    aliases
}

pub(super) fn build(
    cfg: Arc<BodyCfg>,
    signature: FunctionSignature,
    bindings: Bindings,
) -> SsaBody {
    let mut b = Builder::default();
    for e in &cfg.edges {
        if cfg.dom_intervals.contains_key(&e.from) {
            b.predecessors.entry(e.to).or_default().push(e.from);
        }
    }
    // A nonlocal copy can name a field of an implicit receiver. Bind its
    // address at entry and keep the load/store at its original control point.
    let mut addresses = BTreeMap::new();
    let mut implicit = BTreeMap::new();
    for (&node, i) in &cfg.instructions {
        let (place, store) = match (&i.op, &i.target, i.inputs.as_slice()) {
            (Opcode::Copy, Some(p), _) => (p, true),
            (Opcode::Copy, None, [Operand::Local(p)]) => (p, false),
            (Opcode::Reference(Some(p)), _, _) => (p, false),
            _ => continue,
        };
        if place.declaration.is_some()
            || place.temporary.is_some()
            || signature.parameters.iter().any(|p| p.name == place.name)
            || bindings.context.captures.contains_key(&place.name)
        {
            continue;
        }
        let Some(field) = signature.fields.get(&place.name) else {
            continue;
        };
        let address = *addresses.entry(&place.name).or_insert_with(|| {
            let base = b.entry(if field.global {
                Slot::Global
            } else {
                Slot::Receiver
            });
            b.define(Definition::FieldAddr {
                base,
                field: place.name.clone(),
                global: field.global,
            })
        });
        implicit.insert(node, (address, store, &field.ty));
    }
    let mut results = BTreeMap::new();
    let mut effects = BTreeMap::new();
    for (&node, i) in &cfg.instructions {
        let id = b.define(Definition::Instruction(node));
        results.insert(node, id);
        if !implicit.contains_key(&node)
            && let Some(dest) = &i.target
        {
            b.end.insert((node, Slot::Local(dest.clone())), id);
        }
        if i.op.writes_memory() || implicit.get(&node).is_some_and(|(_, store, _)| *store) {
            let output = b.define(Definition::Effect(node));
            b.end.insert((node, Slot::Memory), output);
            effects.insert(node, output);
        }
    }
    let mut parameters = Vec::new();
    let mut outputs = BTreeMap::new();
    for (index, param) in signature.parameters.iter().enumerate() {
        let slot = Slot::Local(CfgPlace {
            name: param.name.clone(),
            ..Default::default()
        });
        parameters.push(b.entry(slot.clone()));
        if matches!(param.mode, ArgumentMode::Ref | ArgumentMode::Out) {
            outputs.insert(index, b.read(cfg.normal_exit, slot));
        }
    }
    let mut instructions = BTreeMap::new();
    let mut memory = BTreeMap::new();
    for (&node, i) in &cfg.instructions {
        let field = implicit.get(&node);
        let mut inputs: Vec<_> = i
            .inputs
            .iter()
            .filter(|_| field.is_none_or(|(_, store, _)| *store))
            .map(|operand| match operand {
                Operand::Local(p) => {
                    let mut place = p.clone();
                    if place.temporary.is_none()
                        && place.declaration.is_none()
                        // Synthetic uses refer to the captured slot. Their
                        // source location identifies the call, not the slot.
                        && !matches!(i.op, Opcode::CallbackTargets { .. } | Opcode::CallbackWrite { .. })
                        && let Some(Symbol::Source(decl)) = cfg
                            .node_to_local
                            .get(&node)
                            .and_then(|id| bindings.symbols.get(id))
                        && decl.boundary == cfg.boundary_id
                    {
                        place.declaration = Some(decl.local);
                    }
                    b.read(node, Slot::Local(place))
                }
                Operand::Receiver => b.entry(Slot::Receiver),
                Operand::Global => b.entry(Slot::Global),
                Operand::Result(site) => results[site],
                Operand::Unknown => b.define(Definition::Unknown),
                Operand::Uninitialized => b.define(Definition::Uninitialized),
            })
            .collect();
        let instruction = if let Some(&(address, store, ty)) = field {
            inputs.insert(0, address);
            Instruction {
                op: if matches!(i.op, Opcode::Reference(_)) {
                    Opcode::Reference(None)
                } else if store {
                    Opcode::Store
                } else {
                    Opcode::Load
                },
                inputs,
                target: None,
                ty: Some(ty.clone()),
            }
        } else {
            Instruction {
                op: i.op.clone(),
                inputs,
                target: i.target.clone(),
                ty: i.ty.clone(),
            }
        };
        let reads_memory = instruction.op.reads_memory();
        instructions.insert(node, instruction);
        if reads_memory {
            memory.insert(
                node,
                MemoryAccess {
                    input: b.read(node, Slot::Memory),
                    output: effects.get(&node).copied(),
                },
            );
        }
    }
    let mut pending = b.complete();
    let aliases = simplify(&mut pending);
    b.definitions.retain(|v, _| !aliases.contains_key(v));
    let mut uses: BTreeMap<ValueId, Vec<Use>> = BTreeMap::new();
    let mut record = |input: &mut ValueId, node, predecessor, result| {
        *input = root(&aliases, *input);
        uses.entry(*input).or_default().push(Use {
            node,
            predecessor,
            result,
        });
    };
    for (&result, definition) in &mut b.definitions {
        if let Definition::FieldAddr { base, .. } = definition {
            record(base, cfg.entry, None, result);
        }
    }
    let mut phis: BTreeMap<Node, Vec<Phi>> = BTreeMap::new();
    for (node, mut phi) in pending.into_values() {
        for (&pred, arg) in &mut phi.incoming {
            record(arg, node, Some(pred), phi.result);
        }
        phis.entry(node).or_default().push(phi);
    }
    for (&node, inst) in &mut instructions {
        for arg in &mut inst.inputs {
            record(arg, node, None, results[&node]);
        }
        if let Some(access) = memory.get_mut(&node) {
            if let Some(effect) = access.output {
                for arg in &mut inst.inputs {
                    record(arg, node, None, effect);
                }
            }
            record(
                &mut access.input,
                node,
                None,
                access.output.unwrap_or(results[&node]),
            );
        }
    }
    for output in outputs.values_mut() {
        *output = root(&aliases, *output);
    }
    let mut local_types: BTreeMap<_, _> = bindings
        .context
        .captures
        .iter()
        .filter_map(|(name, cap)| {
            Some((
                CfgPlace {
                    name: name.clone(),
                    ..Default::default()
                },
                cap.ty.clone()?,
            ))
        })
        .collect();
    for param in &signature.parameters {
        if !param.ty.is_empty() {
            local_types.insert(
                CfgPlace {
                    name: param.name.clone(),
                    ..Default::default()
                },
                param.ty.clone(),
            );
        }
    }
    let mut body = SsaBody {
        cfg,
        signature,
        bindings,
        local_types,
        instructions,
        results,
        memory,
        definitions: b.definitions,
        uses,
        phis,
        parameters,
        outputs,
    };
    // Take the type of the declaration or its initializer once. Looking at
    // subsequent writes would conflate the declared type and runtime value.
    for (&node, inst) in &body.instructions {
        if let Some(target) = &inst.target
            && let Some(local) = target.declaration
            && body.cfg.node_to_local.get(&node) == Some(&local)
            && let Some(ty) = body
                .type_name(body.results[&node])
                .filter(|t| !t.is_empty())
        {
            body.local_types.insert(target.clone(), ty.to_owned());
        }
    }
    body
}
