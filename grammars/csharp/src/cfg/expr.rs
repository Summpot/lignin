use super::capture::{capture, local_function};
use super::*;

pub(super) fn operand(n: &Node) -> Option<Node> {
    children(n).into_iter().next()
}

fn unparen(n: &Node) -> Option<Node> {
    let parts = children(n);
    match parts.as_slice() {
        [item] if kind(item) == K::TupleItem => operand(item),
        _ => None,
    }
}

pub(super) fn member_name(tail: &Node) -> String {
    if kind(tail) == K::ConditionalAccessTail {
        return operand(tail).as_ref().map(member_name).unwrap_or_default();
    }
    token(tail, 1).unwrap_or_else(|| "[]".into())
}

pub(super) fn condition(cfg: &mut CfgBuilder<'_>, n: &Node, yes: Id, no: Id) {
    if cfg.current.is_none() {
        return;
    }
    match kind(n) {
        K::ParenExpr if let Some(inner) = unparen(n) => condition(cfg, &inner, yes, no),
        K::UnaryExpr
            if token(n, 0).as_deref() == Some("!")
                && let Some(inner) = operand(n) =>
        {
            condition(cfg, &inner, no, yes)
        }
        K::AndExpr | K::OrExpr if let [a, b] = children(n).as_slice() => {
            let right = cfg.node(None);
            if kind(n) == K::AndExpr {
                condition(cfg, a, right, no);
            } else {
                condition(cfg, a, yes, right);
            }
            cfg.resume(right);
            condition(cfg, b, yes, no);
        }
        K::LiteralExpr if matches!(spelling(n).as_str(), "true" | "false") => {
            cfg.jump(if spelling(n) == "true" { yes } else { no })
        }
        K::IsExpr => {
            if let [lhs, tail] = children(n).as_slice()
                && let Some(p) = child(tail, K::Pattern)
            {
                let value = expression(cfg, lhs);
                pattern(cfg, &p, &value, yes, no);
            } else {
                cfg.branch_on(n, V::Unknown, yes, no);
            }
        }
        _ => {
            let value = expression(cfg, n);
            cfg.branch_on(n, value, yes, no);
        }
    }
}

/// Match a single evaluation of the selector. A designation is assigned only
/// on the matching edge, before any guard or short-circuit continuation.
fn pattern(cfg: &mut CfgBuilder<'_>, n: &Node, value: &V, yes: Id, no: Id) {
    let parts = children(n);
    match kind(n) {
        K::Pattern | K::AndPattern => {
            let Some((last, rest)) = parts.split_last() else {
                cfg.branch_on(n, V::Unknown, yes, no);
                return;
            };
            for part in rest {
                let next = cfg.node(None);
                if kind(n) == K::AndPattern {
                    pattern(cfg, part, value, next, no);
                } else {
                    pattern(cfg, part, value, yes, next);
                }
                cfg.resume(next);
            }
            pattern(cfg, last, value, yes, no);
        }
        K::NegatedPattern if let [inner] = parts.as_slice() => {
            pattern(cfg, inner, value, no, yes);
        }
        K::PositionalPattern
            if let [sub] = parts.as_slice()
                && let [inner] = children(sub).as_slice()
                && kind(inner) == K::Pattern =>
        {
            pattern(cfg, inner, value, yes, no);
        }
        K::ConstantPattern if spelling(n) == "_" => cfg.jump(yes),
        K::ConstantPattern
            if let [literal] = parts.as_slice()
                && kind(literal) == K::LiteralExpr =>
        {
            let test = if spelling(literal) == "null" {
                cfg.value(n, Op::Unary(Unary::IsNull), [value.clone()])
            } else {
                let rhs = expression(cfg, literal);
                cfg.value(n, Op::Binary(Binary::Eq), [value.clone(), rhs])
            };
            cfg.branch_on(n, test, yes, no);
        }
        _ => {
            let ty = parts.iter().find(|p| kind(p) == K::Type).map(spelling);
            let designation = parts
                .iter()
                .find(|p| {
                    matches!(kind(p), K::PositionalPattern | K::PropertyPattern)
                        && declared_name(p).is_some()
                })
                .unwrap_or(n);
            if ty.as_deref() != Some("var") {
                let op = if kind(n) == K::PropertyPattern {
                    Op::Unary(Unary::Present)
                } else {
                    Op::TypeTest(ty.clone().unwrap_or_else(|| spelling(n)))
                };
                let test = cfg.value(n, op, [value.clone()]);
                let matched = cfg.node(None);
                cfg.branch_on(n, test, matched, no);
                cfg.resume(matched);
            }
            for part in &parts {
                match kind(part) {
                    K::PropertyPattern | K::PositionalPattern => {
                        match_components(cfg, part, &children(part), value, no);
                    }
                    _ => {}
                }
            }
            if matches!(
                kind(n),
                K::PropertyPattern | K::PositionalPattern | K::ListPattern
            ) {
                match_components(cfg, n, &parts, value, no);
            }
            if let Some(name) = declared_name(designation).filter(|s| s != "_") {
                let place = cfg.declare(designation, name);
                let mut copy = Inst::new(Op::Copy, [value.clone()]).bind(place);
                copy.ty = ty.filter(|s| s != "var");
                cfg.emit(designation, copy);
            }
            cfg.jump(yes);
        }
    }
}

