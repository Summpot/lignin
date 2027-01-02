use super::*;

pub(super) fn statement(cfg: &mut CfgBuilder<'_>, n: &Node) {
    use ast::Stmt::*;
    if cfg.current.is_none() {
        cfg.omit(n);
        return;
    }
    let Some(stmt) = ast::Stmt::cast(n.clone()) else {
        match kind(n) {
            K::ArrowBody => {
                let value = ast::ArrowBody::cast(n.clone())
                    .and_then(|b| b.value().ok())
                    .map(syntax);
                return_value(cfg, n, value.as_ref());
            }
            K::ConstructorInitializer => {
                if let Some(init) = ast::ConstructorInitializer::cast(n.clone()) {
                    if let Ok(args) = init.args() {
                        let name = init
                            .target()
                            .map(|t| t.text(text).to_owned())
                            .unwrap_or_default();
                        let arguments = arguments(cfg, &args);
                        cfg.invoke(n, None, name, arguments);
                    }
                    if let Ok(body) = init.body() {
                        statement(cfg, body.syntax());
                    }
                }
            }
            K::ConditionalBody | K::ConditionalItems => alternatives(cfg, n),
            K::NamespaceDecl
            | K::TypeDecl
            | K::UsingDirective
            | K::ExternAlias
            | K::DisabledText => {}
            K::LocalDecl => declaration(cfg, n, None),
            _ => {
                expression(cfg, n);
            }
        }
        return;
    };
    match stmt {
        Block(block) => statements(
            cfg,
            &block.stmts().flatten().map(syntax).collect::<Vec<_>>(),
        ),
        IfStmt(stmt) => if_stmt(cfg, &stmt),
        SwitchStmt(stmt) => switch_stmt(cfg, &stmt),
        TryStmt(stmt) => try_stmt(cfg, &stmt),
        UsingStmt(stmt) => using_stmt(cfg, &stmt),
        VarDecl(_) => declaration(cfg, n, None),
        ReturnStmt(ret) => return_value(cfg, n, ret.value().as_ref().map(AstNode::syntax)),
        JumpStmt(_) => jump_stmt(cfg, n),
        LabelStmt(_) => {}
        ExprStmt(stmt) => {
            if let Ok(expr) = stmt.value() {
                expression(cfg, expr.syntax());
            }
        }
        ForStmt(stmt) => {
            let scope = cfg.scope();
            if let Some(init) = stmt.init() {
                statement(cfg, init.syntax());
            }
            loop_stmt(
                cfg,
                n,
                stmt.body().ok().map(syntax),
                stmt.cond().map(syntax),
                stmt.update().map(syntax),
            );
            cfg.leave_scope(scope);
        }
        ForeachStmt(stmt) => foreach_stmt(cfg, &stmt),
        LockStmt(stmt) => lock_stmt(cfg, &stmt),
        WhileStmt(stmt) => loop_stmt(
            cfg,
            n,
            stmt.body().ok().map(syntax),
            stmt.cond().ok().map(syntax),
            None,
        ),
        DoStmt(stmt) => loop_stmt(
            cfg,
            n,
            stmt.body().ok().map(syntax),
            stmt.cond().ok().map(syntax),
            None,
        ),
        ConditionalStatements(_) => alternatives(cfg, n),
        YieldStmt(_) if token(n, 1).as_deref() == Some("break") => return_value(cfg, n, None),
        CheckedStmt(_) | FixedStmt(_) | YieldStmt(_) => {
            for part in children(n) {
                statement(cfg, &part);
            }
        }
        LocalFunction(_) | MemberDecl(_) | Attributes(_) | Directive(_) | CaseClause(_)
        | EmptyStmt(_) => {}
    }
}

pub(super) fn statements(cfg: &mut CfgBuilder<'_>, statements: &[Node]) {
    let scope = cfg.scope();
    // Local functions are in scope throughout their block, including before
    // their declaration. Only a use materializes the captured environment.
    for stmt in statements {
        if let Some(name) = local_function_name(stmt) {
            cfg.declare(stmt, name);
        }
    }
    cfg.labeled_block(
        statements,
        |stmt| {
            let label = ast::LabelStmt::cast(stmt.clone())?;
            Some((stmt, label.name().ok()?.text(text).to_owned()))
        },
        statement,
    );
    cfg.leave_scope(scope);
}

