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

pub(super) fn copied_place(cfg: &CfgBuilder<'_>, n: &Node) -> Option<CfgPlace> {
    match kind(n) {
        K::NameExpr | K::MemberExpr | K::IndexExpr => Some(cfg.place(spelling(n))),
        K::ExprList => operand(n).and_then(|v| copied_place(cfg, &v)),
        K::ParenExpr => unparen(n).and_then(|v| copied_place(cfg, &v)),
        _ => None,
    }
}

pub(super) fn value_origin(cfg: &CfgBuilder<'_>, n: &Node) -> Option<lignin_base::LocalNodeIndex> {
    if kind(n) == K::ParenExpr
        && let Some(inner) = unparen(n)
    {
        return value_origin(cfg, &inner);
    }
    cfg.local(n)
}

pub(super) fn condition(cfg: &mut CfgBuilder<'_>, n: &Node, yes: Id, no: Id) {
    if cfg.current.is_none() {
        return;
    }
    let k = kind(n);
    if k == K::ParenExpr
        && let Some(inner) = unparen(n)
    {
        condition(cfg, &inner, yes, no);
    } else if k == K::UnaryExpr
        && token(n, 0).as_deref() == Some("!")
        && let Some(inner) = operand(n)
    {
        condition(cfg, &inner, no, yes);
    } else if matches!(k, K::AndExpr | K::OrExpr)
        && let [lhs, rhs] = children(n).as_slice()
    {
        let right = cfg.node(None);
        if k == K::AndExpr {
            condition(cfg, lhs, right, no);
        } else {
            condition(cfg, lhs, yes, right);
        }
        cfg.resume(right);
        condition(cfg, rhs, yes, no);
    } else if k == K::LiteralExpr && matches!(spelling(n).as_str(), "true" | "false") {
        cfg.jump(if spelling(n) == "true" { yes } else { no });
    } else {
        expression(cfg, n);
        let mut test = CfgCondition::Boolean;
        if k == K::EqualityExpr
            && let [a, b] = children(n).as_slice()
        {
            let (a, b) = if spelling(a) == "null" {
                (b, a)
            } else {
                (a, b)
            };
            if spelling(b) == "null" {
                let p = cfg.place(spelling(a));
                test = if token(n, 1).as_deref() == Some("==") {
                    CfgCondition::IsNull(p)
                } else {
                    CfgCondition::NotNull(p)
                };
            }
        } else if k == K::IsExpr
            && let [a, b] = children(n).as_slice()
        {
            let p = cfg.place(spelling(a));
            test = match spelling(b).as_str() {
                "isnull" => CfgCondition::IsNull(p),
                "isnotnull" | "is{}" => CfgCondition::NotNull(p),
                _ => test,
            };
        }
        cfg.branch_on(n, test, yes, no);
    }
}

