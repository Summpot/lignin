use super::*;

/// A finally continuation keeps the labels and handler of its lexical scope.
#[derive(Clone, Default)]
pub(super) struct Control {
    labels: BTreeMap<String, CfgTarget>,
    thrown: Option<CfgPlace>,
}

/// var has function scope, including declarations inside loops and handlers.
pub(super) fn hoist(cfg: &mut CfgBuilder<'_>, root: &Node) {
    let mut work = children(root);
    while let Some(n) = work.pop() {
        match kind(&n) {
            K::FuncDecl
            | K::FunctionExpr
            | K::ArrowExpr
            | K::ClassDecl
            | K::ClassExpr
            | K::MemberBody
            | K::FieldInitializer => continue,
            K::VarBindings if has_token(&n, "var") => {
                for b in bindings(&n) {
                    if let Some(name) = bound_name(&b)
                        && cfg.place(name.clone()).declaration.is_none()
                    {
                        let place = cfg.declare(&b, name);
                        let value = null(cfg, &b);
                        expr::store_local(cfg, &b, place, value, None, None);
                    }
                }
            }
            _ => work.extend(children(&n)),
        }
    }
}

fn bindings(n: &Node) -> Vec<Node> {
    match kind(n) {
        K::Binding | K::ConstBinding => vec![n.clone()],
        K::VarDecl
        | K::UsingDecl
        | K::UsingBindings
        | K::VarBindings
        | K::ConstBindings
        | K::Bindings => children(n).iter().flat_map(bindings).collect(),
        _ => Vec::new(),
    }
}

fn declare(cfg: &mut CfgBuilder<'_>, n: &Node, iteration: Option<V>) {
    let using = kind(n) == K::UsingBindings;
    let var = has_token(n, "var");
    for b in bindings(n) {
        let Some(pattern) = first(&b) else { continue };
        let rhs = binding_value(&b);
        if var && rhs.is_none() && iteration.is_none() {
            continue;
        }
        let value = if let Some(v) = &iteration {
            v.clone()
        } else if let Some(v) = &rhs {
            expression(cfg, v)
        } else if has_token(&b, "!") {
            cfg.value(&b, Op::Unary(Unary::Other), [V::Unknown])
        } else {
            null(cfg, &b)
        };
        if using {
            cfg.scoped_cleanup(&b, spelling(&pattern), value.clone(), has_token(n, "await"));
        }
        let ty = annotation(&b);
        if kind(&pattern) == K::BindingName {
            let name = spelling(&pattern);
            let mut place = cfg.place(name.clone());
            if !var && place.declaration != cfg.local(&pattern) {
                place = cfg.declare(&pattern, name);
            }
            expr::store_local(
                cfg,
                &b,
                place,
                value,
                rhs.as_ref().or(iteration.as_ref().map(|_| n)),
                (!ty.is_empty()).then_some(ty),
            );
        } else {
            expr::pattern(cfg, &pattern, value, true);
        }
    }
}

