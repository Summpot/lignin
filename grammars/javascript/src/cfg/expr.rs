use super::*;

mod chain;
mod test;
pub(super) use test::{case_test, condition};
use test::{choose, truth};

pub(super) fn null(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    cfg.value(n, Op::Const(Constant::Null), [])
}

pub(super) fn constant(raw: &str) -> Constant {
    match raw {
        "null" | "undefined" => Constant::Null,
        "true" => Constant::Bool(true),
        "false" => Constant::Bool(false),
        _ if raw.starts_with(['\'', '"']) => Constant::Text(unquote(raw).into()),
        _ => raw
            .replace('_', "")
            .parse()
            .map_or_else(|_| Constant::Other(raw.into()), Constant::Int),
    }
}
fn binary(op: &str) -> Binary {
    match op {
        "==" | "===" => Binary::Eq,
        "!=" | "!==" => Binary::Ne,
        "<" => Binary::Lt,
        "<=" => Binary::Le,
        ">" => Binary::Gt,
        ">=" => Binary::Ge,
        "+" => Binary::Add,
        "-" => Binary::Sub,
        "*" => Binary::Mul,
        // JavaScript number division by zero yields Infinity or NaN.
        "&" => Binary::And,
        "|" => Binary::Or,
        "^" => Binary::Xor,
        "<<" => Binary::Shl,
        ">>" => Binary::Shr,
        ">>>" => Binary::UnsignedShr,
        _ => Binary::Other,
    }
}

pub(super) fn closure(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let context = cfg.context.clone();
    let Some(c) = cfg.local(n).and_then(|id| context.closures.get(&id)) else {
        return V::Unknown;
    };
    cfg.capture(n, Some(c.body), &c.captures, c.may_invoke)
}

fn name(cfg: &mut CfgBuilder<'_>, n: &Node, key: String) -> V {
    let place = cfg.place(key.clone());
    if place.declaration.is_some() {
        return cfg.value(n, Op::Copy, [V::Local(place)]);
    }
    let context = cfg.context.clone();
    if let Some(c) = context.enclosing_functions.get(&key) {
        return cfg.capture(n, Some(c.body), &c.captures, c.may_invoke);
    }
    if cfg
        .local(n)
        .is_some_and(|id| context.method_groups.contains_key(&id))
    {
        return cfg.method_group(n, None);
    }
    if key == "undefined" && builtin_undefined(cfg, n) {
        return null(cfg, n);
    }
    let value = cfg.value(n, Op::Copy, [V::Local(place)]);
    typed_value(cfg, n, value)
}

fn builtin_undefined(cfg: &CfgBuilder<'_>, n: &Node) -> bool {
    cfg.place("undefined".into()).declaration.is_none()
        && !cfg.context.captures.contains_key("undefined")
        && !cfg.context.enclosing_functions.contains_key("undefined")
        && bound_type(cfg, n).is_none()
}

fn typed_value(cfg: &mut CfgBuilder<'_>, n: &Node, value: V) -> V {
    if let Some(ty) = bound_type(cfg, n)
        && ty.non_null
    {
        asserted(cfg, n, value)
    } else if bound_type(cfg, n)
        .is_some_and(|ty| matches!(ty.name.as_str(), "null" | "undefined" | "void"))
    {
        null(cfg, n)
    } else {
        value
    }
}

fn bound_type<'a>(cfg: &'a CfgBuilder<'_>, n: &Node) -> Option<&'a lignin_sem::cfg::ElementType> {
    cfg.context.operations.elements.get(&cfg.local(n)?)
}

/// Assertions constrain the result of this expression, never the source cell.
/// Keep identity (including possible callback targets) on the present path.
fn asserted(cfg: &mut CfgBuilder<'_>, n: &Node, value: V) -> V {
    let present = cfg.value(n, Op::Unary(Unary::Present), [value.clone()]);
    choose(
        cfg,
        n,
        |c, y, f| c.branch_on(n, present, y, f),
        |_| value.clone(),
        |c| c.value(n, Op::Unary(Unary::Other), [value.clone()]),
    )
}

