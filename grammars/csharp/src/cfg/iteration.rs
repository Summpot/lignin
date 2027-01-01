//! Bind the C# enumeration pattern and indexed element types.
use super::{
    source::{Project, Scope},
    types::{Types, display},
    *,
};
use lignin_sem::{
    cfg::{BoundOperations, ElementType},
    flow::ExternalSummaryProvider,
    ssa::{Bindings, Definition, SsaBody, TypeRef},
};
use std::collections::BTreeSet;

impl Types<'_> {
    fn element(&self, collection: &TypeRef, asynchronous: bool) -> Option<TypeRef> {
        if !asynchronous {
            if let TypeRef::Array(element, _) = collection {
                return Some(*element.clone());
            }
            if matches!(collection,TypeRef::Named(name,_) if name=="System.String") {
                return Some(TypeRef::Named("System.Char".into(), Vec::new()));
            }
        }
        let (get, advance, interface) = if asynchronous {
            (
                "GetAsyncEnumerator",
                "MoveNextAsync",
                "System.Collections.Generic.IAsyncEnumerable`1",
            )
        } else {
            (
                "GetEnumerator",
                "MoveNext",
                "System.Collections.Generic.IEnumerable`1",
            )
        };
        if let Some(enumerator) = self.member(collection, get) {
            let mut next = self.member(&enumerator, advance)?;
            let boolean =
                |ty: &TypeRef| matches!(ty, TypeRef::Named(name,_) if name=="System.Boolean");
            if asynchronous {
                let awaiter = self.member(&next, "GetAwaiter")?;
                if !boolean(&self.member(&awaiter, "IsCompleted")?) {
                    return None;
                }
                next = self.member(&awaiter, "GetResult")?;
            }
            return boolean(&next).then(|| self.member(&enumerator, "Current"))?;
        }
        // An explicit implementation exposes its element only through the
        // unique constructed enumerable interface. Ambiguity is not a proof.
        let mut elements = BTreeSet::new();
        for ty in self.hierarchy(collection) {
            if let TypeRef::Named(name, args) = ty
                && name == interface
                && !self.project.shapes.contains_key(&name)
            {
                elements.insert(args.first()?.clone());
            }
        }
        (elements.len() == 1).then(|| elements.pop_first().unwrap())
    }
}

pub(super) fn bind(
    project: &Project,
    scope: &Scope,
    ssa: &SsaBody,
    bindings: &Bindings,
    provider: Option<&dyn ExternalSummaryProvider>,
    operations: &mut BoundOperations,
) {
    let types = Types { project, provider };
    for (&id, inst) in &ssa.instructions {
        if !matches!(inst.op, Op::IterationValue | Op::IndexAddr) {
            continue;
        }
        let Some(&site) = ssa.cfg.node_to_local.get(&id) else {
            continue;
        };
        let element = if inst.op == Op::IndexAddr {
            operators::operand_type(ssa, bindings, operations, inst.inputs[0])
                .and_then(|ty| types.parse(scope, ty))
                .and_then(|ty| match &ty {
                    TypeRef::Array(_, rank) if inst.inputs.len() == rank + 1 => {
                        types.element(&ty, false)
                    }
                    TypeRef::Named(name, _)
                        if name == "System.String" && inst.inputs.len() == 2 =>
                    {
                        types.element(&ty, false)
                    }
                    _ => None,
                })
        } else if let Some(ty) = &inst.ty {
            types.parse(scope, ty)
        } else {
            let Some(Definition::Instruction(start)) = ssa.definitions.get(&inst.inputs[0]) else {
                continue;
            };
            let start = &ssa.instructions[start];
            let Op::IterationStart { asynchronous } = start.op else {
                continue;
            };
            operators::operand_type(ssa, bindings, operations, start.inputs[0])
                .and_then(|ty| types.parse(scope, ty))
                .and_then(|ty| types.element(&ty, asynchronous))
        };
        if let Some(ty) = element {
            operations.elements.insert(
                site,
                ElementType {
                    name: display(&ty),
                    non_null: types.non_nullable_value(&ty),
                },
            );
        }
    }
}