impl Control {
    pub(super) fn statement(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        if cfg.current.is_none() {
            cfg.omit(n);
            return;
        }
        let items = children(n);
        match kind(n) {
            K::Program | K::Block => {
                let scope = cfg.scope();
                // Closures can capture a lexical binding before its initializer.
                for stmt in &items {
                    let decl = if kind(stmt) == K::ExportDecl {
                        child(stmt, K::VarDecl)
                    } else {
                        Some(stmt.clone())
                    };
                    if let Some(group) = decl.as_ref().and_then(first)
                        && matches!(
                            kind(&group),
                            K::ConstBindings | K::VarBindings | K::UsingBindings
                        )
                        && !has_token(&group, "var")
                    {
                        for binding in bindings(&group) {
                            if let Some(name) = child(&binding, K::BindingName) {
                                cfg.declare(&name, spelling(&name));
                            }
                        }
                    }
                }
                for stmt in &items {
                    self.statement(cfg, stmt);
                }
                cfg.leave_scope(scope);
            }
            K::VarDecl | K::UsingDecl => {
                if let Some(group) = items.first() {
                    declare(cfg, group, None)
                }
            }
            K::ExprStmt | K::Decorator | K::ForTarget => {
                for e in &items {
                    expression(cfg, e);
                }
            }
            K::ReturnStmt | K::ThrowStmt => {
                let value = if let Some(v) = items.first() {
                    expression(cfg, v)
                } else {
                    null(cfg, n)
                };
                if kind(n) == K::ReturnStmt {
                    cfg.return_value(n, Some(value));
                } else {
                    if let Some(p) = &self.thrown {
                        cfg.assign(n, p.clone(), value.clone());
                    }
                    cfg.throw_value(n, Some(value));
                }
            }
            K::IfStmt if let [test, body, rest @ ..] = items.as_slice() => {
                cfg.if_else(
                    |c, y, f| condition(c, test, y, f),
                    |c| self.statement(c, body),
                    |c| {
                        if let Some(other) = rest.first() {
                            self.statement(c, other)
                        }
                    },
                );
            }
            K::SwitchStmt => self.switch(cfg, n, &items),
            K::WhileStmt | K::ForStmt | K::DoStmt => self.loop_stmt(cfg, n, &[]),
            K::LabeledStmt => {
                let mut labels = Vec::new();
                let mut body = n.clone();
                while kind(&body) == K::LabeledStmt {
                    let (Some(label), Some(stmt)) = (token(&body, 0), first(&body)) else {
                        return;
                    };
                    labels.push(label);
                    body = stmt;
                }
                if matches!(kind(&body), K::WhileStmt | K::ForStmt | K::DoStmt) {
                    self.loop_stmt(cfg, &body, &labels)
                } else {
                    let done = cfg.node(Some(n));
                    let mut inner = self.clone();
                    for name in labels {
                        inner
                            .labels
                            .insert(format!("break {name}"), cfg.target(done));
                    }
                    inner.statement(cfg, &body);
                    cfg.join(done);
                }
            }
            K::JumpStmt => {
                let word = token(n, 0).unwrap_or_default();
                let dest = if let Some(label) = token(n, 1) {
                    self.labels.get(&format!("{word} {label}")).copied()
                } else if word == "break" {
                    cfg.routes.on_break
                } else {
                    cfg.routes.on_continue
                };
                if let Some(target) = dest {
                    let site = cfg.node(Some(n));
                    cfg.jump(site);
                    cfg.transfer(site, target, Edge::Normal);
                }
            }
            K::TryStmt => self.try_stmt(cfg, n),
            K::WithStmt if let [value, body] = items.as_slice() => {
                expression(cfg, value);
                self.statement(cfg, body);
            }
            K::ExportDecl | K::DecoratedDecl => {
                for item in &items {
                    if ast::Expr::can_cast(kind(item)) {
                        expression(cfg, item);
                    } else {
                        self.statement(cfg, item);
                    }
                }
            }
            K::ClassDecl => expr::class_definition(cfg, n),
            K::FuncDecl => {
                expr::closure(cfg, n);
            }
            _ if matches!(tag(n), "NamespaceDecl" | "EnumDecl" | "EnumMember") => {
                for item in &items {
                    if ast::Expr::can_cast(kind(item)) {
                        expression(cfg, item);
                    } else {
                        self.statement(cfg, item);
                    }
                }
            }
            _ => {}
        }
    }

    fn try_stmt(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let scope = cfg.scope();
        if let Some(clause) = child(n, K::FinallyClause)
            && let Some(block) = child(&clause, K::Block)
        {
            let outer = self.clone();
            cfg.protect(Some(&clause), move |c| outer.statement(c, &block));
        }
        let catch = child(n, K::CatchClause);
        let mut inner = self.clone();
        if catch.is_some() {
            // Explicit throws may carry any JS value, including null. Implicit
            // exceptions from fallible operations normally carry an Error.
            let slot = cfg.temporary("exception".into());
            cfg.emit(n, Inst::new(Op::CaughtException, []).bind(slot.clone()));
            inner.thrown = Some(slot);
        }
        cfg.try_catch(
            |c| {
                if let Some(body) = child(n, K::Block) {
                    inner.statement(c, &body)
                }
            },
            catch,
            |_, _, _| {},
            |c, handler| {
                if let Some(pat) = first(&handler).filter(|p| kind(p) != K::Block)
                    && let Some(slot) = &inner.thrown
                {
                    expr::pattern(c, &pat, V::Local(slot.clone()), true);
                }
                if let Some(block) = child(&handler, K::Block) {
                    self.statement(c, &block)
                }
            },
        );
        cfg.leave_scope(scope);
    }

    fn switch(&self, cfg: &mut CfgBuilder<'_>, n: &Node, parts: &[Node]) {
        let Some((test, cases)) = parts.split_first() else {
            return;
        };
        let value = expression(cfg, test);
        cfg.emit(n, Inst::new(Op::Switch, [value.clone()]));
        let done = cfg.node(None);
        let routes = cfg.routes;
        cfg.routes.on_break = Some(cfg.target(done));
        let scope = cfg.scope();
        let starts: Vec<_> = cases.iter().map(|case| cfg.node(Some(case))).collect();
        // Dispatch tests are separate from section entries. Fallthrough skips
        // subsequent tests, even when default appears in the middle.
        let mut default = done;
        for (case, &start) in cases.iter().zip(&starts) {
            if let Some(key) = child(case, K::ExprList) {
                let next = cfg.node(None);
                expr::case_test(cfg, test, value.clone(), &key, start, next);
                cfg.resume(next);
            } else {
                default = start
            }
        }
        if let Some(from) = cfg.current.take() {
            cfg.branch(from, default, Branch::Default);
        }
        for (case, start) in cases.iter().zip(starts) {
            if let Some(from) = cfg.current.take() {
                cfg.branch(from, start, Branch::Fallthrough);
            }
            cfg.resume(start);
            for stmt in children(case).iter().filter(|s| kind(s) != K::ExprList) {
                self.statement(cfg, stmt);
            }
        }
        cfg.leave_scope(scope);
        cfg.join(done);
        cfg.routes = routes;
    }

