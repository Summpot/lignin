use super::*;
use lignin_sem::CfgNodeRole;

impl Lower {
    pub(crate) fn statement(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        if cfg.current.is_none() && kind(n) != K::Block {
            cfg.omit(n);
            return;
        }
        let scope = cfg.scope();
        match kind(n) {
            K::Block => {
                let items = children(n);
                cfg.labeled_block(
                    &items,
                    |s| (kind(s) == K::LabelStmt).then(|| (s, token(s, 0).unwrap_or_default())),
                    |c, s| self.statement(c, s),
                );
            }
            K::AttributedStmt | K::AttributedDecl | K::ExtendedDecl => {
                if let Some(s) = children(n).last() {
                    self.statement(cfg, s);
                }
            }
            K::VarDecl => {
                self.declaration(cfg, n);
            }
            K::ExprStmt => {
                self.eval(cfg, slot(n, 0));
            }
            K::IfStmt => {
                let parts = children(n);
                if let [test, yes, rest @ ..] = parts.as_slice() {
                    cfg.if_else(
                        |c, y, no| self.condition(c, test, y, no),
                        |c| self.scoped(c, yes),
                        |c| {
                            if let Some(other) = rest.last() {
                                self.scoped(c, other)
                            }
                        },
                    );
                }
                cfg.leave_scope(scope);
            }
            K::ForStmt | K::WhileStmt | K::DoStmt => {
                self.loop_stmt(cfg, n);
                cfg.leave_scope(scope);
            }
            K::SwitchStmt => {
                self.switch(cfg, n);
                cfg.leave_scope(scope);
            }
            K::JumpStmt => {
                let words = tokens(n);
                let target = match words.first().map(String::as_str) {
                    Some("break") => cfg.routes.on_break,
                    Some("continue") => cfg.routes.on_continue,
                    Some("goto") => words.get(1).and_then(|name| cfg.label(name)),
                    _ => None,
                };
                let jump = cfg.node(Some(n));
                cfg.jump(jump);
                if let Some(target) = target {
                    cfg.transfer(jump, target, Edge::Normal);
                }
            }
            K::ReturnStmt => {
                let result = slot(n, 1).map(|v| {
                    self.expected(cfg, &v, self.inputs.get("").is_some_and(|ty| pointer(ty)))
                });
                cfg.return_value(n, result);
            }
            _ => Language::statement(self, cfg, n),
        }
    }

    pub(crate) fn scoped(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let scope = cfg.scope();
        self.statement(cfg, n);
        cfg.leave_scope(scope);
    }

    fn loop_stmt(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let mut update = None;
        let (body, test) = match kind(n) {
            K::ForStmt => {
                if let Some(init) = slot(n, 2) {
                    self.statement(cfg, &init);
                }
                let Some(body) = children(n).pop() else {
                    return;
                };
                if Language::range_loop(self, cfg, n, &body) {
                    return;
                }
                update = slot(n, 5);
                (Some(body), slot(n, 3))
            }
            K::DoStmt => (slot(n, 1), slot(n, 4)),
            _ => (slot(n, 4), slot(n, 2)),
        };
        let Some(body) = body else { return };
        let iteration = cfg.scope();
        cfg.loop_body(
            n,
            kind(n) == K::DoStmt,
            |c, y, no| match &test {
                Some(test) if Language::CPP && kind(n) == K::WhileStmt => {
                    // A condition declaration belongs to one iteration.
                    // The false edge leaves it without entering the body.
                    let exit = c.target(no);
                    let failed = c.node(None);
                    self.condition(c, test, y, failed);
                    c.resume(failed);
                    if let Some(from) = c.current.take() {
                        c.transfer(from, exit, Edge::Normal);
                    }
                }
                Some(test) => self.condition(c, test, y, no),
                None => c.jump(y),
            },
            |c| {
                self.statement(c, &body);
                c.leave_scope(iteration);
            },
            |c| {
                self.eval(c, update);
            },
        );
    }