/// Each component has its own identity. A failed component skips the rest
/// of the match, including any guard that reads its designations.
fn match_components(cfg: &mut CfgBuilder<'_>, owner: &Node, parts: &[Node], value: &V, no: Id) {
    for sub in parts {
        let (inner, field) = match kind(sub) {
            K::Subpattern => (child(sub, K::Pattern), child(sub, K::NamedType)),
            K::Pattern => (Some(sub.clone()), None),
            _ => continue,
        };
        let Some(inner) = inner else { continue };
        let extracted = if let Some(field) = field.filter(|_| kind(owner) == K::PropertyPattern) {
            let mut base = value.clone();
            for (i, name) in spelling(&field).split('.').enumerate() {
                if i != 0 {
                    let present = cfg.value(sub, Op::Unary(Unary::Present), [base.clone()]);
                    let next = cfg.node(None);
                    cfg.branch_on(sub, present, next, no);
                    cfg.resume(next);
                }
                let address = cfg.value(sub, Op::FieldAddr(name.into()), [base]);
                base = fallible(cfg, sub, Op::Load, [address]);
            }
            base
        } else {
            // Positional deconstruction can invoke user code. No alias to the
            // selector can be assumed without a bound deconstruction method.
            cfg.value(sub, Op::Unknown, [value.clone()])
        };
        let next = cfg.node(None);
        pattern(cfg, &inner, &extracted, next, no);
        cfg.resume(next);
    }
}

pub(super) fn case_test(cfg: &mut CfgBuilder<'_>, n: &Node, value: &V, yes: Id, no: Id) {
    let guard = child(n, K::WhenClause)
        .and_then(ast::WhenClause::cast)
        .and_then(|clause| clause.condition().ok());
    let matched = if guard.is_some() { cfg.node(None) } else { yes };
    if let Some(p) = child(n, K::Pattern) {
        pattern(cfg, &p, value, matched, no);
    } else {
        cfg.branch_on(n, V::Unknown, matched, no);
    }
    if let Some(guard) = guard {
        cfg.resume(matched);
        condition(cfg, guard.syntax(), yes, no);
    }
}

fn binary(token: &str) -> Binary {
    match token {
        "==" => Binary::Eq,
        "!=" => Binary::Ne,
        "<" => Binary::Lt,
        "<=" => Binary::Le,
        ">" => Binary::Gt,
        ">=" => Binary::Ge,
        "+" => Binary::Add,
        "-" => Binary::Sub,
        "*" => Binary::Mul,
        "/" => Binary::Div,
        "%" => Binary::Rem,
        "&" => Binary::And,
        "|" => Binary::Or,
        "^" => Binary::Xor,
        "<<" => Binary::Shl,
        ">>" | ">>>" => Binary::Shr,
        _ => Binary::Other,
    }
}