    fn loop_stmt(&self, cfg: &mut CfgBuilder<'_>, n: &Node, labels: &[String]) {
        let scope = cfg.scope();
        let post = kind(n) == K::DoStmt;
        let mut items = children(n);
        let body = if post {
            items.first().cloned()
        } else {
            items.pop()
        };
        let Some(body) = body else { return };
        let initial = slot(n, 3).filter(|_| kind(n) == K::ForStmt);
        let clauses = child(n, K::ForClauses);
        let test = if kind(n) == K::ForStmt {
            clauses.as_ref().and_then(|c| slot(c, 1))
        } else {
            child(n, K::ExprList)
        };
        let update = clauses.as_ref().and_then(|c| slot(c, 3));
        let iterable = items
            .iter()
            .find(|c| kind(c) == K::ExprList && kind(n) == K::ForStmt);
        if let Some(source) = iterable {
            let value = expression(cfg, source);
            if has_token(n, "in") {
                // for-in over nullish values performs zero iterations.
                let skip = cfg.node(None);
                let enter = cfg.node(None);
                let present = cfg.value(n, Op::Unary(Unary::Present), [value.clone()]);
                cfg.branch_on(n, present, enter, skip);
                cfg.resume(enter);
                self.iterate(cfg, n, &body, labels, initial.as_ref(), value);
                cfg.join(skip);
            } else {
                self.iterate(cfg, n, &body, labels, initial.as_ref(), value);
            }
        } else {
            if let Some(init) = &initial {
                if kind(init) == K::ForTarget {
                    self.statement(cfg, init);
                } else {
                    declare(cfg, init, None);
                }
            }
            cfg.loop_body(
                n,
                post,
                |c, y, f| {
                    if let Some(test) = &test {
                        condition(c, test, y, f)
                    } else {
                        c.jump(y)
                    }
                },
                |c| self.loop_body(c, &body, labels),
                |c| {
                    if let Some(step) = &update {
                        expression(c, step);
                    }
                },
            );
        }
        cfg.leave_scope(scope);
    }

    fn loop_body(&self, cfg: &mut CfgBuilder<'_>, body: &Node, labels: &[String]) {
        let mut inner = self.clone();
        for name in labels {
            if let (Some(done), Some(next)) = (cfg.routes.on_break, cfg.routes.on_continue) {
                inner.labels.insert(format!("break {name}"), done);
                inner.labels.insert(format!("continue {name}"), next);
            }
        }
        inner.statement(cfg, body);
    }

    fn iterate(
        &self,
        cfg: &mut CfgBuilder<'_>,
        n: &Node,
        body: &Node,
        labels: &[String],
        initial: Option<&Node>,
        value: V,
    ) {
        let enumerate = has_token(n, "in");
        let asynchronous = has_token(n, "await");
        let iterator = fallible(
            cfg,
            n,
            Op::IterationStart {
                asynchronous,
                indexed: enumerate,
            },
            [value],
        );
        let active = cfg.temporary("iterator active".into());
        if !enumerate {
            let site = n.clone();
            let iter = iterator.clone();
            let open = active.clone();
            cfg.protect(Some(n), move |c| {
                c.if_else(
                    |c, y, f| c.branch_on(&site, V::Local(open.clone()), y, f),
                    |c| {
                        fallible(c, &site, Op::IterationEnd { asynchronous }, [iter.clone()]);
                    },
                    |_| {},
                )
            });
        }
        cfg.loop_body(
            n,
            false,
            |c, y, f| {
                if !enumerate {
                    c.emit(
                        n,
                        Inst::new(Op::Const(Constant::Bool(false)), []).bind(active.clone()),
                    );
                }
                let step = fallible(c, n, Op::IterationNext { asynchronous }, [iterator.clone()]);
                c.branch_on(n, step, y, f);
            },
            |c| {
                let scope = c.scope();
                let item = fallible(c, n, Op::IterationValue, [iterator.clone()]);
                if !enumerate {
                    c.emit(
                        n,
                        Inst::new(Op::Const(Constant::Bool(true)), []).bind(active.clone()),
                    );
                }
                if let Some(init) = initial {
                    if kind(init) == K::ForTarget {
                        if let Some(target) = first(init) {
                            expr::pattern(c, &target, item, false);
                        }
                    } else {
                        declare(c, init, Some(item));
                    }
                }
                self.loop_body(c, body, labels);
                c.leave_scope(scope);
            },
            |_| {},
        );
    }
}
