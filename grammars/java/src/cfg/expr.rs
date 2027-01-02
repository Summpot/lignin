use super::*;

pub(super) fn condition(cfg: &mut CfgBuilder<'_>, n: &Node, yes: Id, no: Id) {
    // Keep pending right operands off the Rust call stack for long chains.
    let mut work = vec![(n.clone(), None, yes, no)];
    while let Some((n, entry, yes, no)) = work.pop() {
        if let Some(entry) = entry {
            cfg.resume(entry)
        }
        if cfg.current.is_none() {
            cfg.omit(&n);
            continue;
        }
        match kind(&n) {
            K::ParenExpr if let Some(inner) = first(&n) => work.push((inner, None, yes, no)),
            K::UnaryExpr
                if token(&n, 0).as_deref() == Some("!")
                    && let Some(inner) = first(&n) =>
            {
                work.push((inner, None, no, yes))
            }
            K::AndExpr | K::OrExpr if let [a, b] = children(&n).as_slice() => {
                let rhs = cfg.node(None);
                work.push((b.clone(), Some(rhs), yes, no));
                let (y, f) = if kind(&n) == K::AndExpr {
                    (rhs, no)
                } else {
                    (yes, rhs)
                };
                work.push((a.clone(), None, y, f));
            }
            K::LiteralExpr if matches!(spelling(&n).as_str(), "true" | "false") => {
                cfg.jump(if spelling(&n) == "true" { yes } else { no });
            }
            K::InstanceOfExpr
                if let [lhs, tail] = children(&n).as_slice()
                    && let Some(p) = child(tail, K::Pattern) =>
            {
                let value = expression(cfg, lhs);
                pattern(cfg, &p, value, yes, no);
            }
            // Recovered expressions may be missing an operand.
            K::AndExpr | K::OrExpr | K::InstanceOfExpr => cfg.branch_on(&n, V::Unknown, yes, no),
            _ => {
                let value = expression(cfg, &n);
                cfg.branch_on(&n, value, yes, no);
            }
        }
    }
}
pub(super) fn pattern(cfg: &mut CfgBuilder<'_>, p: &Node, value: V, yes: Id, no: Id) {
    let ty = child(p, K::Type).map(|t| type_name(&t)).unwrap_or_default();
    let test = cfg.value(p, Op::TypeTest(ty.clone()), [value.clone()]);
    let matched = cfg.node(None);
    cfg.branch_on(p, test, matched, no);
    cfg.resume(matched);
    if let Some(name) = token(p, 2).filter(|s| s != "_") {
        declare(cfg, p, name, ty, value.clone());
    }
    for component in children(p).into_iter().filter(|n| kind(n) == K::Pattern) {
        let item = cfg.value(&component, Op::Unknown, [value.clone()]);
        let next = cfg.node(None);
        pattern(cfg, &component, item, next, no);
        cfg.resume(next);
    }
    cfg.jump(yes);
}

fn choose(cfg: &mut CfgBuilder<'_>, n: &Node, test: &Node, arms: Option<(&Node, &Node)>) -> V {
    let slot = cfg.temporary(String::new());
    let arm = |c: &mut CfgBuilder<'_>, truth| {
        let v = match arms {
            Some((a, b)) => expression(c, if truth { a } else { b }),
            None => c.value(n, Op::Const(Constant::Bool(truth)), []),
        };
        c.assign(n, slot.clone(), v);
    };
    cfg.if_else(
        |c, y, f| condition(c, test, y, f),
        |c| arm(c, true),
        |c| arm(c, false),
    );
    cfg.value(n, Op::Copy, [V::Local(slot)])
}

