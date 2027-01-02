//! Bind the C# enumeration pattern and indexed element types.
use super::{source::Scope, types::Types, *};
use lignin_sem::ssa::{Bindings, Definition, SsaBody, TypeRef};
use std::collections::BTreeSet;

impl Types<'_> {
    pub(super) fn indexed_iteration(&self, scope: &Scope, ty: &str) -> bool {
        // The array rank is sufficient even when its element type is unavailable.
        if let Some((_, rank)) = ty
            .trim_end_matches('?')
            .strip_suffix(']')
            .and_then(|s| s.rsplit_once('['))
            && rank.chars().all(|c| c == ',')
        {
            return true;
        }
        match self.parse(scope, ty) {
            Some(TypeRef::Array(..)) => true,
            Some(TypeRef::Named(name, _)) => name == "System.String",
            _ => false,
        }
    }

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
        if let Some(enumerator) = self.pattern(collection, get) {
            let mut next = self.pattern(&enumerator, advance)?;
            let boolean =
                |ty: &TypeRef| matches!(ty, TypeRef::Named(name,_) if name=="System.Boolean");
            if asynchronous {
                let awaiter = self.pattern(&next, "GetAwaiter")?;
                if !boolean(&self.pattern(&awaiter, "IsCompleted")?) {
                    return None;
                }
                next = self.pattern(&awaiter, "GetResult")?;
            }
            return boolean(&next).then(|| self.pattern(&enumerator, "Current"))?;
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

    pub(super) fn element_type(
        &self,
        scope: &Scope,
        ssa: &SsaBody,
        id: Id,
        bindings: &Bindings,
    ) -> Option<TypeRef> {
        let inst = &ssa.instructions[&id];
        if inst.op == Op::IndexAddr {
            let ty = self.parse(scope, ssa.type_name_in(inst.inputs[0], bindings)?)?;
            match &ty {
                TypeRef::Array(_, rank) if inst.inputs.len() == rank + 1 => {
                    self.element(&ty, false)
                }
                TypeRef::Named(name, _) if name == "System.String" && inst.inputs.len() == 2 => {
                    self.element(&ty, false)
                }
                _ => None,
            }
        } else if let Some(ty) = &inst.ty {
            self.parse(scope, ty)
        } else {
            let Definition::Instruction(start) = ssa.definitions.get(&inst.inputs[0])? else {
                return None;
            };
            let start = &ssa.instructions[start];
            let Op::IterationStart { asynchronous, .. } = start.op else {
                return None;
            };
            let collection = self.parse(scope, ssa.type_name_in(start.inputs[0], bindings)?)?;
            self.element(&collection, asynchronous)
        }
    }
}
