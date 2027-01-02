use super::*;

/// Labels and yield targets are lexical. A finally block retains its own
/// destinations even when entered by a transfer from an inner loop.
#[derive(Clone, Default)]
pub(super) struct Control {
    labels: BTreeMap<String, CfgTarget>,
    yield_to: Option<(CfgTarget, CfgPlace)>,
}

fn jump(cfg: &mut CfgBuilder<'_>, n: &Node, target: CfgTarget) {
    let from = cfg.node(Some(n));
    cfg.jump(from);
    cfg.transfer(from, target, Edge::Normal);
}

impl Control {
    pub(super) fn statement(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        if cfg.current.is_none() {
            cfg.omit(n);
            return;
        }
        match kind(n) {
            K::Block => {
                let scope = cfg.scope();
                for stmt in children(n) {
                    self.statement(cfg, &stmt)
                }
                cfg.leave_scope(scope);
            }
            K::Declaration if let Some(decl) = child(n, K::TypedDecl) => {
                declaration(cfg, &decl, false)
            }
            K::LocalDecl => declaration(cfg, n, false),
            K::ExprStmt | K::ExprList => {
                for e in children(n) {
                    expression(cfg, &e);
                }
            }
            K::ReturnStmt | K::ThrowStmt | K::YieldStmt => {
                let v = first(n).map(|v| expression(cfg, &v));
                match kind(n) {
                    K::ReturnStmt => cfg.return_value(n, v),
                    K::ThrowStmt => cfg.throw_value(n, v),
                    _ => {
                        if let Some((dest, slot)) = &self.yield_to {
                            cfg.assign(n, slot.clone(), v.unwrap_or(V::Unknown));
                            jump(cfg, n, *dest);
                        }
                    }
                }
            }
            K::IfStmt if let Some(test) = n.child_at_slot(2, text) => {
                cfg.if_else(
                    |c, y, f| condition(c, &test, y, f),
                    |c| {
                        if let Some(body) = n.child_at_slot(4, text) {
                            self.statement(c, &body)
                        }
                    },
                    |c| {
                        if let Some(other) = n
                            .child_at_slot(5, text)
                            .and_then(|g| g.child_at_slot(1, text))
                        {
                            self.statement(c, &other)
                        }
                    },
                );
            }
            K::AssertStmt if let Some(test) = first(n) => {
                // Assertions can be disabled at run time.
                cfg.if_else(
                    |c, y, f| c.branch_on(n, V::Unknown, y, f),
                    |c| {
                        c.if_else(
                            |c, y, f| condition(c, &test, y, f),
                            |_| {},
                            |c| {
                                if let Some(message) = children(n).get(1) {
                                    expression(c, message);
                                }
                                c.throw_value(n, None);
                            },
                        );
                    },
                    |_| {},
                );
            }
            K::WhileStmt | K::DoStmt | K::ForStmt => self.loop_stmt(cfg, n, None),
            K::LabeledStmt
                if let Some(label) = token(n, 0)
                    && let Some(body) = first(n) =>
            {
                if matches!(kind(&body), K::WhileStmt | K::DoStmt | K::ForStmt) {
                    self.loop_stmt(cfg, &body, Some(label));
                } else {
                    let done = cfg.node(Some(n));
                    let mut inner = self.clone();
                    inner
                        .labels
                        .insert(format!("break {label}"), cfg.target(done));
                    inner.statement(cfg, &body);
                    cfg.join(done);
                }
            }
            K::JumpStmt => {
                let word = token(n, 0).unwrap_or_default();
                let target = if let Some(label) = token(n, 1) {
                    self.labels.get(&format!("{word} {label}")).copied()
                } else if word == "break" {
                    cfg.routes.on_break
                } else {
                    cfg.routes.on_continue
                };
                if let Some(dest) = target {
                    jump(cfg, n, dest)
                }
            }
            K::SwitchExpr => {
                self.switch(cfg, n, false);
            }
            K::SynchronizedStmt => self.synchronized(cfg, n),
            K::TryStmt => self.try_stmt(cfg, n),
            _ => {}
        }
    }

