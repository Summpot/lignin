//! Bind the result of a read in its declaring scope, then instantiate it
//! with the constructed receiver. Later instructions consume that type.
use super::*;
use lignin_sem::{
    cfg::{ArgumentType, ElementType, OperatorCall},
    ssa::{Bindings, Definition, SsaBody, ValueId},
};

impl Types<'_> {
    fn read_type(
        &self,
        scope: &Scope,
        ssa: &SsaBody,
        address: ValueId,
        bindings: &Bindings,
    ) -> Option<TypeRef> {
        let (owner, name, is_static) = match ssa.definitions.get(&address)? {
            Definition::FieldAddr { field, global, .. } => (
                TypeRef::Named(
                    scope.metadata_owner.clone(),
                    (0..scope.type_parameters.len())
                        .map(TypeRef::Parameter)
                        .collect(),
                ),
                field,
                *global,
            ),
            Definition::Instruction(id) => {
                let addr = &ssa.instructions[id];
                let Op::FieldAddr(name) = &addr.op else {
                    return None;
                };
                let base = addr.inputs[0];
                let qualifier = ssa
                    .cfg
                    .node_to_local
                    .get(id)
                    .and_then(|origin| bindings.context.static_members.get(origin))
                    .or_else(|| {
                        let Definition::Instruction(site) = ssa.definitions.get(&base)? else {
                            return None;
                        };
                        let Op::TypeReference(ty) = &ssa.instructions[site].op else {
                            return None;
                        };
                        Some(ty)
                    });
                match qualifier {
                    Some(ty) => (self.parse(scope, ty)?, name, true),
                    None => (
                        self.parse(scope, ssa.type_name_in(base, bindings)?)?,
                        name,
                        false,
                    ),
                }
            }
            _ => return None,
        };
        self.read(&owner, name, is_static)
    }

    pub(in crate::cfg) fn bind(
        &self,
        scope: &Scope,
        ssa: &SsaBody,
        id: Id,
        bindings: &mut Bindings,
    ) {
        let Some(&site) = ssa.cfg.node_to_local.get(&id) else {
            return;
        };
        let inst = &ssa.instructions[&id];
        let result = match &inst.op {
            Op::Load => self.read_type(scope, ssa, inst.inputs[0], bindings),
            Op::Call {
                name,
                receiver: true,
                arguments,
                ..
            } if arguments.is_empty()
                && !bindings.type_names.contains_key(&site)
                && !bindings.symbols.contains_key(&site) =>
            {
                ssa.type_name_in(inst.inputs[0], bindings)
                    .and_then(|t| self.parse(scope, t))
                    .and_then(|ty| self.invoke(&ty, name))
            }
            _ => None,
        };
        if let Some(ty) = result
            && closed(&ty)
        {
            bindings
                .type_names
                .entry(site)
                .or_insert_with(|| format!("global::{}", display(&ty)));
        }
        if let Op::IterationStart {
            asynchronous: false,
            ..
        } = inst.op
            && let Some(ty) = ssa.type_name_in(inst.inputs[0], bindings)
            && self.indexed_iteration(scope, ty)
        {
            bindings.context.operations.indexed_iterations.insert(site);
        }
        if matches!(inst.op, Op::IterationValue | Op::IndexAddr)
            && let Some(ty) = self.element_type(scope, ssa, id, bindings)
        {
            bindings.context.operations.elements.insert(
                site,
                ElementType {
                    name: display(&ty),
                    non_null: self.non_nullable_value(&ty),
                },
            );
        }
        let static_type = |input| self.parse(scope, ssa.type_name_in(input, bindings)?);
        if matches!(
            inst.op,
            Op::Call { receiver: true, .. }
                | Op::FieldAddr(_)
                | Op::IndexAddr
                | Op::MethodGroup
                | Op::IterationStart { .. }
        ) {
            if let Some(&input) = inst.inputs.first()
                && let Some(ty) = static_type(input)
            {
                if let Some(receiver) = self.receiver(&ty, &inst.op) {
                    bindings
                        .context
                        .operations
                        .value_receivers
                        .insert(site, receiver);
                }
                if let Op::Call {
                    name,
                    is_delegate: true,
                    ..
                } = &inst.op
                    && name == "Invoke"
                    && self.classes(ty).any(|(owner, _)| {
                        self.project
                            .shapes
                            .get(&owner)
                            .is_some_and(|decl| self.project.declares(&decl.scope.owner, name))
                    })
                {
                    bindings.context.operations.member_calls.insert(site);
                }
            }
        } else if matches!(inst.op, Op::Alloc { .. } | Op::Unknown)
            && let Some(ty) = static_type(ssa.results[&id])
            && self.optional(&ty)
        {
            bindings
                .context
                .operations
                .optional_constructions
                .insert(site);
        } else if let Op::Binary(op) = inst.op
            && let Some(name) = operators::metadata_name(op)
            && let [left, right] = inst.inputs.as_slice()
        {
            let inputs = [*left, *right];
            let null = inputs.map(|v| ssa.argument_type(v, bindings) == Some(ArgumentType::Null));
            let owners = inputs
                .into_iter()
                .filter_map(static_type)
                .filter_map(|ty| self.operator_owner(ty, name, null))
                .collect::<BTreeSet<_>>();
            if !owners.is_empty() {
                bindings.context.operations.operators.insert(
                    site,
                    OperatorCall {
                        name: name.into(),
                        owners,
                    },
                );
            }
        }
    }
}
