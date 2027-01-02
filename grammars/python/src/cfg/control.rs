use super::*;
use expr::{assign, condition, expression};

fn suite(n: &Node) -> Option<Node> {
    children(n)
        .into_iter()
        .find(|c| matches!(kind(c), K::BlockSuite | K::SingleLineSuite))
}

fn block(cfg: &mut CfgBuilder<'_>, n: &Node) {
    if let Some(body) = suite(n) {
        statement(cfg, &body);
    }
}

fn if_stmt(cfg: &mut CfgBuilder<'_>, n: &Node) {
    let done = cfg.node(None);
    for clause in std::iter::once(n.clone())
        .chain(children(n).into_iter().filter(|x| kind(x) == K::ElifClause))
    {
        let Some(test) = children(&clause).into_iter().next() else {
            continue;
        };
        let yes = cfg.node(None);
        let no = cfg.node(None);
        condition(cfg, &test, yes, no);
        cfg.resume(yes);
        block(cfg, &clause);
        cfg.jump(done);
        cfg.resume(no);
    }
    if let Some(other) = child(n, K::ElseClause) {
        block(cfg, &other);
    }
    cfg.join(done);
}

fn loop_stmt(cfg: &mut CfgBuilder<'_>, n: &Node, asynchronous: bool) {
    let parts = children(n);
    let Some(first) = parts.first() else { return };
    let iterator = if kind(n) == K::ForStmt {
        let Some(source) = parts.get(1) else { return };
        let iterable = expression(cfg, source);
        Some(fallible(
            cfg,
            source,
            Op::IterationStart {
                asynchronous,
                indexed: false,
            },
            [iterable],
        ))
    } else {
        None
    };
    // Exhaustion falls through the else suite. A break skips that suite,
    // unwinding any with/finally frames inside the loop on the way out.
    let after = cfg.node(None);
    cfg.loop_body(
        n,
        false,
        |cfg, yes, no| {
            if let Some(iter) = &iterator {
                let more = fallible(cfg, n, Op::IterationNext { asynchronous }, [iter.clone()]);
                cfg.branch_on(n, more, yes, no);
            } else {
                condition(cfg, first, yes, no);
            }
        },
        |cfg| {
            cfg.routes.on_break = Some(cfg.target(after));
            if let Some(iter) = &iterator {
                let value = fallible(cfg, first, Op::IterationValue, [iter.clone()]);
                assign(cfg, first, value, None);
            }
            block(cfg, n);
        },
        |_| {},
    );
    if let Some(other) = child(n, K::ElseClause) {
        block(cfg, &other);
    }
    cfg.join(after);
}

fn with_stmt(cfg: &mut CfgBuilder<'_>, n: &Node, asynchronous: bool) {
    let scope = cfg.scope();
    let mut items = Vec::new();
    for part in children(n) {
        match kind(&part) {
            K::WithItem => items.push(part),
            K::WithItemList => items.extend(children(&part)),
            _ => {}
        }
    }
    for item in items {
        let parts = children(&item);
        let Some(mut context) = parts.first().cloned() else {
            continue;
        };
        while let Some(inner) = expr::grouped(&context) {
            context = inner;
        }
        let manager = expression(cfg, &context);
        if let Some(open) = cfg
            .local(&context)
            .and_then(|id| cfg.intrinsic_calls.get_mut(&id))
            && open.returns_owned
        {
            // ScopeEnter acquires the stream once entry succeeds and cleanup
            // can run. Keep its identity through the call to __enter__.
            open.returns_owned = false;
            open.fresh_result = true;
            if !asynchronous && let Some(id) = cfg.local(&item) {
                cfg.intrinsic_calls.insert(
                    id,
                    lignin_sem::flow::FunctionSummary {
                        return_alias: Some(lignin_sem::flow::Target::Receiver),
                        return_null: lignin_sem::flow::Nullness::NonNull,
                        ..Default::default()
                    },
                );
            }
        }
        let enter = if asynchronous {
            "__aenter__"
        } else {
            "__enter__"
        };
        let mut entered = cfg.invoke(&item, Some(manager.clone()), enter.into(), vec![]);
        if asynchronous {
            entered = fallible(cfg, &item, Op::Await, [entered]);
        }
        // Protect only after successful entry. The exit belongs to the saved
        // manager, even if the as-target is a different object or gets rebound.
        let saved = cfg.temporary("manager".into());
        cfg.emit(
            &item,
            Inst::new(Op::ScopeEnter, [manager]).bind(saved.clone()),
        );
        let origin = item.clone();
        cfg.protect(Some(&item), move |cfg| {
            let entry = cfg.node(Some(&origin));
            if let Some(from) = cfg.current.take() {
                cfg.edge(from, entry, Edge::UnconditionalCleanup);
            }
            cfg.resume(entry);
            fallible(
                cfg,
                &origin,
                Op::Cleanup { asynchronous },
                [V::Local(saved.clone())],
            );
        });
        if let Some(target) = parts.get(1) {
            assign(cfg, target, entered, None);
        }
    }
    block(cfg, n);
    cfg.leave_scope(scope);
}

