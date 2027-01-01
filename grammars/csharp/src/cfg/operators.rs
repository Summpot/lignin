//! Bind receiver conversions and user-defined operators from static types.
//! Pattern tests (including "is null") are never overloadable.
use super::{
    source::{Project, Scope},
    *,
};
use lignin_sem::{
    cfg::{ArgumentType, BoundOperations, OperatorCall, ValueReceiver},
    ssa::{Bindings, Definition, SsaBody, TypeRef, ValueId},
};

pub(super) fn candidate(kind: K) -> bool {
    matches!(
        kind,
        K::EqualityExpr
            | K::RelationalExpr
            | K::GreaterEqualExpr
            | K::AddExpr
            | K::MulExpr
            | K::BitAndExpr
            | K::BitOrExpr
            | K::BitXorExpr
            | K::ShiftExpr
            | K::RightShiftExpr
            | K::UnsignedShiftExpr
    )
}

pub(super) fn name(decl: &ast::OperatorDecl) -> Option<&'static str> {
    let params = decl.params().ok()?;
    if children(params.syntax())
        .iter()
        .filter(|n| kind(n) == K::Parameter)
        .count()
        != 2
    {
        return None;
    }
    let symbol = spelling(decl.op().ok()?.syntax());
    let op = expr::binary(&symbol);
    if token(decl.syntax(), 3).as_deref() == Some("checked") {
        return match op {
            Binary::Add => Some("op_CheckedAddition"),
            Binary::Sub => Some("op_CheckedSubtraction"),
            Binary::Mul => Some("op_CheckedMultiply"),
            Binary::Div => Some("op_CheckedDivision"),
            _ => None,
        };
    }
    metadata_name(op)
}

fn metadata_name(op: Binary) -> Option<&'static str> {
    Some(match op {
        Binary::Eq => "op_Equality",
        Binary::Ne => "op_Inequality",
        Binary::Lt => "op_LessThan",
        Binary::Le => "op_LessThanOrEqual",
        Binary::Gt => "op_GreaterThan",
        Binary::Ge => "op_GreaterThanOrEqual",
        Binary::Add => "op_Addition",
        Binary::Sub => "op_Subtraction",
        Binary::Mul => "op_Multiply",
        Binary::Div => "op_Division",
        Binary::Rem => "op_Modulus",
        Binary::And => "op_BitwiseAnd",
        Binary::Or => "op_BitwiseOr",
        Binary::Xor => "op_ExclusiveOr",
        Binary::Shl => "op_LeftShift",
        Binary::Shr => "op_RightShift",
        Binary::UnsignedShr => "op_UnsignedRightShift",
        Binary::Other => return None,
    })
}

pub(super) fn operand_type<'a>(
    ssa: &'a SsaBody,
    bindings: &'a Bindings,
    operations: &'a BoundOperations,
    value: ValueId,
) -> Option<&'a str> {
    if let Some(ty) = ssa.type_name(value).filter(|ty| !ty.is_empty()) {
        return Some(ty);
    }
    let value = ssa.canonical(value);
    if let Some(origin) = ssa.origin(value) {
        if let Some(ty) = bindings.type_names.get(&origin) {
            return Some(ty);
        }
        if let Some(element) = operations.elements.get(&origin) {
            return Some(&element.name);
        }
    }
    let Definition::Instruction(site) = ssa.definitions.get(&value)? else {
        return None;
    };
    let inst = &ssa.instructions[site];
    if inst.op != Op::Load {
        return None;
    }
    let name = match ssa.definitions.get(inst.inputs.first()?)? {
        Definition::FieldAddr { field, .. } => field,
        Definition::Instruction(addr) => {
            let addr = &ssa.instructions[addr];
            let Op::FieldAddr(name) = &addr.op else {
                return None;
            };
            if ssa.type_name(addr.inputs[0])? != ssa.signature.owner {
                return None;
            }
            name
        }
        _ => return None,
    };
    Some(&ssa.signature.fields.get(name)?.ty)
}

impl types::Types<'_> {
    fn optional(&self, ty: &TypeRef) -> bool {
        matches!(ty, TypeRef::Named(name, args) if name == "System.Nullable`1"
            && matches!(args.as_slice(), [t] if self.non_nullable_value(t)))
    }

    fn receiver(&self, ty: &TypeRef, op: &Op) -> Option<ValueReceiver> {
        if self.optional(ty) {
            return match op {
                Op::FieldAddr(name) if name == "HasValue" => Some(ValueReceiver::Presence),
                Op::FieldAddr(name) if name == "Value" => Some(ValueReceiver::Unwrap),
                // Object.GetType is non-virtual. Calling it boxes an optional
                // value, yielding a null reference when the payload is absent.
                Op::Call {
                    name, arguments, ..
                } if name == "GetType" && arguments.is_empty() => None,
                _ => Some(ValueReceiver::Direct),
            };
        }
        self.non_nullable_value(ty).then_some(ValueReceiver::Direct)
    }
}

impl Project {
    pub fn has_operators(&self) -> bool {
        self.shapes.values().any(types::Declaration::has_operators)
    }

    pub fn bind_operations(
        &self,
        scope: &Scope,
        ssa: &SsaBody,
        bindings: &Bindings,
        provider: Option<&dyn lignin_sem::flow::ExternalSummaryProvider>,
    ) -> BoundOperations {
        let mut result = BoundOperations::default();
        let types = types::Types {
            project: self,
            provider,
        };
        iteration::bind(self, scope, ssa, bindings, provider, &mut result);
        let operators = provider.is_some() || self.has_operators();
        for (&id, inst) in &ssa.instructions {
            let Some(&site) = ssa.cfg.node_to_local.get(&id) else {
                continue;
            };
            let static_type =
                |input| types.parse(scope, operand_type(ssa, bindings, &result, input)?);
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
                    && let Some(receiver) = types.receiver(&ty, &inst.op)
                {
                    result.value_receivers.insert(site, receiver);
                }
            } else if matches!(inst.op, Op::Alloc { .. } | Op::Unknown)
                && let Some(ty) = static_type(ssa.results[&id])
                && types.optional(&ty)
            {
                result.optional_constructions.insert(site);
            } else if operators && let Op::Binary(op) = inst.op {
                let Some(name) = metadata_name(op) else {
                    continue;
                };
                let [left, right] = inst.inputs.as_slice() else {
                    continue;
                };
                let inputs = [*left, *right];
                let null = inputs.map(|v| ssa.argument_type(v) == Some(ArgumentType::Null));
                let owners = inputs
                    .into_iter()
                    .filter_map(static_type)
                    .filter_map(|ty| types.operator_owner(ty, name, null))
                    .collect::<std::collections::BTreeSet<_>>();
                if !owners.is_empty() {
                    result.operators.insert(
                        site,
                        OperatorCall {
                            name: name.into(),
                            owners,
                        },
                    );
                }
            }
        }
        result
    }
}
