use super::*;

/// A successful resource initializer registers one saved value. Registration
/// inside try_catch lets exceptions from close reach the same catch clauses.
pub(super) fn resource(cfg: &mut CfgBuilder<'_>, site: &Node, name: String, value: V) {
    let target = cfg.temporary(name);
    if cfg
        .emit(
            site,
            Inst::new(Op::ScopeEnter, [value]).bind(target.clone()),
        )
        .is_none()
    {
        return;
    }
    let n = site.clone();
    cfg.protect(Some(site), move |c| {
        let saved = V::Local(target.clone());
        let present = c.value(&n, Op::Unary(Unary::Present), [saved.clone()]);
        c.if_else(
            |c, y, f| c.branch_on(&n, present, y, f),
            |c| {
                // Release on the attempt, including the exceptional exit of close.
                c.emit(
                    &n,
                    Inst::new(
                        Op::Cleanup {
                            asynchronous: false,
                        },
                        [saved.clone()],
                    ),
                );
                c.invoke(&n, Some(saved), "close".into(), vec![]);
            },
            |_| {},
        );
    });
}

impl Control {
    pub(super) fn try_stmt(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let scope = cfg.scope();
        if let Some(clause) = child(n, K::FinallyClause)
            && let Some(block) = child(&clause, K::Block)
        {
            let outer = self.clone();
            cfg.protect(Some(&clause), move |c| outer.statement(c, &block));
        }
        cfg.try_catch(
            |c| {
                if let Some(resources) = child(n, K::Resources) {
                    for init in children(&resources) {
                        if kind(&init) == K::LocalDecl {
                            declaration(c, &init, true)
                        } else if let Some(e) = first(&init) {
                            let value = expression(c, &e);
                            resource(c, &init, spelling(&e), value);
                        }
                    }
                }
                if let Some(body) = child(n, K::Block) {
                    self.statement(c, &body)
                }
            },
            children(n)
                .into_iter()
                .filter(|v| kind(v) == K::CatchClause),
            |c, handler, next| {
                let matched = c.node(Some(handler));
                c.branch_on(handler, V::Unknown, matched, next);
                c.resume(matched);
                if let Some(name) = token(handler, 5) {
                    let mut exception =
                        Inst::new(Op::CaughtException, []).bind(c.declare(handler, name));
                    exception.ty = child(handler, K::Type).map(|t| type_name(&t));
                    c.emit(handler, exception);
                }
            },
            |c, handler| {
                if let Some(body) = child(&handler, K::Block) {
                    self.statement(c, &body)
                }
            },
        );
        cfg.leave_scope(scope);
    }

    pub(super) fn synchronized(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let Some(target) = first(n) else { return };
        let gate = expression(cfg, &target);
        let scope = cfg.scope();
        if cfg
            .fallible(n, Inst::new(Op::MonitorEnter, [gate.clone()]))
            .is_some()
        {
            let site = n.clone();
            cfg.protect(Some(n), move |c| {
                c.emit(&site, Inst::new(Op::MonitorExit, [gate.clone()]));
            });
            if let Some(block) = child(n, K::Block) {
                self.statement(cfg, &block)
            }
        }
        cfg.leave_scope(scope);
    }
}
