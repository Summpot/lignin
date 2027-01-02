use super::*;
use lignin_sem::flow::{FunctionSummary, Nullness, Target};

pub(super) fn constant(s: &str) -> Constant {
    match s {
        "None" => Constant::Null,
        "True" => Constant::Bool(true),
        "False" => Constant::Bool(false),
        _ if s.starts_with(['"', '\'']) => Constant::Text(s.trim_matches(['"', '\'']).into()),
        _ => s
            .replace('_', "")
            .parse()
            .map_or_else(|_| Constant::Other(s.into()), Constant::Int),
    }
}

fn binary(s: &str) -> Binary {
    match s {
        "==" | "is" => Binary::Eq,
        "!=" | "isnot" => Binary::Ne,
        "<" => Binary::Lt,
        "<=" => Binary::Le,
        ">" => Binary::Gt,
        ">=" => Binary::Ge,
        "+" => Binary::Add,
        "-" => Binary::Sub,
        "*" => Binary::Mul,
        "/" | "//" => Binary::Div,
        "%" => Binary::Rem,
        "&" => Binary::And,
        "|" => Binary::Or,
        "^" => Binary::Xor,
        "<<" => Binary::Shl,
        ">>" => Binary::Shr,
        _ => Binary::Other,
    }
}

pub(super) fn grouped(n: &Node) -> Option<Node> {
    let parts = children(n);
    match kind(n) {
        K::ParenExpr | K::ParenInner | K::ListInner => parts.into_iter().next(),
        K::DisplayItems | K::ExprList | K::TargetList
            if parts.len() == 1 && !spelling(n).ends_with(',') =>
        {
            parts.into_iter().next()
        }
        _ => None,
    }
}

// None is always false, but the false arm can also contain empty containers,
// zero or user-defined false values. Only the true arm proves presence.
fn truth(cfg: &mut CfgBuilder<'_>, n: &Node, value: V, yes: Id, no: Id) {
    if matches!(
        kind(n),
        K::Expr | K::ListExpr | K::DictOrSetExpr | K::ParenInner | K::ParenExpr
    ) && matches!(
        spelling(n).as_str(),
        "0" | "''" | "\"\"" | "[]" | "{}" | "()" | ""
    ) {
        cfg.jump(no);
        return;
    }
    if !matches!(kind(n), K::IsExpr | K::CmpExpr | K::NotExpr | K::NotInExpr) {
        let present = cfg.value(n, Op::Unary(Unary::Present), [value.clone()]);
        let check = cfg.node(None);
        cfg.branch_on(n, present, check, no);
        cfg.resume(check);
    }
    cfg.branch_on(n, value, yes, no);
}

pub(super) fn condition(cfg: &mut CfgBuilder<'_>, n: &Node, yes: Id, no: Id) {
    if let Some(inner) = grouped(n) {
        return condition(cfg, &inner, yes, no);
    }
    match (kind(n), children(n).as_slice()) {
        (K::NotExpr, [x]) => condition(cfg, x, no, yes),
        (K::AndExpr | K::OrExpr, [left, right]) => {
            let next = cfg.node(None);
            if kind(n) == K::AndExpr {
                condition(cfg, left, next, no)
            } else {
                condition(cfg, left, yes, next)
            }
            cfg.resume(next);
            condition(cfg, right, yes, no);
        }
        _ => {
            let value = expression(cfg, n);
            truth(cfg, n, value, yes, no);
        }
    }
}

fn select(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    test: &Node,
    left: Option<&Node>,
    right: Option<&Node>,
) -> V {
    let result = cfg.temporary("choice".into());
    let yes = cfg.node(None);
    let no = cfg.node(None);
    let done = cfg.node(None);
    // 'and' and 'or' return an operand and must never re-evaluate it.
    let saved = if left.is_none() || right.is_none() {
        let value = expression(cfg, test);
        truth(cfg, test, value.clone(), yes, no);
        value
    } else {
        condition(cfg, test, yes, no);
        V::Unknown
    };
    for (arm, expr) in [(yes, left), (no, right)] {
        cfg.resume(arm);
        let value = expr.map_or_else(|| saved.clone(), |x| expression(cfg, x));
        cfg.assign(n, result.clone(), value);
        cfg.jump(done);
    }
    cfg.resume(done);
    V::Local(result)
}