fn jump_stmt(cfg: &mut CfgBuilder<'_>, n: &Node) {
    let word = token(n, 0);
    let target = match word.as_deref() {
        Some("break") => cfg.routes.on_break,
        Some("continue") => cfg.routes.on_continue,
        Some("goto") => {
            let dest = spelling(n);
            let label = dest
                .strip_prefix("goto")
                .unwrap_or(&dest)
                .trim_end_matches(';');
            cfg.label(label)
        }
        _ => None,
    };
    let jump = cfg.node(Some(n));
    cfg.jump(jump);
    if let Some(target) = target {
        cfg.transfer(jump, target, Edge::Normal);
    }
}

fn if_stmt(cfg: &mut CfgBuilder<'_>, stmt: &ast::IfStmt) {
    let Ok(cond) = stmt.cond() else { return };
    cfg.if_else(
        |cfg, yes, no| condition(cfg, cond.syntax(), yes, no),
        |cfg| {
            if let Ok(body) = stmt.body() {
                statement(cfg, body.syntax());
            }
        },
        |cfg| {
            for other in children(stmt.syntax())
                .into_iter()
                .filter(|n| kind(n) == K::ConditionalElse)
            {
                alternatives(cfg, &other);
            }
            if let Some(other) = stmt.other() {
                statement(cfg, other.syntax());
            }
        },
    );
}

fn loop_stmt(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    body: Option<Node>,
    test: Option<Node>,
    update: Option<Node>,
) {
    cfg.loop_body(
        n,
        kind(n) == K::DoStmt,
        |cfg, yes, no| {
            if let Some(test) = test {
                condition(cfg, &test, yes, no);
            } else {
                cfg.jump(yes);
            }
        },
        |cfg| {
            if let Some(body) = body {
                statement(cfg, &body)
            }
        },
        |cfg| {
            if let Some(update) = update {
                expression(cfg, &update);
            }
        },
    );
}

fn lock_stmt(cfg: &mut CfgBuilder<'_>, stmt: &ast::LockStmt) {
    let scope = cfg.scope();
    let gate = stmt
        .value()
        .map_or(V::Unknown, |v| expression(cfg, v.syntax()));
    let n = stmt.syntax().clone();
    cfg.fallible(&n, Inst::new(Op::MonitorEnter, [gate.clone()]));
    // The failed Enter edge bypasses Exit. Reassignment inside the body
    // cannot change the evaluated object whose monitor is held.
    cfg.protect(Some(stmt.syntax()), move |cfg| {
        cfg.emit(&n, Inst::new(Op::MonitorExit, [gate.clone()]));
    });
    if let Ok(body) = stmt.body() {
        statement(cfg, body.syntax());
    }
    cfg.leave_scope(scope);
}

fn foreach_stmt(cfg: &mut CfgBuilder<'_>, stmt: &ast::ForeachStmt) {
    let scope = cfg.scope();
    let n = stmt.syntax();
    let asynchronous = token(n, 0).as_deref() == Some("await");
    let source = stmt
        .source()
        .map_or(V::Unknown, |v| expression(cfg, v.syntax()));
    let indexed = cfg
        .local(n)
        .is_some_and(|id| cfg.context.operations.indexed_iterations.contains(&id));
    let Some(start) = cfg.fallible(
        n,
        Inst::new(
            Op::IterationStart {
                asynchronous,
                indexed,
            },
            [source],
        ),
    ) else {
        cfg.leave_scope(scope);
        return;
    };
    let cleanup = n.clone();
    cfg.protect(Some(n), move |cfg| {
        cfg.fallible(
            &cleanup,
            Inst::new(Op::IterationEnd { asynchronous }, [V::Result(start)]),
        );
    });
    cfg.loop_body(
        n,
        false,
        |cfg, yes, no| {
            let more = cfg.fallible(
                n,
                Inst::new(Op::IterationNext { asynchronous }, [V::Result(start)]),
            );
            cfg.branch_on(n, more.map_or(V::Unknown, V::Result), yes, no);
        },
        |cfg| {
            if let Ok(variable) = stmt.variable() {
                let site = variable.syntax();
                let mut item = Inst::new(Op::IterationValue, [V::Result(start)]);
                if let Some(target) = child(site, K::Deconstruction) {
                    if let Some(value) = cfg.fallible(site, item) {
                        tuple::iteration(cfg, &target, V::Result(value));
                    }
                } else {
                    let target = cfg.declare(site, spelling(site));
                    item.ty = stmt
                        .field_type()
                        .map(|t| spelling(t.syntax()))
                        .filter(|t| t != "var")
                        .or_else(|| {
                            cfg.local(site)
                                .and_then(|id| cfg.context.operations.elements.get(&id))
                                .map(|ty| ty.name.clone())
                        });
                    cfg.fallible(site, item.bind(target));
                }
            }
            if let Ok(body) = stmt.body() {
                statement(cfg, body.syntax());
            }
        },
        |_| {},
    );
    cfg.leave_scope(scope);
}