    fn switch(&self, cfg: &mut CfgBuilder<'_>, n: &Node) {
        let parts = children(n);
        let [cond, block] = parts.as_slice() else {
            return;
        };
        let selector = self.expr(cfg, cond);
        if cfg
            .emit(n, Inst::new(Op::Switch, [selector.clone()]))
            .is_none()
        {
            return;
        }
        let after = cfg.structural_node(n, CfgNodeRole::SwitchJoin);
        let previous = cfg.routes.on_break.replace(cfg.target(after));
        let scope = cfg.scope();
        let items = children(block);
        let mut labels = Vec::new();
        let mut default = after;
        for (i, label) in items
            .iter()
            .enumerate()
            .filter(|(_, l)| kind(l) == K::CaseClause)
        {
            let entry = cfg.node(Some(label));
            labels.push((i, entry));
            if let Some(value) = children(label).first() {
                let v = self.expr(cfg, value);
                let same = cfg.value(label, Op::Binary(Binary::Eq), [selector.clone(), v]);
                let next = cfg.node(None);
                cfg.branch_on(label, same, entry, next);
                cfg.resume(next);
            } else {
                default = entry;
            }
        }
        if let Some(last) = cfg.current.take() {
            cfg.branch(last, default, Branch::Default);
        }
        // Case labels are statements, not lexical scopes. After dispatch,
        // ordinary execution continues into the next label unless terminated.
        let mut labels = labels.into_iter().peekable();
        for (i, item) in items.iter().enumerate() {
            if let Some((_, entry)) = labels.next_if(|(pos, _)| *pos == i) {
                if let Some(from) = cfg.current.take() {
                    cfg.branch(from, entry, Branch::Fallthrough);
                }
                cfg.resume(entry);
            } else {
                self.statement(cfg, item);
            }
        }
        cfg.leave_scope(scope);
        cfg.routes.on_break = previous;
        cfg.join(after);
    }

    pub(crate) fn declaration(&self, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
        let mut result = V::Unknown;
        for (item, var, mut ty) in declarators(n) {
            if let Some(resolved) = self.expected_type(cfg, &var) {
                ty = resolved.to_owned();
            }
            let name = spelling(&var);
            let init = children(&item)
                .into_iter()
                .skip(1)
                .find(|v| kind(v) != K::AsmExpr);
            if ty == "auto"
                && let Some(v) = &init
            {
                let inferred = self.ty(cfg, v);
                if !inferred.is_empty() {
                    ty = inferred;
                }
            }
            let alias = ty.ends_with('&')
                && (pointer(&ty) || scalar(&ty))
                && init.as_ref().is_some_and(|v| kind(v) == K::NameExpr);
            let place = if alias || pointer(&ty) {
                cfg.declare_reference(&var, name)
            } else {
                cfg.declare(&var, name)
            };
            self.types.borrow_mut().insert(place.clone(), ty.clone());
            let value = if alias {
                self.address(cfg, &item, init.as_ref().unwrap())
            } else if ty.ends_with("[]") {
                self.aggregate(cfg, &item, &ty, init.as_ref())
            } else {
                Language::initialize(self, cfg, &item, &ty, init.as_ref())
            };
            result = typed(
                cfg,
                &item,
                Inst::new(Op::Copy, [value]).bind(place.clone()),
                &ty,
            );
            Language::protect(cfg, &item, place, &ty);
        }
        result
    }

    pub(crate) fn aggregate(
        &self,
        cfg: &mut CfgBuilder<'_>,
        site: &Node,
        ty: &str,
        init: Option<&Node>,
    ) -> V {
        // Automatic arrays and C aggregates require storage, but cannot
        // throw during allocation or invoke a user constructor.
        let object = cfg.value(
            site,
            Op::Alloc {
                ty: ty.into(),
                arguments: vec![],
            },
            [],
        );
        if let Some(list) = init {
            for (i, item) in children(list)
                .into_iter()
                .filter(|n| kind(n) == K::InitItem)
                .enumerate()
            {
                let Some(value) = children(&item).pop() else {
                    continue;
                };
                let key = child(&item, K::Designator);
                let addr = if ty.ends_with("[]") {
                    let index = match key.and_then(|k| child(&k, K::LiteralExpr)) {
                        Some(idx) => self.expr(cfg, &idx),
                        None => cfg.value(&item, Op::Const(Constant::Int(i as i64)), []),
                    };
                    cfg.value(&item, Op::IndexAddr, [object.clone(), index])
                } else {
                    let field = cfg
                        .local(&item)
                        .and_then(|i| self.initializers.get(&i))
                        .cloned()
                        .or_else(|| key.and_then(|k| token(&k, 1)))
                        .unwrap_or_else(|| i.to_string());
                    cfg.value(&item, Op::FieldAddr(field), [object.clone()])
                };
                let expected = self.expected_type(cfg, &item).or_else(|| pointee(ty));
                let v = self.expected(cfg, &value, expected.is_some_and(pointer));
                cfg.value(&item, Op::Store, [addr, v]);
            }
        }
        object
    }
}
