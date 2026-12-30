use super::*;

fn operand(n: &Node) -> Option<Node> {
    children(n).into_iter().next()
}

fn unparen(n: &Node) -> Option<Node> {
    let parts = children(n);
    match parts.as_slice() {
        [item] if kind(item) == K::TupleItem => operand(item),
        _ => None,
    }
}

fn member_name(tail: &Node) -> String {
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
        _ => {
            let value = expression(cfg, n);
            cfg.branch_on(n, value, yes, no);
        }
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

fn literal(n: &Node) -> Constant {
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
        K::NameExpr => cfg.value(n, Op::Copy, [V::Local(cfg.place(spelling(n)))]),
        K::Expr if matches!(token(n, 0).as_deref(), Some("this" | "base")) => {
            cfg.value(n, Op::Receiver, [])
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
        K::AndExpr | K::OrExpr => choose(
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
        K::IsExpr | K::AsExpr | K::CastExpr => {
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
            let tail = spelling(b);
            let op = match tail.as_str() {
                "isnull" => Op::Unary(Unary::IsNull),
                "isnotnull" | "is{}" => Op::Unary(Unary::Present),
                _ if kind(n) == K::AsExpr => Op::Cast {
                    ty: tail.trim_start_matches("as").into(),
                    safe: true,
                },
                _ => Op::TypeTest(tail.trim_start_matches("is").into()),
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
            } else {
                cfg.value(n, Op::Binary(op), [l, r])
            }
        }
        K::ParenExpr if let Some(inner) = unparen(n) => expression(cfg, &inner),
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

fn location(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Destination> {
    match kind(n) {
        K::NameExpr => Some(Destination::Local(cfg.place(spelling(n)))),
        K::DeclaredValue => Some(Destination::Local(cfg.declare(n, token(n, 1)?))),
        K::ParenExpr => location(cfg, &unparen(n)?),
        K::MemberExpr | K::IndexExpr => {
            let parts = children(n);
            let [base, tail] = parts.as_slice() else {
                return None;
            };
            let base = expression(cfg, base);
            Some(Destination::Address(address(cfg, n, base, tail)))
        }
        _ => None,
    }
}

fn read(cfg: &mut CfgBuilder<'_>, n: &Node, dest: &Destination) -> V {
    match dest {
        Destination::Local(p) => cfg.value(n, Op::Copy, [V::Local(p.clone())]),
        Destination::Address(a) => fallible(cfg, n, Op::Load, [a.clone()]),
    }
}

fn write(cfg: &mut CfgBuilder<'_>, n: &Node, dest: Destination, v: V) {
    match dest {
        Destination::Local(p) => {
            cfg.assign(n, p, v);
        }
        Destination::Address(a) => {
            fallible(cfg, n, Op::Store, [a, v]);
        }
    }
}

fn assignment(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let parts = children(n);
    let [lhs, rhs] = parts.as_slice() else {
        return V::Unknown;
    };
    let op = token(n, 1).unwrap_or_default();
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
    cfg.value(n, Op::Switch, [selector]);
    let slot = cfg.temporary(String::new());
    let done = cfg.node(None);
    for arm in children(tail).into_iter().filter_map(ast::SwitchArm::cast) {
        let next = cfg.node(None);
        let matched = cfg.node(None);
        if arm.pattern().is_ok_and(|p| spelling(p.syntax()) == "_") {
            cfg.jump(matched);
        } else {
            cfg.branch_on(arm.syntax(), V::Unknown, matched, next);
        }
        cfg.resume(matched);
        if let Some(guard) = child(arm.syntax(), K::WhenClause).and_then(ast::WhenClause::cast)
            && let Ok(cond) = guard.condition()
        {
            let yes = cfg.node(None);
            condition(cfg, cond.syntax(), yes, next);
            cfg.resume(yes);
        }
        if let Ok(value) = arm.value() {
            let v = expression(cfg, value.syntax());
            cfg.assign(n, slot.clone(), v);
        }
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
            let (receiver, name) =
                if matches!(kind(&callee), K::MemberExpr | K::ConditionalAccessExpr)
                    && let [base, tail] = children(&callee).as_slice()
                    && (kind(tail) == K::MemberTail || child(tail, K::MemberTail).is_some())
                {
                    let receiver =
                        eval_receiver(cfg, base, kind(&callee) == K::ConditionalAccessExpr, skip);
                    (Some(receiver), member_name(tail))
                } else if kind(&callee) == K::NameExpr {
                    let name = spelling(&callee);
                    if name == "nameof" {
                        return cfg.value(
                            n,
                            Op::Const(Constant::Text(spelling(args.syntax()))),
                            [],
                        );
                    }
                    (None, name)
                } else {
                    (Some(chain(cfg, &callee, skip)), String::new())
                };
            let args = arguments(cfg, &args);
            cfg.invoke(n, receiver, name, args)
        }
        K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
            let parts = children(n);
            let [lhs, tail] = parts.as_slice() else {
                return V::Unknown;
            };
            let value = eval_receiver(cfg, lhs, kind(n) == K::ConditionalAccessExpr, skip);
            let addr = address(cfg, n, value, tail);
            fallible(cfg, n, Op::Load, [addr])
        }
        _ => expression(cfg, n),
    }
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
                    expression(cfg, &part);
                }
                K::InitList => initializer = Some(part),
                _ => ty = spelling(&part),
            }
        }
    }
    let instance = cfg.construct(n, ty, args);
    if let Some(init) = initializer {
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

fn capture(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    // When the declaration is available, a callee may itself be a delegate
    // parameter. A type qualifier is not a captured variable.
    let enclosing = enclosing_names(n);
    let places = free_names(n)
        .into_iter()
        .filter_map(|(name, direct_call)| {
            let local = cfg.place(name.clone());
            let visible = local.declaration.is_some()
                || name == "this"
                || enclosing
                    .as_ref()
                    .map_or(!direct_call, |names| names.contains(&name));
            visible.then_some(V::Local(local))
        })
        .collect::<Vec<_>>();
    cfg.value(n, Op::Capture, places)
}

fn declared_name(n: &Node) -> Option<String> {
    match kind(n) {
        K::LambdaExprParams => token(n, 0),
        K::LambdaParam | K::Parameter => token(n, 3),
        K::VariableName | K::ForeachStmtVariable => token(n, 0),
        K::DeclaredValue => token(n, 1),
        K::CatchBinding => token(n, 2),
        _ => None,
    }
}

fn enclosing_names(n: &Node) -> Option<std::collections::BTreeSet<String>> {
    let mut names = None;
    let mut ancestor = n.parent();
    while let Some(owner) = ancestor {
        ancestor = owner.parent();
        match kind(&owner) {
            K::MethodDecl
            | K::ConstructorDecl
            | K::OperatorDecl
            | K::ConversionDecl
            | K::LambdaExpr
            | K::AnonymousMethod
            | K::PropertyDecl
            | K::Accessor => {
                let names = names.get_or_insert_with(std::collections::BTreeSet::new);
                let mut stack = children(&owner);
                while let Some(part) = stack.pop() {
                    match kind(&part) {
                        K::ParamList
                        | K::ConditionalParams
                        | K::LambdaParams
                        | K::LambdaExprParams => {
                            names.extend(declared_name(&part));
                            stack.extend(children(&part));
                        }
                        K::Parameter | K::LambdaParam => names.extend(declared_name(&part)),
                        _ => {}
                    }
                }
                if let Some(accessor) = ast::Accessor::cast(owner)
                    && accessor
                        .name()
                        .is_ok_and(|t| matches!(t.text(text), "set" | "init" | "add" | "remove"))
                {
                    names.insert("value".into());
                }
            }
            // Outer lexical variables are not in the inner body's local ID space.
            K::Block if names.is_some() => {
                let mut stack = children(&owner);
                while let Some(part) = stack.pop() {
                    match kind(&part) {
                        K::VarDecl | K::LocalDecl | K::Declarators | K::Variable | K::UsingStmt => {
                            stack.extend(children(&part))
                        }
                        K::VariableName => names.as_mut().unwrap().extend(declared_name(&part)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    names
}

fn free_names(n: &Node) -> BTreeMap<String, bool> {
    let mut used = BTreeMap::new();
    let modifiers = if kind(n) == K::AnonymousMethod { 0 } else { 1 };
    if let Some(group) = n.child_at_slot(modifiers, text)
        && group
            .children_with_tokens(text)
            .iter()
            .any(|e| matches!(e, SyntaxElement::Token(t) if K::from_raw(t.kind()) == K::KwStatic))
    {
        return used;
    }
    let mut bound = std::collections::BTreeSet::new();
    let mut stack = children(n);
    while let Some(node) = stack.pop() {
        bound.extend(declared_name(&node));
        match kind(&node) {
            K::LambdaExpr | K::AnonymousMethod | K::LocalFunction => {
                for (name, direct) in free_names(&node) {
                    used.entry(name)
                        .and_modify(|all| *all &= direct)
                        .or_insert(direct);
                }
                continue;
            }
            K::Expr if matches!(token(&node, 0).as_deref(), Some("this" | "base")) => {
                used.insert("this".into(), false);
            }
            K::CallExpr
                if operand(&node).is_some_and(|callee| {
                    kind(&callee) == K::NameExpr && spelling(&callee) == "nameof"
                }) =>
            {
                continue;
            }
            K::NameExpr => {
                let direct = node.parent().is_some_and(|p| {
                    kind(&p) == K::CallExpr && node.parent_slot_index() == Some(0)
                });
                used.entry(spelling(&node))
                    .and_modify(|all| *all &= direct)
                    .or_insert(direct);
            }
            _ => {}
        }
        stack.extend(children(&node));
    }
    used.retain(|name, _| !bound.contains(name));
    used
}
