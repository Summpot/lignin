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
    let mut work = vec![(n.clone(), None, yes, no)];
    while let Some((mut current, start, mut yes, mut no)) = work.pop() {
        if let Some(start) = start {
            cfg.resume(start);
        }
        if cfg.current.is_none() {
            cfg.omit(&current);
            continue;
        }
        loop {
            match kind(&current) {
                K::ParenExpr if let Some(inner) = unparen(&current) => current = inner,
                K::UnaryExpr
                    if token(&current, 0).as_deref() == Some("!")
                        && let Some(inner) = operand(&current) =>
                {
                    std::mem::swap(&mut yes, &mut no);
                    current = inner;
                }
                K::AndExpr | K::OrExpr if let [a, b] = children(&current).as_slice() => {
                    let right = cfg.node(None);
                    work.push((b.clone(), Some(right), yes, no));
                    if kind(&current) == K::AndExpr {
                        yes = right;
                    } else {
                        no = right;
                    }
                    current = a.clone();
                }
                K::LiteralExpr if matches!(spelling(&current).as_str(), "true" | "false") => {
                    cfg.jump(if spelling(&current) == "true" {
                        yes
                    } else {
                        no
                    });
                    break;
                }
                K::IsExpr => {
                    if let [lhs, tail] = children(&current).as_slice()
                        && let Some(p) = child(tail, K::Pattern)
                    {
                        let value = expression(cfg, lhs);
                        pattern(cfg, &p, &value, yes, no);
                    } else {
                        cfg.branch_on(&current, V::Unknown, yes, no);
                    }
                    break;
                }
                _ => {
                    let value = expression(cfg, &current);
                    cfg.branch_on(&current, value, yes, no);
                    break;
                }
            }
        }
    }
}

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