pub(super) fn expression(cfg: &mut CfgBuilder<'_>, n: &Node) {
    if cfg.current.is_none() {
        return;
    }
    match kind(n) {
        K::NameExpr
        | K::LiteralExpr
        | K::Type
        | K::NamedType
        | K::TypeArgs
        | K::DefaultExpr
        | K::TypeQuery
        | K::RawString
        | K::Directive => {}
        K::ThrowExpr => {
            let value = operand(n);
            if let Some(v) = &value {
                expression(cfg, v);
            }
            let value = value.as_ref().and_then(|v| cfg.local(v));
            cfg.throw_value(n, value);
        }
        K::LambdaExpr | K::AnonymousMethod => capture(cfg, n),
        K::CallExpr | K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
            let mut skip = None;
            chain(cfg, n, &mut skip);
            if let Some(done) = skip {
                cfg.join(done);
            }
        }
        K::NewExpr => creation(cfg, n),
        K::AndExpr | K::OrExpr => {
            let yes = cfg.node(None);
            let no = cfg.node(None);
            condition(cfg, n, yes, no);
            cfg.resume(yes);
            cfg.join(no);
        }
        K::ConditionalExpr => {
            let parts = children(n);
            let [test, tail] = parts.as_slice() else {
                return;
            };
            let arms = children(tail);
            let [left, right] = arms.as_slice() else {
                return;
            };
            cfg.if_else(
                |cfg, yes, no| condition(cfg, test, yes, no),
                |cfg| expression(cfg, left),
                |cfg| expression(cfg, right),
            );
        }
        K::SwitchExpr => switch_expression(cfg, n),
        K::CoalesceExpr | K::AssignmentExpr => {
            let parts = children(n);
            let [lhs, rhs] = parts.as_slice() else { return };
            // A simple store evaluates the location first but does not read it.
            // The receiver check belongs to the store, after evaluating the RHS.
            let store = if kind(n) == K::AssignmentExpr
                && token(n, 1).as_deref() == Some("=")
                && matches!(kind(lhs), K::MemberExpr | K::IndexExpr)
                && let [base, tail] = children(lhs).as_slice()
            {
                expression(cfg, base);
                expression(cfg, tail);
                Some(Op::Dereference {
                    target: cfg.place(spelling(base)),
                    member: member_name(tail),
                    conditional: false,
                })
            } else {
                expression(cfg, lhs);
                None
            };
            let target = cfg.place(spelling(lhs));
            let mut skip = None;
            if kind(n) == K::CoalesceExpr || token(n, 1).as_deref() == Some("??=") {
                let done = cfg.node(None);
                let assign = cfg.node(None);
                cfg.branch_on(lhs, CfgCondition::HasValue(target.clone()), done, assign);
                cfg.resume(assign);
                skip = Some(done);
            }
            expression(cfg, rhs);
            if let Some(store) = store {
                dereference(cfg, lhs, store);
            }
            if kind(n) == K::AssignmentExpr {
                if matches!(kind(lhs), K::MemberExpr | K::IndexExpr)
                    && let Some(value) = cfg.local(rhs)
                {
                    cfg.emit(
                        n,
                        Op::Store {
                            target,
                            value,
                            source: copied_place(cfg, rhs),
                        },
                    );
                } else {
                    assignment(cfg, n, target, Some(rhs), None);
                }
            }
            if let Some(done) = skip {
                cfg.join(done);
            }
        }
        K::AwaitExpr => {
            if let Some(value) = operand(n) {
                expression(cfg, &value);
            }
            cfg.fallible(n, Op::Await);
        }
        K::UpdateExpr | K::UnaryExpr => {
            if let Some(value) = operand(n) {
                expression(cfg, &value);
                if matches!(
                    token(n, usize::from(kind(n) == K::UpdateExpr)).as_deref(),
                    Some("++" | "--")
                ) {
                    cfg.emit(
                        n,
                        Op::Assign {
                            target: cfg.place(spelling(&value)),
                            value: cfg.local(n),
                            source: None,
                        },
                    );
                }
            }
        }
        _ => {
            for part in children(n) {
                expression(cfg, &part);
            }
        }
    }
}

fn switch_expression(cfg: &mut CfgBuilder<'_>, n: &Node) {
    let parts = children(n);
    let [value, tail] = parts.as_slice() else {
        return;
    };
    expression(cfg, value);
    let done = cfg.node(None);
    for arm in children(tail).into_iter().filter_map(ast::SwitchArm::cast) {
        let next = cfg.node(None);
        let matched = cfg.node(None);
        if arm.pattern().is_ok_and(|p| spelling(p.syntax()) == "_") {
            cfg.jump(matched);
        } else {
            cfg.branch_on(arm.syntax(), CfgCondition::Boolean, matched, next);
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
            expression(cfg, value.syntax());
        }
        cfg.jump(done);
        cfg.resume(next);
    }
    if let Some(unmatched) = cfg.current.take() {
        cfg.transfer(unmatched, cfg.routes.thrown, Edge::Exceptional);
    }
    cfg.resume(done);
}

