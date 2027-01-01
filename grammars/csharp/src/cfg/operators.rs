//! Bind receiver conversions and user-defined operators from static types.
//! Pattern tests (including "is null") are never overloadable.
use super::{source::Project, *};
use lignin_sem::{cfg::ValueReceiver, ssa::TypeRef};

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

pub(super) fn metadata_name(op: Binary) -> Option<&'static str> {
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

impl types::Types<'_> {
    pub(super) fn optional(&self, ty: &TypeRef) -> bool {
        matches!(ty, TypeRef::Named(name, args) if name == "System.Nullable`1"
            && matches!(args.as_slice(), [t] if self.non_nullable_value(t)))
    }

    pub(super) fn receiver(&self, ty: &TypeRef, op: &Op) -> Option<ValueReceiver> {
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
}