fn address(cfg: &mut CfgBuilder<'_>, n: &Node, base: V, tail: &Node) -> V {
    if kind(tail) == K::IndexTail {
        let index = first(tail).map_or(V::Unknown, |i| expression(cfg, &i));
        cfg.value(n, Op::IndexAddr, [base, index])
    } else {
        cfg.value(n, Op::FieldAddr(chain::member(tail)), [base])
    }
}
fn destination(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Destination> {
    match kind(n) {
        K::NameExpr | K::BindingName => Some(Destination::Local(cfg.place(spelling(n)))),
        K::MemberExpr | K::IndexExpr => {
            let base = slot(n, 0)?;
            let value = if let Some(owner) = cfg
                .local(n)
                .and_then(|i| cfg.context.static_members.get(&i))
                .cloned()
            {
                cfg.value(&base, Op::TypeReference(owner), [])
            } else {
                expression(cfg, &base)
            };
            Some(Destination::Address(address(cfg, n, value, &slot(n, 1)?)))
        }
        K::ParenExpr => destination(cfg, &first(n)?),
        _ if matches!(tag(n), "NonNullExpr" | "AsExpr") => destination(cfg, &first(n)?),
        _ => None,
    }
}
fn read(cfg: &mut CfgBuilder<'_>, n: &Node, d: &Destination) -> V {
    match d {
        Destination::Local(place) => cfg.value(n, Op::Copy, [V::Local(place.clone())]),
        Destination::Address(addr) => fallible(cfg, n, Op::Load, [addr.clone()]),
        Destination::Reference(_) => unreachable!(),
    }
}
pub(super) fn store_local(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    place: CfgPlace,
    v: V,
    rhs: Option<&Node>,
    ty: Option<String>,
) {
    test::save_tag(cfg, n, &place, rhs);
    let mut op = Inst::new(Op::Copy, [v]).bind(place);
    op.ty = ty;
    cfg.emit(n, op);
}
fn write(cfg: &mut CfgBuilder<'_>, n: &Node, d: Destination, v: V, rhs: Option<&Node>) {
    match d {
        Destination::Local(p) => store_local(cfg, n, p, v, rhs, None),
        Destination::Address(addr) => {
            fallible(cfg, n, Op::Store, [addr, v]);
        }
        Destination::Reference(_) => unreachable!(),
    }
}

fn assignment(cfg: &mut CfgBuilder<'_>, n: &Node, lhs: &Node, rhs: &Node, op: &str) -> V {
    if op == "="
        && cfg
            .local(lhs)
            .is_some_and(|s| cfg.context.operations.member_calls.contains(&s))
        && let [base, tail] = children(lhs).as_slice()
    {
        let receiver = expression(cfg, base);
        let value = expression(cfg, rhs);
        let arg = chain::argument(cfg, rhs, value.clone());
        cfg.invoke(
            lhs,
            Some(receiver),
            format!("set {}", chain::member(tail)),
            vec![arg],
        );
        return value;
    }
    let Some(d) = destination(cfg, lhs) else {
        let v = expression(cfg, rhs);
        pattern(cfg, lhs, v.clone(), false);
        return v;
    };
    if op == "=" {
        let value = expression(cfg, rhs);
        write(cfg, n, d, value.clone(), Some(rhs));
        return value;
    }
    let old = read(cfg, lhs, &d);
    if matches!(op, "??=" | "&&=" | "||=") {
        return choose(
            cfg,
            n,
            |c, keep, replace| match op {
                "??=" => {
                    let present = c.value(lhs, Op::Unary(Unary::Present), [old.clone()]);
                    c.branch_on(lhs, present, keep, replace);
                }
                "&&=" => truth(c, lhs, old.clone(), replace, keep),
                _ => truth(c, lhs, old.clone(), keep, replace),
            },
            |_| old.clone(),
            |c| {
                let value = expression(c, rhs);
                write(c, n, d, value.clone(), Some(rhs));
                value
            },
        );
    }
    let right = expression(cfg, rhs);
    let value = cfg.value(
        n,
        Op::Binary(binary(op.trim_end_matches('='))),
        [old, right],
    );
    write(cfg, n, d, value.clone(), Some(rhs));
    value
}

/// Destructuring evaluates the source once, then projects properties in order.
pub(super) fn pattern(cfg: &mut CfgBuilder<'_>, n: &Node, v: V, declare: bool) {
    if matches!(kind(n), K::BindingName | K::NameExpr) && declare {
        let p = cfg.declare(n, spelling(n));
        store_local(cfg, n, p, v, Some(n), None);
    } else if let Some(d) = destination(cfg, n) {
        write(cfg, n, d, v, Some(n));
    } else if matches!(kind(n), K::ArrayExpr | K::ObjectExpr) {
        for (i, key) in children(n).iter().enumerate() {
            if kind(key) == K::Property {
                let name = property(key);
                let addr = property_addr(cfg, key, v.clone(), &name);
                let input = fallible(cfg, key, Op::Load, [addr]);
                if let Some(t) = binding_value(key) {
                    pattern(cfg, &t, input, declare);
                } else {
                    let p = if declare {
                        cfg.declare(key, name)
                    } else {
                        cfg.place(name)
                    };
                    store_local(cfg, key, p, input, Some(key), None);
                }
            } else {
                let index = cfg.value(key, Op::Const(Constant::Int(i as i64)), []);
                let addr = cfg.value(key, Op::IndexAddr, [v.clone(), index]);
                let input = fallible(cfg, key, Op::Load, [addr]);
                pattern(cfg, key, input, declare);
            }
        }
    } else if let Some(inner) = first(n) {
        pattern(cfg, &inner, v, declare)
    }
}

fn property_addr(cfg: &mut CfgBuilder<'_>, n: &Node, object: V, name: &str) -> V {
    let mut key = child(n, K::PropertyKey);
    while let Some(k) = key {
        if kind(&k) == K::ComputedKey
            && let Some(e) = first(&k)
        {
            let index = expression(cfg, &e);
            return cfg.value(n, Op::IndexAddr, [object, index]);
        }
        key = first(&k);
    }
    cfg.value(n, Op::FieldAddr(name.into()), [object])
}

fn literal(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let array = kind(n) == K::ArrayExpr;
    let ty = if array {
        "Array".into()
    } else {
        source::object_type(cfg.local(n).unwrap_or_default())
    };
    let obj = cfg.construct(n, ty, vec![]);
    for (i, item) in children(n).iter().enumerate() {
        if array {
            let v = expression(cfg, item);
            let idx = cfg.value(item, Op::Const(Constant::Int(i as i64)), []);
            let addr = cfg.value(item, Op::IndexAddr, [obj.clone(), idx]);
            cfg.value(item, Op::Store, [addr, v]);
        } else if kind(item) == K::Property {
            let key = property(item);
            let addr = property_addr(cfg, item, obj.clone(), &key);
            let value = if child(item, K::MemberBody).is_some() {
                closure(cfg, item)
            } else if let Some(e) = binding_value(item) {
                expression(cfg, &e)
            } else {
                name(cfg, item, key)
            };
            cfg.value(item, Op::Store, [addr, value]);
        } else if let Some(e) = first(item) {
            expression(cfg, &e);
        }
    }
    obj
}

pub(super) fn class_definition(cfg: &mut CfgBuilder<'_>, n: &Node) {
    for part in children(n) {
        if ast::Expr::can_cast(kind(&part)) {
            expression(cfg, &part);
        }
        if kind(&part) == K::ClassBody {
            for member in children(&part) {
                for m in children(&member) {
                    if kind(&m) == K::Decorator
                        && let Some(e) = first(&m)
                    {
                        expression(cfg, &e);
                    }
                    if kind(&m) == K::ClassMember
                        && let Some(k) = child(&m, K::PropertyKey)
                        && let Some(e) = first(&k)
                            .and_then(|v| child(&v, K::ComputedKey))
                            .and_then(|c| first(&c))
                    {
                        expression(cfg, &e);
                    }
                }
            }
        }
    }
}

fn unary(cfg: &mut CfgBuilder<'_>, n: &Node, x: &Node, op: &str) -> V {
    if matches!(op, "++" | "--")
        && let Some(dest) = destination(cfg, x)
    {
        let old = read(cfg, x, &dest);
        let one = cfg.value(n, Op::Const(Constant::Int(1)), []);
        let next = cfg.value(
            n,
            Op::Binary(if op == "++" { Binary::Add } else { Binary::Sub }),
            [old.clone(), one],
        );
        write(cfg, n, dest, next.clone(), Some(n));
        return if kind(n) == K::UpdateExpr { old } else { next };
    }
    if op == "!" {
        return choose(
            cfg,
            n,
            |c, y, f| condition(c, x, f, y),
            |c| c.value(n, Op::Const(Constant::Bool(true)), []),
            |c| c.value(n, Op::Const(Constant::Bool(false)), []),
        );
    }
    let v = expression(cfg, x);
    match op {
        "void" => null(cfg, n),
        "await" => fallible(cfg, n, Op::Await, [v]),
        _ => cfg.value(
            n,
            Op::Unary(match op {
                "-" => Unary::Neg,
                "~" => Unary::Complement,
                _ => Unary::Other,
            }),
            [v],
        ),
    }
}

pub(super) fn expression(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    if cfg.current.is_none() {
        cfg.omit(n);
        return V::Unknown;
    }
    match kind(n) {
        K::NameExpr => name(cfg, n, spelling(n)),
        K::Expr if matches!(token(n, 0).as_deref(), Some("this" | "super")) => {
            let op = cfg
                .local(n)
                .and_then(|id| cfg.context.static_members.get(&id))
                .cloned()
                .map_or(Op::Receiver, Op::TypeReference);
            cfg.value(n, op, [])
        }
        K::LiteralExpr | K::RegExpLiteral => cfg.value(n, Op::Const(constant(&spelling(n))), []),
        K::ArrayExpr | K::ObjectExpr => literal(cfg, n),
        K::ClassExpr => {
            class_definition(cfg, n);
            cfg.value(n, Op::Const(Constant::Other("class".into())), [])
        }
        K::ArrowExpr | K::FunctionExpr => closure(cfg, n),
        K::CallExpr
        | K::MemberExpr
        | K::OptionalExpr
        | K::IndexExpr
        | K::NewExpr
        | K::TaggedTemplate => chain::evaluate(cfg, n),
        K::JsxElement | K::JsxNested => chain::jsx(cfg, n),
        K::TemplateLiteral => {
            let holes = children(n)
                .iter()
                .filter_map(first)
                .map(|e| expression(cfg, &e))
                .collect::<Vec<_>>();
            cfg.value(n, Op::Interpolate, holes)
        }
        K::ParenExpr | K::ExprList | K::SpreadExpr | K::YieldExpr => {
            let mut last = V::Unknown;
            for x in children(n) {
                last = expression(cfg, &x);
            }
            last
        }
        K::UnaryExpr | K::UpdateExpr if let Some(x) = first(n) => {
            let op = token(n, usize::from(kind(n) == K::UpdateExpr)).unwrap_or_default();
            unary(cfg, n, &x, &op)
        }
        K::ConditionalExpr
            if let (Some(test), Some(tail)) = (slot(n, 0), slot(n, 1))
                && let [yes, no] = children(&tail).as_slice() =>
        {
            choose(
                cfg,
                n,
                |c, y, f| condition(c, &test, y, f),
                |c| expression(c, yes),
                |c| expression(c, no),
            )
        }
        K::AndExpr | K::OrExpr if let [lhs, rhs] = children(n).as_slice() => {
            let v = expression(cfg, lhs);
            choose(
                cfg,
                n,
                |c, keep, replace| match token(n, 1).as_deref() {
                    Some("??") => {
                        let present = c.value(lhs, Op::Unary(Unary::Present), [v.clone()]);
                        c.branch_on(lhs, present, keep, replace)
                    }
                    Some("&&") => truth(c, lhs, v.clone(), replace, keep),
                    _ => truth(c, lhs, v.clone(), keep, replace),
                },
                |_| v.clone(),
                |c| expression(c, rhs),
            )
        }
        K::AssignmentExpr if let [lhs, rhs] = children(n).as_slice() => {
            assignment(cfg, n, lhs, rhs, &token(n, 1).unwrap_or_default())
        }
        K::EqualityExpr if test::null_comparison(cfg, n).is_some() => choose(
            cfg,
            n,
            |c, y, f| condition(c, n, y, f),
            |c| c.value(n, Op::Const(Constant::Bool(true)), []),
            |c| c.value(n, Op::Const(Constant::Bool(false)), []),
        ),
        _ if matches!(tag(n), "NonNullExpr" | "InstantiationExpr") => chain::evaluate(cfg, n),
        _ if matches!(tag(n), "AsExpr" | "TypeAssertion") => {
            let parts = children(n);
            let (value, target) = if tag(n) == "AsExpr"
                && let [v, tail] = parts.as_slice()
            {
                if has_token(tail, "satisfies") {
                    return expression(cfg, v);
                }
                (v, first(tail))
            } else if let [target, v] = parts.as_slice() {
                (v, Some(target.clone()))
            } else {
                return V::Unknown;
            };
            let v = expression(cfg, value);
            let ty = target.as_ref().map(spelling).unwrap_or_default();
            cfg.value(n, Op::Cast { ty, safe: false }, [v])
        }
        _ if let [lhs, rhs] = children(n).as_slice() => {
            let mut op = token(n, 1).unwrap_or_default();
            let mut right = rhs.clone();
            if let Some(operator) = match tag(rhs) {
                "RightShiftTail" => Some(">>"),
                "UnsignedShiftTail" => Some(">>>"),
                "GreaterEqualTail" => Some(">="),
                "ShiftAssignTail" => Some(">>="),
                _ => None,
            } {
                op = operator.into();
                if let Some(e) = first(rhs) {
                    right = e;
                }
                if tag(rhs) == "ShiftAssignTail" {
                    return assignment(cfg, n, lhs, &right, &op);
                }
            }
            let a = expression(cfg, lhs);
            let b = expression(cfg, &right);
            cfg.value(n, Op::Binary(binary(&op)), [a, b])
        }
        _ => V::Unknown,
    }
}