pub(super) fn binary(token: &str) -> Binary {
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
        ">>" => Binary::Shr,
        ">>>" => Binary::UnsignedShr,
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
    let mut inst = Inst::new(op, inputs);
    if inst.op == Op::Load
        && let Some(site) = cfg.local(n)
        && let Some(element) = cfg.context.operations.elements.get(&site)
    {
        inst.ty = Some(element.name.clone());
    }
    cfg.fallible(n, inst).map_or(V::Unknown, V::Result)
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

mod eval;
pub(super) use eval::{arguments, contextual_expression, expression};

fn core_expression(cfg: &mut CfgBuilder<'_>, n: &Node, target: Option<&str>) -> V {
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
        K::NewExpr => creation(cfg, n, target),
        K::DefaultExpr => {
            let ty = child(n, K::Type)
                .map(|t| spelling(&t))
                .or_else(|| target.map(str::to_owned));
            let op = if cfg
                .local(n)
                .is_some_and(|id| cfg.context.operations.optional_constructions.contains(&id))
            {
                Op::Const(Constant::Null)
            } else {
                Op::Unknown
            };
            let mut value = Inst::new(op, []);
            value.ty = ty;
            cfg.emit(n, value).map_or(V::Unknown, V::Result)
        }
        K::InitList | K::CollectionExpr => {
            let instance = cfg.construct(n, "[]".into(), vec![]);
            initialize_array(cfg, n, n, &instance);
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
                        fallible(cfg, &inner, Op::Reference(None), [addr])
                    }
                    Some(Destination::Reference(addr)) => addr,
                    None => expression(cfg, &inner),
                };
            }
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
        }
        K::AsExpr | K::CastExpr => {
            let parts = children(n);
            let [a, b] = parts.as_slice() else {
                return V::Unknown;
            };
            if kind(n) == K::CastExpr {
                let value = expression(cfg, b);
                let ty = spelling(a);
                // The predefined object conversion is identity, reference
                // widening, or boxing. It cannot fail a runtime type test.
                let widens = matches!(ty.as_str(), "object" | "global::System.Object");
                let op = Op::Cast { ty, safe: false };
                return if widens {
                    cfg.value(n, op, [value])
                } else {
                    fallible(cfg, n, op, [value])
                };
            }
            let value = expression(cfg, a);
            let op = Op::Cast {
                ty: spelling(b).trim_start_matches("as").into(),
                safe: true,
            };
            cfg.value(n, op, [value])
        }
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
            let base = match static_owner(cfg, n, base) {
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
    if op == "=" && kind(lhs) == K::Deconstruction {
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

fn method_group(cfg: &CfgBuilder<'_>, n: &Node) -> Option<bool> {
    if cfg.context.method_groups.is_empty() {
        return None;
    }
    cfg.context.method_groups.get(&cfg.local(n)?).copied()
}

fn static_owner(cfg: &CfgBuilder<'_>, n: &Node, base: &Node) -> Option<String> {
    if !cfg.context.static_members.is_empty()
        && let Some(owner) = cfg
            .local(n)
            .and_then(|id| cfg.context.static_members.get(&id))
    {
        return Some(owner.clone());
    }
    // A constructed name qualifying a member denotes a type. Keep its
    // arguments for binding, including on the left side of an assignment.
    (kind(base) == K::InstantiationExpr).then(|| spelling(base))
}

fn index_values(tail: &Node) -> Option<Vec<Node>> {
    let inner = child(tail, K::IndexTail);
    let tail = inner.as_ref().unwrap_or(tail);
    (kind(tail) == K::IndexTail).then(|| {
        children(tail)
            .into_iter()
            .filter_map(ast::Argument::cast)
            .filter_map(|index| index.value().ok().map(syntax))
            .collect()
    })
}

fn address(cfg: &mut CfgBuilder<'_>, n: &Node, base: V, tail: &Node) -> V {
    if let Some(indices) = index_values(tail) {
        let mut inputs = vec![base];
        inputs.extend(indices.iter().map(|value| expression(cfg, value)));
        cfg.value(n, Op::IndexAddr, inputs)
    } else {
        cfg.value(n, Op::FieldAddr(member_name(tail)), [base])
    }
}

fn creation(cfg: &mut CfgBuilder<'_>, n: &Node, target: Option<&str>) -> V {
    let Some(creation) = operand(n) else {
        return V::Unknown;
    };
    let mut args = vec![];
    let mut ty = if kind(&creation) == K::TargetCreation {
        target.unwrap_or_default().to_owned()
    } else {
        String::new()
    };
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
                    if !array && let Some(site) = cfg.local(n) {
                        let dims: Option<Vec<_>> = children(&part)
                            .iter()
                            .map(|expr| match literal(expr) {
                                Constant::Int(i) => usize::try_from(i).ok(),
                                _ => None,
                            })
                            .collect();
                        if let Some(dims) = dims.filter(|d| !d.is_empty()) {
                            cfg.array_shapes.insert(site, dims);
                        }
                    }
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
                _ => {
                    ty = spelling(&part);
                    if kind(&creation) == K::ObjectCreation
                        && token(&creation, 1).as_deref() == Some("?")
                    {
                        ty.push('?');
                    }
                }
            }
        }
    }
    if cfg
        .local(n)
        .is_some_and(|id| cfg.context.operations.optional_constructions.contains(&id))
    {
        let mut value = match args.as_slice() {
            [] => Inst::new(Op::Const(Constant::Null), []),
            [arg] => Inst::new(Op::Copy, [arg.value.clone()]),
            _ => return V::Unknown,
        };
        value.ty = Some(ty);
        return cfg.emit(n, value).map_or(V::Unknown, V::Result);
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
            initialize_array(cfg, n, &init, &instance);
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

fn initialize_array(cfg: &mut CfgBuilder<'_>, n: &Node, init: &Node, instance: &V) {
    let mut shape = Vec::new();
    array_elements(cfg, init, instance, &mut Vec::new(), &mut shape);
    if let Some(site) = cfg.local(n) {
        cfg.array_shapes.insert(site, shape);
    }
}

fn array_elements(
    cfg: &mut CfgBuilder<'_>,
    init: &Node,
    instance: &V,
    indices: &mut Vec<V>,
    shape: &mut Vec<usize>,
) {
    let items = children(init)
        .into_iter()
        .filter(|item| matches!(kind(item), K::InitItem | K::CollectionElement))
        .collect::<Vec<_>>();
    if shape.len() == indices.len() {
        shape.push(items.len());
    }
    for (i, item) in items.into_iter().enumerate() {
        let index = cfg.value(&item, Op::Const(Constant::Int(i as i64)), []);
        indices.push(index);
        if let Some(nested) = child(&item, K::InitList) {
            array_elements(cfg, &nested, instance, indices, shape);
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