fn binary(op: &str) -> Binary {
    match op {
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

fn operation(cfg: &mut CfgBuilder<'_>, n: &Node, op: &str, a: V, b: V) -> V {
    let op = binary(op);
    if matches!(op, Binary::Div | Binary::Rem) {
        cfg.fallible(n, Inst::new(Op::Binary(op), [a, b]))
            .map_or(V::Unknown, V::Result)
    } else {
        cfg.value(n, Op::Binary(op), [a, b])
    }
}

fn literal(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let s = spelling(n);
    let (constant, ty) = match s.as_str() {
        "true" | "false" => (Constant::Bool(s == "true"), "boolean"),
        "null" => (Constant::Null, ""),
        _ if s.starts_with('"') => (Constant::Text(s), "String"),
        _ if s.starts_with('\'') => (Constant::Other(s), "char"),
        _ if n
            .token_at_slot(0, text)
            .is_some_and(|t| K::from_raw(t.kind()) == K::FLOATING) =>
        {
            let ty = if s.ends_with(['f', 'F']) {
                "float"
            } else {
                "double"
            };
            (Constant::Other(s), ty)
        }
        _ => {
            let ty = if s.ends_with(['l', 'L']) {
                "long"
            } else {
                "int"
            };
            let digits = s
                .trim_end_matches(['l', 'L'])
                .replace('_', "")
                .to_ascii_lowercase();
            let (d, base) = if let Some(d) = digits.strip_prefix("0x") {
                (d, 16)
            } else if let Some(d) = digits.strip_prefix("0b") {
                (d, 2)
            } else if digits.starts_with('0') {
                (digits.as_str(), 8)
            } else {
                (digits.as_str(), 10)
            };
            (
                i64::from_str_radix(d, base).map_or(Constant::Other(s), Constant::Int),
                ty,
            )
        }
    };
    let mut inst = Inst::new(Op::Const(constant), []);
    inst.ty = (!ty.is_empty()).then(|| ty.into());
    cfg.emit(n, inst).map_or(V::Unknown, V::Result)
}

enum Place {
    Local(CfgPlace),
    Address(V),
}

fn location(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Place> {
    let owner = cfg
        .local(n)
        .and_then(|id| cfg.context.static_members.get(&id))
        .cloned();
    let (name, base) = match kind(n) {
        K::ParenExpr => return location(cfg, &first(n)?),
        K::NameExpr if owner.is_none() => return Some(Place::Local(cfg.place(spelling(n)))),
        K::NameExpr => (spelling(n), None),
        K::MemberExpr => (token(&child(n, K::MemberTail)?, 2)?, first(n)),
        K::IndexExpr => {
            let base = expression(cfg, &first(n)?);
            let index = expression(cfg, &first(&child(n, K::IndexTail)?)?);
            return Some(Place::Address(cfg.value(n, Op::IndexAddr, [base, index])));
        }
        _ => return None,
    };
    let base = match owner {
        Some(ty) => cfg.value(n, Op::TypeReference(ty), []),
        None => expression(cfg, &base?),
    };
    Some(Place::Address(cfg.value(n, Op::FieldAddr(name), [base])))
}

fn read(cfg: &mut CfgBuilder<'_>, n: &Node, place: &Place) -> V {
    match place {
        Place::Local(p) => cfg.value(n, Op::Copy, [V::Local(p.clone())]),
        Place::Address(a) => {
            let mut load = Inst::new(Op::Load, [a.clone()]);
            load.ty = cfg
                .local(n)
                .and_then(|id| cfg.context.operations.elements.get(&id))
                .map(|t| t.name.clone());
            cfg.fallible(n, load).map_or(V::Unknown, V::Result)
        }
    }
}

// Evaluate a complex lvalue exactly once, before the right hand side. A
// compound assignment reads the previous value before evaluating the RHS.
fn assignment(cfg: &mut CfgBuilder<'_>, n: &Node, lhs: &Node, op: &str, rhs: Option<&Node>) -> V {
    let Some(place) = location(cfg, lhs) else {
        return V::Unknown;
    };
    let old = (op != "=").then(|| read(cfg, lhs, &place));
    let right = match rhs {
        Some(r) => expression(cfg, r),
        None => cfg.value(n, Op::Const(Constant::Int(1)), []),
    };
    let value = if let Some(left) = old.clone() {
        let op = match op {
            "++" => "+",
            "--" => "-",
            other => other.trim_end_matches('='),
        };
        operation(cfg, n, op, left, right)
    } else {
        right
    };
    match place {
        Place::Local(p) => {
            cfg.assign(lhs, p, value.clone());
        }
        Place::Address(addr) => {
            cfg.fallible(lhs, Inst::new(Op::Store, [addr, value.clone()]));
        }
    }
    if kind(n) == K::UpdateExpr {
        old.unwrap_or(V::Unknown)
    } else {
        value
    }
}

fn arguments(cfg: &mut CfgBuilder<'_>, list: &Node) -> Vec<CallArgument> {
    children(list)
        .iter()
        .map(|arg| {
            let value = expression(cfg, arg);
            CallArgument {
                info: CfgArgument {
                    syntax: cfg.local(arg).unwrap_or_default(),
                    name: None,
                    mode: Default::default(),
                },
                value,
                write: None,
            }
        })
        .collect()
}

fn call(cfg: &mut CfgBuilder<'_>, n: &Node, callee: &Node, args: &Node) -> V {
    let site = cfg.local(n);
    let (receiver, name) = if kind(callee) == K::MemberExpr {
        let name = child(callee, K::MemberTail)
            .and_then(|t| token(&t, 2))
            .unwrap_or_default();
        let receiver = if site.is_some_and(|s| cfg.context.static_calls.contains(&s)) {
            None
        } else {
            first(callee).map(|v| expression(cfg, &v))
        };
        (receiver, name)
    } else {
        (None, spelling(callee))
    };
    let callback = receiver.is_some() && site.is_some_and(|s| cfg.context.value_calls.contains(&s));
    let args = arguments(cfg, args);
    cfg.invoke_with_callback(n, receiver, name, args, None, callback)
}

fn method_reference(cfg: &mut CfgBuilder<'_>, n: &Node, qualifier: &Node, tail: &Node) -> V {
    let bound = cfg
        .local(n)
        .and_then(|s| cfg.context.method_groups.get(&s))
        .copied();
    let name = token(tail, 2).unwrap_or_default();
    if bound == Some(true) || name == "new" {
        return cfg.method_group(n, None);
    }
    let base = expression(cfg, qualifier);
    // The workspace resolves member candidates on the preliminary graph,
    // then rebuilds this site with the selected symbol and receiver mode.
    if bound.is_none() {
        cfg.value(n, Op::FieldAddr(name), [base.clone()]);
    }
    let group = cfg.method_group(n, Some(base.clone()));
    // A reference to the functional method itself forwards the saved
    // callable. Creation still performs the eager receiver null check.
    if cfg
        .local(n)
        .is_some_and(|s| cfg.context.value_calls.contains(&s))
    {
        base
    } else {
        group
    }
}

fn creation(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let mut ty = n
        .child_at_slot(3, text)
        .map(|t| spelling(&t))
        .unwrap_or_default();
    let mut args = Vec::new();
    let mut init = None;
    if kind(n) == K::ArrayInitializer {
        ty = "[]".into();
        init = Some(n.clone())
    } else {
        for part in children(n) {
            match kind(&part) {
                K::Arguments => args = arguments(cfg, &part),
                K::ArrayDim => {
                    if let Some(size) = first(&part) {
                        if !ty.ends_with("[]")
                            && kind(&size) == K::LiteralExpr
                            && let Ok(length) = spelling(&size).parse()
                            && let Some(site) = cfg.local(n)
                        {
                            cfg.array_shapes.insert(site, vec![length]);
                        }
                        expression(cfg, &size);
                    }
                    ty.push_str("[]");
                }
                K::ArrayInitializer => init = Some(part),
                _ => {}
            }
        }
    }
    let instance = cfg.construct(n, ty, args);
    if let Some(init) = init {
        let items = children(&init);
        if let Some(site) = cfg.local(n) {
            cfg.array_shapes.insert(site, vec![items.len()]);
        }
        for (i, item) in items.iter().enumerate() {
            let index = cfg.value(&init, Op::Const(Constant::Int(i as i64)), []);
            let v = expression(cfg, item);
            let addr = cfg.value(&init, Op::IndexAddr, [instance.clone(), index]);
            cfg.value(&init, Op::Store, [addr, v]);
        }
    }
    instance
}

pub(super) fn expression(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    if cfg.current.is_none() {
        cfg.omit(n);
        return V::Unknown;
    }
    match kind(n) {
        K::NameExpr | K::IndexExpr | K::MemberExpr => {
            if kind(n) == K::MemberExpr
                && let Some(member) = child(n, K::MemberTail).and_then(|t| token(&t, 2))
            {
                match member.as_str() {
                    "class" => return cfg.value(n, Op::TypeReference(spelling(n)), []),
                    "this" | "super" => return cfg.value(n, Op::Receiver, []),
                    _ => {}
                }
            }
            location(cfg, n).map_or(V::Unknown, |p| read(cfg, n, &p))
        }
        K::Expr => {
            let mut receiver = Inst::new(Op::Receiver, []);
            if token(n, 0).as_deref() == Some("super") {
                receiver.ty = Some("super".into());
            }
            cfg.emit(n, receiver).map_or(V::Unknown, V::Result)
        }
        K::ClassLiteral | K::MethodReferenceType => {
            cfg.value(n, Op::TypeReference(spelling(n)), [])
        }
        K::LiteralExpr => literal(cfg, n),
        K::NewExpr | K::ArrayInitializer => creation(cfg, n),
        K::LambdaExpr => capture::lambda(cfg, n),
        K::SwitchExpr => Control::default().switch(cfg, n, true),
        K::AndExpr | K::OrExpr | K::InstanceOfExpr => choose(cfg, n, n, None),
        K::ParenExpr
        | K::CaseExpr
        | K::IndexTail
        | K::RightShiftTail
        | K::UnsignedShiftTail
        | K::QualifiedNewTail => first(n).map_or(V::Unknown, |v| expression(cfg, &v)),
        K::UpdateExpr | K::UnaryExpr if let Some(inner) = first(n) => {
            let op = token(n, usize::from(kind(n) == K::UpdateExpr)).unwrap_or_default();
            if matches!(op.as_str(), "++" | "--") {
                return assignment(cfg, n, &inner, &op, None);
            }
            let value = expression(cfg, &inner);
            let unary = match op.as_str() {
                "!" => Unary::Not,
                "-" => Unary::Neg,
                "~" => Unary::Complement,
                _ => Unary::Other,
            };
            cfg.value(n, Op::Unary(unary), [value])
        }
        K::CastExpr
            if let Some(v) = children(n).last()
                && let Some(t) = child(n, K::Type) =>
        {
            let value = expression(cfg, v);
            cfg.fallible(
                n,
                Inst::new(
                    Op::Cast {
                        ty: type_name(&t),
                        safe: false,
                    },
                    [value],
                ),
            )
            .map_or(V::Unknown, V::Result)
        }
        _ => {
            let parts = children(n);
            let [a, b] = parts.as_slice() else {
                return V::Unknown;
            };
            match kind(n) {
                K::CallExpr => call(cfg, n, a, b),
                K::MethodRef => method_reference(cfg, n, a, b),
                K::ConditionalExpr if let [left, right] = children(b).as_slice() => {
                    choose(cfg, n, a, Some((left, right)))
                }
                K::AssignmentExpr => {
                    assignment(cfg, n, a, &token(n, 1).unwrap_or_default(), Some(b))
                }
                K::QualifiedNewExpr => {
                    expression(cfg, a);
                    expression(cfg, b)
                }
                _ => {
                    let left = expression(cfg, a);
                    let right = expression(cfg, b);
                    let op = match kind(n) {
                        K::RightShiftExpr => ">>".into(),
                        K::UnsignedShiftExpr => ">>>".into(),
                        _ => token(n, 1).unwrap_or_default(),
                    };
                    operation(cfg, n, &op, left, right)
                }
            }
        }
    }
}