    fn loop_body(&self, cfg: &mut CfgBuilder<'_>, label: Option<String>, body: &Node) {
        if let Some(name) = label
            && let (Some(done), Some(next)) = (cfg.routes.on_break, cfg.routes.on_continue)
        {
            let mut inner = self.clone();
            inner.labels.insert(format!("break {name}"), done);
            inner.labels.insert(format!("continue {name}"), next);
            inner.statement(cfg, body);
        } else {
            self.statement(cfg, body)
        }
    }

    fn loop_stmt(&self, cfg: &mut CfgBuilder<'_>, n: &Node, label: Option<String>) {
        let scope = cfg.scope();
        let post = kind(n) == K::DoStmt;
        let (body, test, update) = if kind(n) == K::ForStmt {
            let init = n.child_at_slot(2, text);
            if token(n, 3).as_deref() == Some(":") {
                if let (Some(init), Some(source), Some(body)) =
                    (init, n.child_at_slot(4, text), n.child_at_slot(6, text))
                {
                    self.foreach(cfg, n, label, &init, &source, &body);
                }
                cfg.leave_scope(scope);
                return;
            }
            if let Some(init) = init {
                self.statement(cfg, &init)
            }
            (
                n.child_at_slot(8, text),
                n.child_at_slot(4, text),
                n.child_at_slot(6, text),
            )
        } else {
            (
                n.child_at_slot(if post { 1 } else { 4 }, text),
                n.child_at_slot(if post { 4 } else { 2 }, text),
                None,
            )
        };
        cfg.loop_body(
            n,
            post,
            |c, y, f| {
                if let Some(test) = test {
                    condition(c, &test, y, f)
                } else {
                    c.jump(y)
                }
            },
            |c| {
                if let Some(body) = body {
                    self.loop_body(c, label, &body)
                }
            },
            |c| {
                if let Some(update) = update {
                    self.statement(c, &update)
                }
            },
        );
        cfg.leave_scope(scope);
    }

    fn foreach(
        &self,
        cfg: &mut CfgBuilder<'_>,
        n: &Node,
        label: Option<String>,
        init: &Node,
        source: &Node,
        body: &Node,
    ) {
        let source = expression(cfg, source);
        let indexed = cfg
            .local(n)
            .is_some_and(|id| cfg.context.operations.indexed_iterations.contains(&id));
        let Some(start) = cfg.fallible(
            n,
            Inst::new(
                Op::IterationStart {
                    asynchronous: false,
                    indexed,
                },
                [source],
            ),
        ) else {
            return;
        };
        // Java Iterator has no implicit close on exit.
        cfg.loop_body(
            n,
            false,
            |c, y, f| {
                let next = Inst::new(
                    Op::IterationNext {
                        asynchronous: false,
                    },
                    [V::Result(start)],
                );
                let more = if indexed {
                    c.emit(n, next)
                } else {
                    c.fallible(n, next)
                };
                c.branch_on(n, more.map_or(V::Unknown, V::Result), y, f);
            },
            |c| {
                if let Some((site, name, ty)) = variables(init).into_iter().next() {
                    let mut item = Inst::new(Op::IterationValue, [V::Result(start)])
                        .bind(c.declare(&site, name));
                    item.ty = if ty == "var" {
                        c.local(&site)
                            .and_then(|id| c.context.operations.elements.get(&id))
                            .map(|t| t.name.clone())
                    } else {
                        Some(ty)
                    };
                    if indexed {
                        c.emit(&site, item);
                    } else {
                        c.fallible(&site, item);
                    }
                }
                self.loop_body(c, label, body);
            },
            |_| {},
        );
    }