pub(super) fn literal(n: &Node) -> Constant {
    let s = spelling(n);
    match s.as_str() {
        "true" => Constant::Bool(true),
        "false" => Constant::Bool(false),
        "null" => Constant::Null,
        _ if s.starts_with(['"', '@']) => Constant::Text(s),
        _ => {
            let digits = s.trim_end_matches(['u', 'U', 'L', 'l']).replace('_', "");
            let number = if let Some(hex) = digits
                .strip_prefix("0x")
                .or_else(|| digits.strip_prefix("0X"))
            {
                i64::from_str_radix(hex, 16)
            } else if let Some(bits) = digits
                .strip_prefix("0b")
                .or_else(|| digits.strip_prefix("0B"))
            {
                i64::from_str_radix(bits, 2)
            } else {
                digits.parse()
            };
            number.map_or(Constant::Other(s), Constant::Int)
        }
    }
}

fn fallible(cfg: &mut CfgBuilder<'_>, n: &Node, op: Op, inputs: impl Into<Vec<V>>) -> V {
    cfg.fallible(n, Inst::new(op, inputs))
        .map_or(V::Unknown, V::Result)
}

fn choose(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    test: impl FnOnce(&mut CfgBuilder<'_>, Id, Id),
    left: impl FnOnce(&mut CfgBuilder<'_>) -> V,
    right: impl FnOnce(&mut CfgBuilder<'_>) -> V,
) -> V {
    let slot = cfg.temporary(String::new());
    cfg.if_else(
        test,
        |c| {
            let v = left(c);
            c.assign(n, slot.clone(), v);
        },
        |c| {
            let v = right(c);
            c.assign(n, slot.clone(), v);
        },
    );
    cfg.value(n, Op::Copy, [V::Local(slot)])
}

pub(super) fn expression(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    if cfg.current.is_none() {
        return V::Unknown;
    }
    match kind(n) {
        K::NameExpr => {
            let place = cfg.place(spelling(n));
            if let Some(is_static) = method_group(cfg, n) {
                return cfg.method_group(n, (!is_static).then_some(V::Receiver));
            }
            if cfg.is_reference(&place) {
                return cfg.value(n, Op::RefRead(Vec::new()), [V::Local(place)]);
            }
            local_function(cfg, n, &place)
                .unwrap_or_else(|| cfg.value(n, Op::Copy, [V::Local(place)]))
        }
        K::Expr if matches!(token(n, 0).as_deref(), Some("this" | "base")) => {
            cfg.value(n, Op::Receiver, [])
        }
        K::Expr
            if n.token_at_slot(0, text)
                .is_some_and(|t| K::from_raw(t.kind()) == K::BUILTIN) =>
        {
            cfg.value(n, Op::TypeReference(spelling(n)), [])
        }
        K::LiteralExpr | K::RawString => {
            let c = literal(n);
            let ty = match &c {
                Constant::Bool(_) => Some("bool"),
                Constant::Text(_) => Some("string"),
                Constant::Int(i)
                    if i32::try_from(*i).is_ok()
                        && !spelling(n).ends_with(['u', 'U', 'l', 'L']) =>
                {
                    Some("int")
                }
                _ => None,
            };
            let mut inst = Inst::new(Op::Const(c), []);
            inst.ty = ty.map(str::to_owned);
            cfg.emit(n, inst).map_or(V::Unknown, V::Result)
        }
        K::Type | K::NamedType | K::TypeArgs | K::Directive => V::Unknown,
        K::InterpolatedString | K::VerbatimInterpolation => {
            let mut inputs = Vec::new();
            interpolation_inputs(cfg, n, &mut inputs);
            let mut inst = Inst::new(Op::Interpolate, inputs);
            inst.ty = Some("string".into());
            cfg.emit(n, inst).map_or(V::Unknown, V::Result)
        }
        K::ThrowExpr => {
            let value = operand(n).map(|v| expression(cfg, &v));
            cfg.throw_value(n, value);
            V::Unknown
        }
        K::LambdaExpr | K::AnonymousMethod => capture(cfg, n),
        K::CallExpr | K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
            let mut skip = None;
            let value = chain(cfg, n, &mut skip);
            let Some(null) = skip else {
                return value;
            };
            let slot = cfg.temporary(String::new());
            let done = cfg.node(None);
            cfg.assign(n, slot.clone(), value);
            cfg.jump(done);
            cfg.resume(null);
            let absent = cfg.value(n, Op::Const(Constant::Null), []);
            cfg.assign(n, slot.clone(), absent);
            cfg.join(done);
            cfg.value(n, Op::Copy, [V::Local(slot)])
        }
        K::NewExpr => creation(cfg, n),
        K::InitList | K::CollectionExpr => {
            let instance = cfg.construct(n, "[]".into(), vec![]);
            array_elements(cfg, n, &instance, &mut Vec::new());
            instance
        }
        K::AndExpr | K::OrExpr | K::IsExpr => choose(
            cfg,
            n,
            |c, y, f| condition(c, n, y, f),
            |c| c.value(n, Op::Const(Constant::Bool(true)), []),
            |c| c.value(n, Op::Const(Constant::Bool(false)), []),
        ),
        K::ConditionalExpr => {
            let parts = children(n);
            let [test, tail] = parts.as_slice() else {
                return V::Unknown;
            };
            let arms = children(tail);
            let [a, b] = arms.as_slice() else {
                return V::Unknown;
            };
            choose(
                cfg,
                n,
                |c, y, f| condition(c, test, y, f),
                |c| expression(c, a),
                |c| expression(c, b),
            )
        }
        K::SwitchExpr => switch_expression(cfg, n),
        K::CoalesceExpr | K::AssignmentExpr => assignment(cfg, n),
        K::AwaitExpr => {
            let value = operand(n).map_or(V::Unknown, |v| expression(cfg, &v));
            fallible(cfg, n, Op::Await, [value])
        }
        K::UpdateExpr | K::UnaryExpr => {
            let Some(inner) = operand(n) else {
                return V::Unknown;
            };
            let post = kind(n) == K::UpdateExpr;
            let op = token(n, usize::from(post)).unwrap_or_default();
            if op == "ref" {
                return match location(cfg, &inner) {
                    Some(Destination::Local(place)) => cfg.value(n, Op::Reference(Some(place)), []),
                    Some(Destination::Address(addr)) => {
                        fallible(cfg, n, Op::Reference(None), [addr])
                    }
                    Some(Destination::Reference(addr)) => addr,
                    None => expression(cfg, &inner),
                };
            }
            if matches!(op.as_str(), "++" | "--") {
                let Some(dest) = location(cfg, &inner) else {
                    return V::Unknown;
                };
                let old = read(cfg, &inner, &dest);
                let one = cfg.value(n, Op::Const(Constant::Int(1)), []);
                let value = cfg.value(
                    n,
                    Op::Binary(if op == "++" { Binary::Add } else { Binary::Sub }),
                    [old.clone(), one],
                );
                write(cfg, n, dest, value.clone());
                if post { old } else { value }
            } else {
                let value = expression(cfg, &inner);
                let unary = match op.as_str() {
                    "!" if !post => Unary::Not,
                    "-" => Unary::Neg,
                    "~" => Unary::Complement,
                    "!" | "+" => return value,
                    _ => Unary::Other,
                };
                cfg.value(n, Op::Unary(unary), [value])
            }
        }
        K::AsExpr | K::CastExpr => {
            let parts = children(n);
            let [a, b] = parts.as_slice() else {
                return V::Unknown;
            };
            if kind(n) == K::CastExpr {
                let value = expression(cfg, b);
                return fallible(
                    cfg,
                    n,
                    Op::Cast {
                        ty: spelling(a),
                        safe: false,
                    },
                    [value],
                );
            }
            let value = expression(cfg, a);
            let op = Op::Cast {
                ty: spelling(b).trim_start_matches("as").into(),
                safe: true,
            };
            cfg.value(n, op, [value])
        }
        K::MulExpr
        | K::AddExpr
        | K::ShiftExpr
        | K::UnsignedShiftExpr
        | K::RightShiftExpr
        | K::GreaterEqualExpr
        | K::RelationalExpr
        | K::EqualityExpr
        | K::BitAndExpr
        | K::BitOrExpr
        | K::BitXorExpr => {
            let parts = children(n);
            let [a, b] = parts.as_slice() else {
                return V::Unknown;
            };
            let l = expression(cfg, a);
            let r = expression(cfg, b);
            let op = match kind(n) {
                K::GreaterEqualExpr => Binary::Ge,
                K::UnsignedShiftExpr | K::RightShiftExpr => Binary::Shr,
                _ => binary(token(n, 1).as_deref().unwrap_or_default()),
            };
            if matches!(op, Binary::Div | Binary::Rem) {
                fallible(cfg, n, Op::Binary(op), [l, r])
            } else if matches!(
                op,
                Binary::Eq | Binary::Ne | Binary::Lt | Binary::Le | Binary::Gt | Binary::Ge
            ) {
                let mut test = Inst::new(Op::Binary(op), [l, r]);
                test.ty = Some("bool".into());
                cfg.emit(n, test).map_or(V::Unknown, V::Result)
            } else {
                cfg.value(n, Op::Binary(op), [l, r])
            }
        }
        K::ParenExpr if let Some(inner) = unparen(n) => expression(cfg, &inner),
        K::ParenExpr => tuple::literal(cfg, n),
        _ => {
            let inputs: Vec<_> = children(n).iter().map(|p| expression(cfg, p)).collect();
            if inputs.len() == 1 || kind(n) == K::ExprList {
                inputs.into_iter().last().unwrap_or(V::Unknown)
            } else {
                cfg.value(n, Op::Unknown, inputs)
            }
        }
    }
}

fn interpolation_inputs(cfg: &mut CfgBuilder<'_>, n: &Node, inputs: &mut Vec<V>) {
    for part in children(n) {
        match kind(&part) {
            K::Interpolation | K::RawHole => {
                for expr in children(&part) {
                    inputs.push(expression(cfg, &expr));
                }
            }
            K::RegularInterpolation | K::RawInterpolation | K::Hole | K::VerbatimHole => {
                interpolation_inputs(cfg, &part, inputs)
            }
            _ => {}
        }
    }
}

pub(super) fn location(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Destination> {
    match kind(n) {
        K::NameExpr => {
            let place = cfg.place(spelling(n));
            Some(if cfg.is_reference(&place) {
                Destination::Reference(cfg.value(n, Op::Copy, [V::Local(place)]))
            } else {
                Destination::Local(place)
            })
        }
        K::DeclaredValue => Some(Destination::Local(cfg.declare(n, token(n, 1)?))),
        K::ParenExpr => location(cfg, &unparen(n)?),
        K::MemberExpr | K::IndexExpr => {
            let parts = children(n);
            let [base, tail] = parts.as_slice() else {
                return None;
            };
            let base = match static_owner(cfg, n) {
                Some(ty) => cfg.value(base, Op::TypeReference(ty), []),
                None => expression(cfg, base),
            };
            Some(Destination::Address(address(cfg, n, base, tail)))
        }
        _ => None,
    }
}

fn read(cfg: &mut CfgBuilder<'_>, n: &Node, dest: &Destination) -> V {
    match dest {
        Destination::Local(p) => cfg.value(n, Op::Copy, [V::Local(p.clone())]),
        Destination::Address(a) => fallible(cfg, n, Op::Load, [a.clone()]),
        Destination::Reference(a) => cfg.value(n, Op::RefRead(Vec::new()), [a.clone()]),
    }
}

pub(super) fn write(cfg: &mut CfgBuilder<'_>, n: &Node, dest: Destination, v: V) {
    match dest {
        Destination::Local(p) => {
            cfg.assign(n, p, v);
        }
        Destination::Address(a) => {
            fallible(cfg, n, Op::Store, [a, v]);
        }
        Destination::Reference(a) => {
            cfg.value(n, Op::RefStore, [a, v]);
        }
    }
}

fn assignment(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let parts = children(n);
    let [lhs, rhs] = parts.as_slice() else {
        return V::Unknown;
    };
    let op = token(n, 1).unwrap_or_default();
    if op == "="
        && kind(lhs) == K::NameExpr
        && kind(rhs) == K::UnaryExpr
        && token(rhs, 0).as_deref() == Some("ref")
    {
        let value = expression(cfg, rhs);
        return cfg.assign(n, cfg.place(spelling(lhs)), value);
    }
    if op == "=" && kind(lhs) == K::ParenExpr && unparen(lhs).is_none() {
        return tuple::assignment(cfg, lhs, rhs);
    }
    let dest = if kind(n) == K::AssignmentExpr {
        location(cfg, lhs)
    } else {
        None
    };
    // An ordinary store checks its receiver after the RHS. Compound stores
    // evaluate the address once and read the old value before the RHS.
    let old = if op == "=" && dest.is_some() {
        V::Unknown
    } else if let Some(d) = &dest {
        read(cfg, lhs, d)
    } else {
        expression(cfg, lhs)
    };
    if kind(n) == K::CoalesceExpr || op == "??=" {
        let present = cfg.value(lhs, Op::Unary(Unary::Present), [old.clone()]);
        return choose(
            cfg,
            n,
            |c, y, f| c.branch_on(lhs, present, y, f),
            |_| old,
            |c| {
                let v = expression(c, rhs);
                if let Some(d) = dest {
                    write(c, n, d, v.clone());
                }
                v
            },
        );
    }
    let mut value = expression(cfg, rhs);
    if op != "=" {
        value = cfg.value(
            n,
            Op::Binary(binary(op.trim_end_matches('='))),
            [old, value],
        );
    }
    if let Some(d) = dest {
        write(cfg, n, d, value.clone());
    }
    value
}

fn switch_expression(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let parts = children(n);
    let [value, tail] = parts.as_slice() else {
        return V::Unknown;
    };
    let selector = expression(cfg, value);
    cfg.value(n, Op::Switch, [selector.clone()]);
    let slot = cfg.temporary(String::new());
    let done = cfg.node(None);
    for arm in children(tail).into_iter().filter_map(ast::SwitchArm::cast) {
        let scope = cfg.scope();
        let next = cfg.node(None);
        let matched = cfg.node(None);
        case_test(cfg, arm.syntax(), &selector, matched, next);
        cfg.resume(matched);
        if let Ok(value) = arm.value() {
            let v = expression(cfg, value.syntax());
            cfg.assign(n, slot.clone(), v);
        }
        cfg.leave_scope(scope);
        cfg.jump(done);
        cfg.resume(next);
    }
    if let Some(unmatched) = cfg.current.take() {
        cfg.transfer(unmatched, cfg.routes.thrown, Edge::Exceptional);
    }
    cfg.resume(done);
    cfg.value(n, Op::Copy, [V::Local(slot)])
}

/// All suffixes in one conditional-access chain share the same null continuation.
/// Parentheses and argument expressions begin independent chains.
fn chain(cfg: &mut CfgBuilder<'_>, n: &Node, skip: &mut Option<Id>) -> V {
    match kind(n) {
        K::CallExpr => {
            let site = cfg.local(n);
            if site.is_some_and(|id| cfg.context.conditional_calls.get(&id) == Some(&false)) {
                return V::Unknown;
            }
            let Some(call) = ast::CallExpr::cast(n.clone()) else {
                return V::Unknown;
            };
            let (Ok(callee), Ok(args)) = (call.lhs(), call.op()) else {
                return V::Unknown;
            };
            let mut callee = syntax(callee);
            if kind(&callee) == K::InstantiationExpr
                && let Some(base) = operand(&callee)
            {
                callee = base;
            }
            let mut callback = None;
            let (receiver, name) =
                if matches!(kind(&callee), K::MemberExpr | K::ConditionalAccessExpr)
                    && let [base, tail] = children(&callee).as_slice()
                    && (kind(tail) == K::MemberTail || child(tail, K::MemberTail).is_some())
                {
                    let receiver = if site.is_some_and(|id| cfg.context.static_calls.contains(&id))
                    {
                        None
                    } else {
                        Some(eval_receiver(
                            cfg,
                            base,
                            kind(&callee) == K::ConditionalAccessExpr,
                            skip,
                        ))
                    };
                    let name = member_name(tail);
                    if let Some(id) = site
                        && matches!(name.as_str(), "IsNullOrEmpty" | "IsNullOrWhiteSpace")
                        && base.token_at_slot(0, text).is_some_and(|t| {
                            K::from_raw(t.kind()) == K::BUILTIN && t.text(text) == "string"
                        })
                        && args.items().flatten().count() == 1
                    {
                        use lignin_sem::flow::{Conditional, FunctionSummary, Nullness, Target};
                        cfg.intrinsic_calls.insert(
                            id,
                            FunctionSummary {
                                is_static: true,
                                no_throw: true,
                                return_null: Nullness::NonNull,
                                conditions: [Conditional {
                                    condition: Target::Result,
                                    truth: false,
                                    subject: Target::Argument(0),
                                    nullness: Nullness::NonNull,
                                }]
                                .into(),
                                ..Default::default()
                            },
                        );
                    }
                    let receiver = receiver.map(|base| cfg.callback_target(&callee, base, &name));
                    (receiver, name)
                } else if kind(&callee) == K::NameExpr {
                    let name = spelling(&callee);
                    if name == "nameof" {
                        return cfg.value(
                            n,
                            Op::Const(Constant::Text(spelling(args.syntax()))),
                            [],
                        );
                    }
                    let place = cfg.place(name.clone());
                    callback = local_function(cfg, &callee, &place);
                    if callback.is_none()
                        && (place.declaration.is_some()
                            || cfg.context.captures.contains_key(&name)
                            || site.is_some_and(|id| cfg.context.value_calls.contains(&id)))
                    {
                        (Some(expression(cfg, &callee)), "Invoke".into())
                    } else {
                        (None, name)
                    }
                } else {
                    (Some(chain(cfg, &callee, skip)), String::new())
                };
            let args = arguments(cfg, &args);
            cfg.invoke_with_callback(n, receiver, name, args, callback)
        }
        K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
            let parts = children(n);
            let [lhs, tail] = parts.as_slice() else {
                return V::Unknown;
            };
            if let Some(is_static) = method_group(cfg, n) {
                let receiver = (!is_static).then(|| eval_receiver(cfg, lhs, false, skip));
                return cfg.method_group(n, receiver);
            }
            let value = match static_owner(cfg, n) {
                Some(ty) => cfg.value(lhs, Op::TypeReference(ty), []),
                None => eval_receiver(cfg, lhs, kind(n) == K::ConditionalAccessExpr, skip),
            };
            let addr = address(cfg, n, value, tail);
            fallible(cfg, n, Op::Load, [addr])
        }
        _ => expression(cfg, n),
    }
}

fn method_group(cfg: &CfgBuilder<'_>, n: &Node) -> Option<bool> {
    if cfg.context.method_groups.is_empty() {
        return None;
    }
    cfg.context.method_groups.get(&cfg.local(n)?).copied()
}

fn static_owner(cfg: &CfgBuilder<'_>, n: &Node) -> Option<String> {
    if cfg.context.static_members.is_empty() {
        return None;
    }
    cfg.context.static_members.get(&cfg.local(n)?).cloned()
}

fn address(cfg: &mut CfgBuilder<'_>, n: &Node, base: V, tail: &Node) -> V {
    let inner = child(tail, K::IndexTail);
    let tail = inner.as_ref().unwrap_or(tail);
    if kind(tail) == K::IndexTail {
        let mut inputs = vec![base];
        for index in children(tail).into_iter().filter_map(ast::Argument::cast) {
            if let Ok(value) = index.value() {
                inputs.push(expression(cfg, value.syntax()));
            }
        }
        cfg.value(n, Op::IndexAddr, inputs)
    } else {
        cfg.value(n, Op::FieldAddr(member_name(tail)), [base])
    }
}

fn eval_receiver(
    cfg: &mut CfgBuilder<'_>,
    base: &Node,
    conditional: bool,
    skip: &mut Option<Id>,
) -> V {
    let value = chain(cfg, base, skip);
    if conditional {
        let null = *skip.get_or_insert_with(|| cfg.node(None));
        let present = cfg.node(None);
        let test = cfg.value(base, Op::Unary(Unary::Present), [value.clone()]);
        cfg.branch_on(base, test, present, null);
        cfg.resume(present);
    }
    value
}

pub(super) fn arguments(cfg: &mut CfgBuilder<'_>, args: &ast::CallArgs) -> Vec<CallArgument> {
    let mut result = Vec::new();
    for arg in args.items().flatten() {
        let Some(site) = cfg.local(arg.syntax()) else {
            continue;
        };
        let Ok(value) = arg.value() else {
            continue;
        };
        let value = value.syntax();
        let mode = match kind(value) {
            K::OutValue => ArgumentMode::Out,
            K::RefValue if token(value, 0).as_deref() == Some("in") => ArgumentMode::In,
            K::RefValue => ArgumentMode::Ref,
            _ => ArgumentMode::Value,
        };
        let expr = if mode == ArgumentMode::Value {
            value.clone()
        } else {
            let Some(inner) = operand(value) else {
                continue;
            };
            inner
        };
        let write = if matches!(mode, ArgumentMode::Out | ArgumentMode::Ref) {
            location(cfg, &expr)
        } else {
            None
        };
        let value = if mode == ArgumentMode::Out {
            V::Uninitialized
        } else if let Some(d) = &write {
            read(cfg, &expr, d)
        } else {
            expression(cfg, &expr)
        };
        let name = arg
            .label()
            .and_then(|label| label.name().ok())
            .map(|t| t.text(text).to_owned());
        result.push(CallArgument {
            info: CfgArgument {
                syntax: site,
                name,
                mode,
            },
            value,
            write,
        });
    }
    result
}

fn creation(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let Some(creation) = operand(n) else {
        return V::Unknown;
    };
    let mut args = vec![];
    let mut ty = String::new();
    let mut initializer = None;
    let mut array = false;
    if kind(&creation) == K::InitList {
        initializer = Some(creation);
    } else {
        for part in children(&creation) {
            match kind(&part) {
                K::CallArgs => {
                    if let Some(list) = ast::CallArgs::cast(part) {
                        args = arguments(cfg, &list);
                    }
                }
                K::Dimension => {
                    array = true;
                    ty.push('[');
                    for child in part.children_with_tokens(text) {
                        match child {
                            SyntaxElement::Node(expr) => {
                                expression(cfg, &expr);
                            }
                            SyntaxElement::Token(t) if t.text(text) == "," => ty.push(','),
                            _ => {}
                        }
                    }
                    ty.push(']');
                }
                K::InitList => initializer = Some(part),
                _ => ty = spelling(&part),
            }
        }
    }
    if args.len() == 1
        && let Some(site) = cfg.local(n)
        && matches!(
            ty.trim_start_matches("global::")
                .trim_start_matches("System.")
                .split('<')
                .next(),
            Some("Action" | "Func" | "Predicate" | "Comparison" | "Converter" | "EventHandler")
        )
    {
        // A delegate constructor wraps its target without invoking it.
        use lignin_sem::flow::{FunctionSummary, Target};
        cfg.intrinsic_calls.insert(
            site,
            FunctionSummary {
                return_alias: Some(Target::Argument(0)),
                ..Default::default()
            },
        );
    }
    let instance = cfg.construct(n, ty, args);
    if let Some(init) = initializer {
        if array {
            array_elements(cfg, &init, &instance, &mut Vec::new());
            return instance;
        }
        for item in children(&init) {
            if let Some(value) = child(&item, K::AssignmentExpr)
                && let [lhs, rhs] = children(&value).as_slice()
                && kind(lhs) == K::NameExpr
            {
                let address = cfg.value(lhs, Op::FieldAddr(spelling(lhs)), [instance.clone()]);
                let v = expression(cfg, rhs);
                cfg.value(&value, Op::Store, [address, v]);
            } else {
                expression(cfg, &item);
            }
        }
    }
    instance
}

fn array_elements(cfg: &mut CfgBuilder<'_>, init: &Node, instance: &V, indices: &mut Vec<V>) {
    for (i, item) in children(init)
        .into_iter()
        .filter(|item| matches!(kind(item), K::InitItem | K::CollectionElement))
        .enumerate()
    {
        let index = cfg.value(&item, Op::Const(Constant::Int(i as i64)), []);
        indices.push(index);
        if let Some(nested) = child(&item, K::InitList) {
            array_elements(cfg, &nested, instance, indices);
        } else {
            let value = expression(cfg, &item);
            let mut address = vec![instance.clone()];
            address.extend_from_slice(indices);
            let address = cfg.value(&item, Op::IndexAddr, address);
            cfg.value(&item, Op::Store, [address, value]);
        }
        indices.pop();
    }
}

pub(super) fn declared_name(n: &Node) -> Option<String> {
    match kind(n) {
        K::LambdaExprParams => token(n, 0),
        K::LambdaParam | K::Parameter => token(n, 3),
        K::VariableName | K::ForeachStmtVariable => token(n, 0),
        K::DeclaredValue => token(n, 1),
        K::CatchBinding => token(n, 2),
        K::TypedPattern | K::PropertyPattern | K::ListPattern => token(n, 3),
        K::PositionalPattern => token(n, 4),
        _ => None,
    }
}