fn try_stmt(cfg: &mut CfgBuilder<'_>, n: &Node) {
    let scope = cfg.scope();
    if let Some(clause) = child(n, K::FinallyClause)
        && let Some(body) = suite(&clause)
    {
        cfg.protect(Some(&clause), move |cfg| statement(cfg, &body));
    }
    let outer = cfg.routes.thrown;
    cfg.try_catch(
        |cfg| {
            block(cfg, n);
            // An exception raised by else bypasses the sibling except clauses.
            cfg.routes.thrown = outer;
            if let Some(other) = child(n, K::ElseClause) {
                block(cfg, &other);
            }
        },
        children(n)
            .into_iter()
            .filter(|x| kind(x) == K::ExceptClause),
        |cfg, handler, next| {
            if let Some(ty) = child(handler, K::ExprList) {
                let matched = cfg.node(Some(handler));
                cfg.branch_on(handler, V::Unknown, matched, next);
                cfg.resume(matched);
                let words = tokens(handler);
                let end = words.iter().position(|t| t == ":").unwrap_or(words.len());
                if let Some(pair) = words[..end].windows(2).find(|p| p[0] == "as") {
                    let mut inst =
                        Inst::new(Op::CaughtException, []).bind(cfg.place(pair[1].clone()));
                    inst.ty = Some(spelling(&ty));
                    cfg.emit(handler, inst);
                }
            }
        },
        |cfg, handler| block(cfg, &handler),
    );
    cfg.leave_scope(scope);
}

fn match_stmt(cfg: &mut CfgBuilder<'_>, n: &Node) {
    let (Some(subject), Some(cases)) = (child(n, K::ExprList), child(n, K::MatchSuite)) else {
        return;
    };
    let value = expression(cfg, &subject);
    let done = cfg.node(None);
    for case in children(&cases) {
        let parts = children(&case);
        let Some(pattern) = parts.first() else {
            continue;
        };
        let next = cfg.node(None);
        let name = spelling(pattern);
        if name != "_" {
            if lignin_sem::driver::identifier(&name)
                && !matches!(name.as_str(), "True" | "False" | "None")
            {
                cfg.assign(pattern, cfg.place(name), value.clone());
            } else {
                let matched = cfg.node(None);
                let test = match name.as_str() {
                    "None" => cfg.value(pattern, Op::Unary(Unary::IsNull), [value.clone()]),
                    s if s.starts_with(['\'', '"'])
                        || s.parse::<i64>().is_ok()
                        || matches!(s, "True" | "False") =>
                    {
                        let lit = cfg.value(pattern, Op::Const(expr::constant(s)), []);
                        cfg.value(pattern, Op::Binary(Binary::Eq), [value.clone(), lit])
                    }
                    _ => V::Unknown,
                };
                cfg.branch_on(pattern, test, matched, next);
                cfg.resume(matched);
            }
        }
        if let [_, guard, _] = parts.as_slice() {
            let accepted = cfg.node(None);
            condition(cfg, guard, accepted, next);
            cfg.resume(accepted);
        }
        block(cfg, &case);
        cfg.jump(done);
        cfg.resume(next);
    }
    cfg.join(done);
}

pub(super) fn statement(cfg: &mut CfgBuilder<'_>, n: &Node) {
    if cfg.current.is_none() {
        cfg.omit(n);
        return;
    }
    match kind(n) {
        K::Module | K::SingleLineSuite | K::BlockSuite | K::DecoratedDef => {
            for stmt in children(n) {
                statement(cfg, &stmt);
            }
        }
        K::FuncDef => {
            if let Some(c) = cfg
                .local(n)
                .and_then(|id| cfg.context.closures.get(&id))
                .cloned()
            {
                let v = cfg.capture(n, Some(c.body), &c.captures, c.may_invoke);
                if let Some(name) = n.token_at_slot(1, text) {
                    cfg.assign(n, cfg.place(name.text(text).into()), v);
                }
            }
        }
        K::AssignStmt => expr::assignment(cfg, n),
        K::ExprStmt | K::Decorator => {
            if let Some(expr) = children(n).first() {
                expression(cfg, expr);
            }
        }
        K::IfStmt => if_stmt(cfg, n),
        K::MatchStmt => match_stmt(cfg, n),
        K::ForStmt | K::WhileStmt => loop_stmt(cfg, n, false),
        K::WithStmt => with_stmt(cfg, n, false),
        K::TryStmt => try_stmt(cfg, n),
        K::AsyncStmt => {
            if let Some(inner) = children(n).first() {
                match kind(inner) {
                    K::ForStmt => loop_stmt(cfg, inner, true),
                    K::WithStmt => with_stmt(cfg, inner, true),
                    _ => statement(cfg, inner),
                }
            }
        }
        K::ReturnStmt => {
            let value = if let Some(expr) = child(n, K::ExprList) {
                expression(cfg, &expr)
            } else {
                cfg.value(n, Op::Const(Constant::Null), [])
            };
            cfg.return_value(n, Some(value));
        }
        K::RaiseStmt => {
            let values = children(n)
                .iter()
                .map(|x| expression(cfg, x))
                .collect::<Vec<_>>();
            cfg.throw_value(n, values.into_iter().next());
        }
        K::BreakStmt | K::ContinueStmt => {
            let target = if kind(n) == K::BreakStmt {
                cfg.routes.on_break
            } else {
                cfg.routes.on_continue
            };
            if let Some(dest) = target {
                let jump = cfg.node(Some(n));
                cfg.join(jump);
                if let Some(from) = cfg.current.take() {
                    cfg.transfer(from, dest, Edge::Normal);
                }
            }
        }
        K::AssertStmt => {
            let parts = children(n);
            if let Some(test) = parts.first() {
                cfg.if_else(
                    |cfg, yes, no| condition(cfg, test, yes, no),
                    |_| {},
                    |cfg| {
                        let message = parts.get(1).map(|x| expression(cfg, x));
                        cfg.throw_value(n, message);
                    },
                );
            }
        }
        _ => {}
    }
}