    pub(super) fn switch(&self, cfg: &mut CfgBuilder<'_>, n: &Node, result: bool) -> V {
        let Some(cond) = first(n) else {
            return V::Unknown;
        };
        let selector = expression(cfg, &cond);
        let arms: Vec<_> = children(n)
            .into_iter()
            .filter(|a| kind(a) == K::SwitchArm)
            .map(|a| (cfg.node(Some(&a)), a))
            .collect();
        // A default label alone cannot match null. Only an explicit null
        // case prevents the implicit NullPointerException before dispatch.
        if !arms.iter().any(|(_, a)| {
            children(a)
                .iter()
                .any(|v| kind(v) == K::CaseExpr && spelling(v) == "null")
        }) {
            let present = cfg.value(&cond, Op::Unary(Unary::Present), [selector.clone()]);
            cfg.if_else(
                |c, y, f| c.branch_on(&cond, present, y, f),
                |_| {},
                |c| c.throw_value(&cond, None),
            );
        }
        let Some(dispatch) = cfg.emit(n, Inst::new(Op::Switch, [selector.clone()])) else {
            return V::Unknown;
        };
        let scope = cfg.scope();
        let done = cfg.structural_node(n, lignin_sem::CfgNodeRole::SwitchJoin);
        let old = cfg.routes.on_break.replace(cfg.target(done));
        let mut inner = self.clone();
        let slot = cfg.temporary(String::new());
        if result {
            inner.yield_to = Some((cfg.target(done), slot.clone()));
        }
        let mut default = None;
        let mut test = Some(dispatch);
        let mut fallthrough = None;
        for (entry, arm) in &arms {
            let is_default = token(arm, 0).as_deref() == Some("default");
            let delimiter = if is_default { 2 } else { 4 };
            let arrow = token(arm, delimiter).as_deref() == Some("->");
            let arm_scope = cfg.scope();
            let parts = children(arm);
            let guard = arm
                .child_at_slot(delimiter - 1, text)
                .and_then(|g| first(&g));
            let matched = if guard.is_some() {
                cfg.node(None)
            } else {
                *entry
            };
            cfg.current = test;
            if is_default
                || arm
                    .child_at_slot(2, text)
                    .is_some_and(|labels| spelling(&labels).ends_with(",default"))
            {
                default = Some(*entry);
            }
            for case in parts
                .iter()
                .filter(|v| matches!(kind(v), K::CaseExpr | K::Pattern))
            {
                let next = cfg.node(None);
                if kind(case) == K::Pattern {
                    expr::pattern(cfg, case, selector.clone(), matched, next);
                } else {
                    let rhs = expression(cfg, case);
                    let eq = cfg.value(case, Op::Binary(Binary::Eq), [selector.clone(), rhs]);
                    cfg.branch_on(case, eq, matched, next);
                }
                cfg.resume(next);
            }
            if let Some(guard) = guard {
                let next = cfg.node(None);
                cfg.jump(next);
                cfg.resume(matched);
                condition(cfg, &guard, *entry, next);
                cfg.resume(next);
            }
            test = cfg.current.take();
            if let Some(prev) = fallthrough.take() {
                cfg.branch(prev, *entry, lignin_sem::CfgBranchKind::Fallthrough)
            }
            // Default dispatch is connected after all other labels are tested.
            cfg.current = Some(*entry);
            if let Some(group) = arm.child_at_slot(delimiter + 1, text) {
                for stmt in if arrow { vec![group] } else { children(&group) } {
                    if result
                        && arrow
                        && kind(&stmt) == K::ExprStmt
                        && let Some(e) = first(&stmt)
                    {
                        let value = expression(cfg, &e);
                        cfg.assign(&stmt, slot.clone(), value);
                    } else {
                        inner.statement(cfg, &stmt)
                    }
                }
            }
            if arrow {
                cfg.leave_scope(arm_scope);
                cfg.jump(done)
            } else {
                fallthrough = cfg.current.take()
            }
        }
        cfg.current = fallthrough;
        cfg.jump(done);
        if let Some(from) = test {
            if let Some(default) = default {
                cfg.branch(from, default, lignin_sem::CfgBranchKind::Default)
            } else if result {
                cfg.transfer(from, cfg.routes.thrown, Edge::Exceptional)
            } else {
                cfg.branch(from, done, lignin_sem::CfgBranchKind::Default)
            }
        }
        cfg.routes.on_break = old;
        cfg.resume(done);
        cfg.leave_scope(scope);
        if result {
            cfg.value(n, Op::Copy, [V::Local(slot)])
        } else {
            V::Unknown
        }
    }
}