/// All suffixes in one conditional-access chain share the same null continuation.
/// Parentheses and argument expressions begin independent chains.
fn chain(cfg: &mut CfgBuilder<'_>, n: &Node, skip: &mut Option<Id>) {
    match kind(n) {
        K::CallExpr => {
            let Some(call) = ast::CallExpr::cast(n.clone()) else {
                return;
            };
            let (Ok(callee), Ok(args)) = (call.lhs(), call.op()) else {
                return;
            };
            let mut callee = syntax(callee);
            if kind(&callee) == K::InstantiationExpr
                && let Some(base) = operand(&callee)
            {
                callee = base;
            }
            if kind(&callee) == K::NameExpr && spelling(&callee) == "nameof" {
                return;
            }
            let mut receiver = None;
            let mut name = spelling(&callee);
            let mut access = None;
            if matches!(kind(&callee), K::MemberExpr | K::ConditionalAccessExpr)
                && let [base, tail] = children(&callee).as_slice()
                && (kind(tail) == K::MemberTail || child(tail, K::MemberTail).is_some())
            {
                let conditional = kind(&callee) == K::ConditionalAccessExpr;
                let place = eval_receiver(cfg, base, conditional, skip);
                name = member_name(tail);
                receiver = Some(place.clone());
                access = Some(Op::Dereference {
                    target: place,
                    member: name.clone(),
                    conditional,
                });
            } else {
                chain(cfg, &callee, skip);
            }
            // Evaluate the receiver first, then all arguments left-to-right. The
            // receiver check for a regular instance call occurs at invocation.
            let arguments = arguments(cfg, &args);
            if let Some(access) = access {
                cfg.emit(&callee, access);
            }
            cfg.invoke(n, receiver, name, arguments);
        }
        K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
            let parts = children(n);
            let [lhs, tail] = parts.as_slice() else {
                return;
            };
            let conditional = kind(n) == K::ConditionalAccessExpr;
            let target = eval_receiver(cfg, lhs, conditional, skip);
            expression(cfg, tail);
            dereference(
                cfg,
                n,
                Op::Dereference {
                    target,
                    member: member_name(tail),
                    conditional,
                },
            );
        }
        _ => expression(cfg, n),
    }
}

fn eval_receiver(
    cfg: &mut CfgBuilder<'_>,
    base: &Node,
    conditional: bool,
    skip: &mut Option<Id>,
) -> CfgPlace {
    chain(cfg, base, skip);
    let place = cfg.place(spelling(base));
    if conditional {
        let null = *skip.get_or_insert_with(|| cfg.node(None));
        let present = cfg.node(None);
        cfg.branch_on(base, CfgCondition::HasValue(place.clone()), present, null);
        cfg.resume(present);
    }
    place
}

fn dereference(cfg: &mut CfgBuilder<'_>, n: &Node, op: Op) {
    if matches!(&op, Op::Dereference { conditional, target, .. }
        if *conditional || matches!(target.name.as_str(), "this" | "base"))
    {
        cfg.emit(n, op);
    } else {
        cfg.fallible(n, op);
    }
}

pub(super) fn arguments(cfg: &mut CfgBuilder<'_>, args: &ast::CallArgs) -> Vec<CfgArgument> {
    let mut result = Vec::new();
    for arg in args.items().flatten() {
        let Some(site) = cfg.local(arg.syntax()) else {
            continue;
        };
        let Ok(value) = arg.value() else { continue };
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
        expression(cfg, &expr);
        let place = match kind(&expr) {
            K::DeclaredValue => token(&expr, 1).map(|name| cfg.declare(&expr, name)),
            _ => copied_place(cfg, &expr),
        };
        let name = arg
            .label()
            .and_then(|label| label.name().ok())
            .map(|t| t.text(text).to_owned());
        result.push(CfgArgument {
            syntax: site,
            name,
            mode,
            place,
        });
    }
    result
}

fn creation(cfg: &mut CfgBuilder<'_>, n: &Node) {
    let Some(creation) = operand(n) else { return };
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
                K::Dimension => expression(cfg, &part),
                K::InitList => initializer = Some(part),
                _ => ty = spelling(&part),
            }
        }
    }
    cfg.construct(n, ty, args);
    if let Some(init) = initializer {
        expression(cfg, &init);
    }
}

fn capture(cfg: &mut CfgBuilder<'_>, n: &Node) {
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
            visible.then_some(local)
        })
        .collect();
    cfg.emit(n, Op::Capture { places });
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