fn switch_stmt(cfg: &mut CfgBuilder<'_>, stmt: &ast::SwitchStmt) {
    let (Ok(cond), Ok(block)) = (stmt.cond(), stmt.body()) else {
        return;
    };
    let selector = expression(cfg, cond.syntax());
    let Some(dispatch) = cfg.emit(stmt.syntax(), Inst::new(Op::Switch, [selector.clone()])) else {
        return;
    };
    let after = cfg.structural_node(stmt.syntax(), lignin_sem::CfgNodeRole::SwitchJoin);
    let mut default = after;
    let mut cases = BTreeMap::new();
    let mut sections = Vec::new();
    // A local function declared directly in one section is visible in the
    // entire switch block, even after an unconditional break.
    let switch_scope = cfg.scope();
    for item in block.stmts().flatten() {
        let n = item.syntax();
        if let Some(name) = local_function_name(n) {
            cfg.declare(n, name);
        } else if kind(n) == K::CaseClause {
            let entry = cfg.node(Some(n));
            let key = spelling(n).trim_end_matches(':').to_owned();
            if key == "default" {
                default = entry;
            }
            cases.insert(key, cfg.target(entry));
            sections.push((entry, n.clone(), Vec::new()));
        } else if let Some((_, _, body)) = sections.last_mut() {
            body.push(n.clone());
        }
    }

    // Test labels in source order. The default label is the last dispatch choice
    // regardless of its physical position in the block.
    let fallback = cfg.node(None);
    cfg.branch(fallback, default, Branch::Default);
    let mut test = Some(dispatch);
    cfg.with_jump_table(cases, |cfg| {
        let old_break = cfg.routes.on_break.replace(cfg.target(after));
        for (index, (entry, label, body)) in sections.iter().enumerate() {
            let scope = cfg.scope();
            if *entry != default {
                cfg.current = test;
                let next = cfg.node(None);
                expr::case_test(cfg, label, &selector, *entry, next);
                cfg.resume(next);
                test = cfg.current.take();
            }
            cfg.resume(*entry);
            for part in body {
                statement(cfg, part);
            }
            cfg.leave_scope(scope);
            if body.is_empty()
                && let Some((next, _, _)) = sections.get(index + 1)
            {
                cfg.jump(*next);
            } else {
                cfg.jump(after);
            }
        }
        cfg.current = test;
        cfg.jump(fallback);
        cfg.routes.on_break = old_break;
    });
    cfg.join(after);
    cfg.leave_scope(switch_scope);
}

/// The source view may contain several alternatives. They never execute sequentially.
fn alternatives(cfg: &mut CfgBuilder<'_>, n: &Node) {
    fn collect(n: &Node, groups: &mut Vec<Vec<Node>>, has_else: &mut bool) {
        for part in n.children_with_tokens(text) {
            match part {
                SyntaxElement::Node(c) if c.header().is_list() || kind(&c) == K::Unknown => {
                    collect(&c, groups, has_else)
                }
                SyntaxElement::Node(c) => groups.last_mut().unwrap().push(c),
                SyntaxElement::Token(t) => match K::from_raw(t.kind()) {
                    K::PpElse | K::PpElif => {
                        *has_else |= K::from_raw(t.kind()) == K::PpElse;
                        groups.push(Vec::new());
                    }
                    K::SkippedAlt => *has_else = true,
                    _ => {}
                },
            }
        }
    }
    let mut groups = vec![vec![]];
    let mut has_else = false;
    collect(n, &mut groups, &mut has_else);
    if !has_else {
        groups.push(Vec::new());
    }
    cfg.alternatives(groups, |cfg, group| {
        for part in group {
            statement(cfg, &part);
        }
    });
}