fn address(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<V> {
    let parts = children(n);
    let [base, tail] = parts.as_slice() else {
        return None;
    };
    if kind(n) == K::AttrExpr {
        let object = if let Some(owner) = cfg
            .local(n)
            .and_then(|id| cfg.context.static_members.get(&id))
            .cloned()
        {
            cfg.value(base, Op::TypeReference(owner), [])
        } else {
            expression(cfg, base)
        };
        return Some(cfg.value(
            n,
            Op::FieldAddr(spelling(tail).trim_start_matches('.').into()),
            [object],
        ));
    }
    if kind(n) != K::SubscriptExpr {
        return None;
    }
    let mut args = vec![expression(cfg, base)];
    for item in children(tail).iter().flat_map(children) {
        let indices = children(&item);
        if let [index] = indices.as_slice()
            && !spelling(&item).contains(':')
        {
            args.push(expression(cfg, index));
        } else {
            let inputs = indices
                .iter()
                .map(|x| expression(cfg, x))
                .collect::<Vec<_>>();
            args.push(cfg.value(&item, Op::Unknown, inputs));
        }
    }
    Some(cfg.value(n, Op::IndexAddr, args))
}

fn destination(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Destination> {
    if let Some(inner) = grouped(n) {
        return destination(cfg, &inner);
    }
    if kind(n) == K::NameExpr {
        Some(Destination::Local(cfg.place(spelling(n))))
    } else {
        address(cfg, n).map(Destination::Address)
    }
}

fn store(cfg: &mut CfgBuilder<'_>, n: &Node, dest: Destination, v: V, ty: Option<String>) {
    match dest {
        Destination::Local(place) => {
            let mut inst = Inst::new(Op::Copy, [v]).bind(place);
            inst.ty = ty;
            cfg.emit(n, inst);
        }
        Destination::Address(addr) => {
            fallible(cfg, n, Op::Store, [addr, v]);
        }
        Destination::Reference(_) => unreachable!(),
    }
}

pub(super) fn assign(cfg: &mut CfgBuilder<'_>, n: &Node, v: V, ty: Option<String>) {
    if let Some(inner) = grouped(n) {
        return assign(cfg, &inner, v, ty);
    }
    if let Some(dest) = destination(cfg, n) {
        store(cfg, n, dest, v, ty);
    } else if matches!(kind(n), K::ListExpr | K::StarExpr) {
        if let Some(inner) = children(n).first() {
            assign(cfg, inner, v, None);
        }
    } else {
        let targets = children(n);
        // Unpack all elements before the first potentially aliasing store.
        let values = targets
            .iter()
            .enumerate()
            .map(|(i, t)| cfg.value(t, Op::TupleElement(i.to_string()), [v.clone()]))
            .collect::<Vec<_>>();
        for (target, value) in targets.iter().zip(values) {
            assign(cfg, target, value, None);
        }
    }
}

pub(super) fn assignment(cfg: &mut CfgBuilder<'_>, n: &Node) {
    let parts = children(n);
    let [lhs, tail] = parts.as_slice() else {
        return;
    };
    let fields = children(tail);
    let Some((rhs, rest)) = fields.split_last() else {
        return;
    };
    // An annotation alone does not initialize its target.
    if kind(rhs) != K::ExprList {
        return;
    }
    let op = tokens(tail).into_iter().next().unwrap_or_default();
    if op != "=" && op != ":" {
        let Some(dest) = destination(cfg, lhs) else {
            return;
        };
        let old = match &dest {
            Destination::Local(p) => cfg.value(lhs, Op::Copy, [V::Local(p.clone())]),
            Destination::Address(addr) => fallible(cfg, lhs, Op::Load, [addr.clone()]),
            Destination::Reference(_) => unreachable!(),
        };
        let right = expression(cfg, rhs);
        let value = fallible(
            cfg,
            n,
            Op::Binary(binary(op.trim_end_matches('='))),
            [old, right],
        );
        store(cfg, lhs, dest, value, None);
    } else {
        let value = expression(cfg, rhs);
        let ty = rest.first().filter(|_| op == ":").map(spelling);
        assign(cfg, lhs, value.clone(), ty);
        if op == "=" {
            for target in rest {
                assign(cfg, target, value.clone(), None);
            }
        }
    }
}

fn arguments(cfg: &mut CfgBuilder<'_>, args: &Node) -> Vec<CallArgument> {
    let mut out = Vec::new();
    for arg in children(args)
        .iter()
        .flat_map(children)
        .filter(|n| kind(n) == K::ArgItem)
    {
        let parts = children(&arg);
        let Some(first) = parts.first() else { continue };
        let (name, value) = match parts.as_slice() {
            [key, value] if kind(value) != K::CompFor => (Some(spelling(key)), value),
            _ => (None, first),
        };
        let value = expression(cfg, value);
        if let Some(syntax) = cfg.local(&arg) {
            out.push(CallArgument {
                value,
                write: None,
                info: CfgArgument {
                    syntax,
                    name,
                    mode: ArgumentMode::Value,
                },
            });
        }
    }
    out
}

fn call(cfg: &mut CfgBuilder<'_>, n: &Node, callee: &Node, args: &Node) -> V {
    let site = cfg.local(n);
    let context = cfg.context.clone();
    if let Some(ty) = site.and_then(|id| context.static_members.get(&id)) {
        let args = arguments(cfg, args);
        return cfg.construct(n, ty.clone(), args);
    }
    let mut name: String;
    let mut callback = None;
    let mut delegate = false;
    let receiver = match kind(callee) {
        K::AttrExpr => {
            let parts = children(callee);
            let [base, tail] = parts.as_slice() else {
                return V::Unknown;
            };
            name = spelling(tail).trim_start_matches('.').into();
            if site.is_some_and(|id| context.static_calls.contains(&id)) {
                None
            } else {
                let object = expression(cfg, base);
                callback = Some(cfg.callback_target(callee, object.clone(), &name));
                Some(object)
            }
        }
        K::NameExpr => {
            name = spelling(callee);
            if let Some((module, actual)) = cfg
                .local(callee)
                .and_then(|id| context.static_members.get(&id))
                .and_then(|path| path.rsplit_once('.'))
            {
                name = actual.to_owned();
                Some(cfg.value(callee, Op::TypeReference(module.into()), []))
            } else if let Some(closure) = context.enclosing_functions.get(&name) {
                callback = Some(cfg.capture(
                    callee,
                    Some(closure.body),
                    &closure.captures,
                    closure.may_invoke,
                ));
                None
            } else if context.captures.contains_key(&name)
                || site.is_some_and(|id| context.value_calls.contains(&id))
            {
                delegate = true;
                Some(expression(cfg, callee))
            } else {
                None
            }
        }
        _ => {
            let value = expression(cfg, callee);
            callback = Some(value.clone());
            delegate = true;
            name = "__call__".into();
            Some(value)
        }
    };
    if let Some(id) = site {
        let summary = match (kind(callee), name.as_str()) {
            (K::NameExpr, "open") if receiver.is_none() && callback.is_none() => {
                Some(FunctionSummary {
                    return_null: Nullness::NonNull,
                    returns_owned: true,
                    is_static: true,
                    ..Default::default()
                })
            }
            (K::AttrExpr, "close") if receiver.is_some() => Some(FunctionSummary {
                releases: [Target::Receiver].into(),
                ..Default::default()
            }),
            _ => None,
        };
        if let Some(summary) = summary {
            cfg.intrinsic_calls.insert(id, summary);
        }
    }
    let args = arguments(cfg, args);
    cfg.invoke_with_callback(n, receiver, name, args, callback, delegate)
}

fn display(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let mut inputs = Vec::new();
    let mut stack = children(n);
    stack.reverse();
    while let Some(item) = stack.pop() {
        if ast::Expr::can_cast(kind(&item)) || kind(&item) == K::ExprList {
            inputs.push(expression(cfg, &item));
        } else {
            stack.extend(children(&item).into_iter().rev());
        }
    }
    if matches!(kind(n), K::FStringExpr | K::ImplicitStrConcat) {
        return cfg.value(n, Op::Interpolate, inputs);
    }
    if matches!(kind(n), K::ListExpr | K::DictOrSetExpr) {
        let ty = if kind(n) == K::ListExpr {
            "list"
        } else if inputs.is_empty() || tokens(n).iter().any(|t| t == ":" || t == "**") {
            "dict"
        } else {
            "set"
        };
        let object = cfg.construct(n, ty.into(), vec![]);
        if ty == "list" {
            for (i, input) in inputs.into_iter().enumerate() {
                let index = cfg.value(n, Op::Const(Constant::Int(i as i64)), []);
                let addr = cfg.value(n, Op::IndexAddr, [object.clone(), index]);
                cfg.value(n, Op::Store, [addr, input]);
            }
        } else if ty == "dict" && !tokens(n).iter().any(|t| t == "**" || t == "for") {
            for [key, value] in inputs.as_chunks::<2>().0 {
                let addr = cfg.value(n, Op::IndexAddr, [object.clone(), key.clone()]);
                cfg.value(n, Op::Store, [addr, value.clone()]);
            }
        }
        return object;
    }
    let names = (0..inputs.len()).map(|i| (i.to_string(), None)).collect();
    cfg.value(n, Op::Tuple(names), inputs)
}

// Pratt parsing makes arithmetic chains left-deep. Keep the pending right
// operands on the heap so a long expression does not exhaust the Rust stack.
fn arithmetic(cfg: &mut CfgBuilder<'_>, root: &Node) -> V {
    let mut node = root.clone();
    let mut pending = Vec::new();
    while matches!(
        kind(&node),
        K::AddExpr | K::MulExpr | K::ShiftExpr | K::BitAndExpr | K::BitOrExpr | K::BitXorExpr
    ) {
        let parts = children(&node);
        let [left, right] = parts.as_slice() else {
            return V::Unknown;
        };
        pending.push((node, right.clone()));
        node = left.clone();
    }
    let mut value = expression(cfg, &node);
    for (op, right) in pending.into_iter().rev() {
        let rhs = expression(cfg, &right);
        let operator = op
            .token_at_slot(1, text)
            .map_or(Binary::Other, |t| binary(t.text(text)));
        value = fallible(cfg, &op, Op::Binary(operator), [value, rhs]);
    }
    value
}

pub(super) fn expression(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    if let Some(inner) = grouped(n) {
        return expression(cfg, &inner);
    }
    let site = cfg.local(n);
    let context = cfg.context.clone();
    if let Some(&is_static) = site.and_then(|id| context.method_groups.get(&id)) {
        let base = (!is_static).then(|| {
            children(n)
                .first()
                .map_or(V::Receiver, |b| expression(cfg, b))
        });
        return cfg.method_group(n, base);
    }
    let parts = children(n);
    match (kind(n), parts.as_slice()) {
        (K::Expr, _) => cfg.value(n, Op::Const(constant(&spelling(n))), []),
        (
            K::AddExpr | K::MulExpr | K::ShiftExpr | K::BitAndExpr | K::BitOrExpr | K::BitXorExpr,
            _,
        ) => arithmetic(cfg, n),
        (K::NameExpr, _) => {
            let name = spelling(n);
            if let Some(closure) = context.enclosing_functions.get(&name) {
                cfg.capture(n, Some(closure.body), &closure.captures, closure.may_invoke)
            } else if site.is_some_and(|id| context.operations.value_receivers.contains_key(&id)) {
                cfg.value(n, Op::Receiver, [])
            } else {
                cfg.value(n, Op::Copy, [V::Local(cfg.place(name))])
            }
        }
        (K::LambdaExpr, _) => match site.and_then(|id| context.closures.get(&id)) {
            Some(c) => cfg.capture(n, Some(c.body), &c.captures, c.may_invoke),
            None => cfg.capture(n, None, &[], false),
        },
        (K::AttrExpr | K::SubscriptExpr, _) => {
            let Some(addr) = address(cfg, n) else {
                return V::Unknown;
            };
            fallible(cfg, n, Op::Load, [addr])
        }
        (K::CallExpr, [callee, args]) => call(cfg, n, callee, args),
        (
            K::ExprList
            | K::DisplayItems
            | K::ParenInner
            | K::ListExpr
            | K::DictOrSetExpr
            | K::FStringExpr
            | K::ImplicitStrConcat,
            _,
        ) => display(cfg, n),
        (K::AndExpr, [a, b]) => select(cfg, n, a, Some(b), None),
        (K::OrExpr, [a, b]) => select(cfg, n, a, None, Some(b)),
        (K::TernaryExpr, [a, tail]) => match children(tail).as_slice() {
            [test, b] => select(cfg, n, test, Some(a), Some(b)),
            _ => V::Unknown,
        },
        (K::NamedExpr, [lhs, rhs]) => {
            let v = expression(cfg, rhs);
            assign(cfg, lhs, v.clone(), None);
            v
        }
        (K::AwaitExpr, [x]) => {
            let value = expression(cfg, x);
            fallible(cfg, n, Op::Await, [value])
        }
        (K::UnaryExpr | K::NotExpr, [x]) => {
            let v = expression(cfg, x);
            let op = match n.token_at_slot(0, text).as_ref().map(|t| t.text(text)) {
                Some("not") => Unary::Not,
                Some("-") => Unary::Neg,
                Some("~") => Unary::Complement,
                _ => Unary::Other,
            };
            cfg.value(n, Op::Unary(op), [v])
        }
        (K::IsExpr, [a, tail]) => {
            let Some(b) = children(tail).pop() else {
                return V::Unknown;
            };
            let neg = tail.token_at_slot(1, text).is_some();
            if spelling(&b) == "None" || spelling(a) == "None" {
                let x = if spelling(&b) == "None" { a } else { &b };
                let value = expression(cfg, x);
                cfg.value(
                    n,
                    Op::Unary(if neg { Unary::Present } else { Unary::IsNull }),
                    [value],
                )
            } else {
                let left = expression(cfg, a);
                let right = expression(cfg, &b);
                cfg.value(
                    n,
                    Op::Binary(if neg { Binary::Ne } else { Binary::Eq }),
                    [left, right],
                )
            }
        }
        (_, [a, b]) => {
            let left = expression(cfg, a);
            let right = expression(cfg, b);
            let op = n
                .token_at_slot(1, text)
                .map_or(Binary::Other, |t| binary(t.text(text)));
            fallible(cfg, n, Op::Binary(op), [left, right])
        }
        (_, [x]) => expression(cfg, x),
        _ => cfg.value(n, Op::Unknown, []),
    }
}
