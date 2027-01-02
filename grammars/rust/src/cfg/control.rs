use super::*;

impl Lower<'_, '_> {
    pub(super) fn block(&mut self, n: &Node) -> V {
        let scope = self.cfg.scope();
        let stmts = children(n);
        for s in &stmts {
            if kind(s) == K::FunctionItem
                && let Some(name) = token(s, 7)
            {
                self.cfg.declare(s, name);
            }
        }
        let mut tail = None;
        for (i, s) in stmts.iter().enumerate() {
            if self.cfg.current.is_none() {
                self.cfg.omit(s);
                continue;
            }
            match kind(s) {
                K::LetStmt => self.let_stmt(s),
                K::ExprStmt | K::BlockStmt | K::MacroStmt => {
                    if let Some(e) = slot(s, 0) {
                        if i + 1 == stmts.len() && token(s, 1).as_deref() != Some(";") {
                            tail = Some(self.moved(&e));
                        } else {
                            self.expr(&e);
                        }
                    }
                }
                K::MacroItem => {
                    self.expr(s);
                }
                _ => {}
            }
        }
        let value = tail.unwrap_or_else(|| self.unit(n));
        self.cfg.leave_scope(scope);
        value
    }

    fn let_stmt(&mut self, n: &Node) {
        let Some(pattern) = slot(n, 1) else { return };
        let init = slot(n, 3);
        let expr = init.as_ref().and_then(|i| slot(i, 1));
        let ty = child(n, K::Type).map(|t| spelling(&t));
        let value = expr.as_ref().map_or(V::Uninitialized, |e| self.moved(e));
        if let Some(alt) = init.and_then(|i| slot(&i, 2)).and_then(|a| slot(&a, 1)) {
            let yes = self.cfg.node(None);
            let no = self.cfg.node(None);
            self.test_pattern(&pattern, value.clone(), yes, no);
            self.cfg.resume(no);
            self.block(&alt);
            self.cfg.resume(yes);
        }
        let reference = expr.as_ref().is_some_and(|e| kind(e) == K::BorrowExpr)
            || ty.as_ref().is_some_and(|s| s.starts_with('&'));
        let owned = expr.as_ref().is_some_and(|e| match kind(e) {
            K::StructExpr | K::TryExpr => true,
            K::CallExpr => slot(e, 0).is_some_and(|f| {
                !matches!(path(&f).rsplit("::").next(), Some("Some" | "Ok" | "Err"))
            }),
            K::NameExpr => self.drops.contains_key(&self.cfg.place(spelling(e))),
            _ => false,
        });
        // An inferred closure has a unique concrete type. A function pointer
        // with an explicit type can instead be reassigned to a different body.
        let closure = if ty.is_none() && expr.as_ref().is_some_and(|e| kind(e) == K::ClosureExpr) {
            child(&pattern, K::PatternTerm)
                .and_then(|p| child(&p, K::BindingPattern))
                .and_then(|b| binding_name(&b))
                .map(|name| (name, value.clone()))
        } else {
            None
        };
        self.bind(&pattern, value, ty, reference, owned);
        if let Some((name, v)) = closure {
            self.closures.insert(self.cfg.place(name), v);
        }
    }

    fn test_pattern(&mut self, p: &Node, v: V, yes: Id, no: Id) {
        let parts = children(p);
        if kind(p) == K::Pattern && parts.len() > 1 {
            for part in &parts[..parts.len() - 1] {
                let next = self.cfg.node(None);
                self.test_pattern(part, v.clone(), yes, next);
                self.cfg.resume(next);
            }
            self.test_pattern(parts.last().unwrap(), v, yes, no);
            return;
        }
        let test = match kind(p) {
            K::Pattern | K::PatternTerm | K::RefPattern if !parts.is_empty() => {
                let pattern = if kind(p) == K::PatternTerm {
                    parts.last().unwrap()
                } else {
                    &parts[0]
                };
                return self.test_pattern(pattern, v, yes, no);
            }
            K::BindingPattern | K::PathPattern => {
                let name = slot(p, 0).map_or_else(|| spelling(p), |x| spelling(&x));
                match name.rsplit("::").next().unwrap_or_default() {
                    "Some" | "Ok" => {
                        let test = self.cfg.value(p, Op::Unary(Unary::Present), [v.clone()]);
                        if let Some(inner) = slot(p, 1).and_then(|args| child(&args, K::Pattern)) {
                            let present = self.cfg.node(None);
                            self.cfg.branch_on(p, test, present, no);
                            self.cfg.resume(present);
                            let payload = self.cfg.value(&inner, Op::TupleElement("0".into()), [v]);
                            return self.test_pattern(&inner, payload, yes, no);
                        }
                        test
                    }
                    "None" | "Err" => self.cfg.value(p, Op::Unary(Unary::IsNull), [v]),
                    s if kind(p) == K::BindingPattern && !s.starts_with(char::is_uppercase) => {
                        self.cfg.jump(yes);
                        return;
                    }
                    _ => self.cfg.value(p, Op::Unknown, [v]),
                }
            }
            K::LiteralPattern => {
                let lit = self.eval(slot(p, 1));
                self.cfg.value(p, Op::Binary(Binary::Eq), [v, lit])
            }
            _ => self.cfg.value(p, Op::Unknown, [v]),
        };
        self.cfg.branch_on(p, test, yes, no);
    }

    fn bind(&mut self, p: &Node, v: V, ty: Option<String>, reference: bool, owned: bool) {
        match kind(p) {
            K::Pattern | K::RefPattern => {
                if let Some(inner) = children(p).first() {
                    self.bind(inner, v, ty, reference, owned)
                }
            }
            K::PatternTerm => {
                for part in children(p) {
                    self.bind(&part, v.clone(), ty.clone(), reference, owned)
                }
            }
            K::BindingPattern | K::PatternField => {
                let Some(name) = binding_name(p) else { return };
                let place = if reference {
                    self.cfg.declare_reference(p, name)
                } else {
                    self.cfg.declare(p, name)
                };
                let mut inst = Inst::new(Op::Copy, [v]).bind(place.clone());
                inst.ty = ty;
                self.cfg.emit(p, inst);
                if owned && !reference {
                    self.protect(p, place)
                }
            }
            K::PathPattern => {
                if let Some(args) = slot(p, 1) {
                    self.bind(&args, v, None, false, false)
                }
            }
            K::TuplePattern | K::SlicePattern | K::StructPattern => {
                for (i, part) in children(p).iter().enumerate() {
                    let field = if kind(part) == K::PatternField {
                        let Some(name) = field_name(part) else {
                            continue;
                        };
                        name
                    } else {
                        i.to_string()
                    };
                    let element = if kind(p) == K::SlicePattern {
                        let index = self.cfg.value(part, Op::Const(Constant::Int(i as i64)), []);
                        let addr = self.cfg.value(part, Op::IndexAddr, [v.clone(), index]);
                        self.fallible(part, Op::Load, [addr])
                    } else {
                        self.cfg.value(part, Op::TupleElement(field), [v.clone()])
                    };
                    let nested = child(part, K::Pattern);
                    self.bind(nested.as_ref().unwrap_or(part), element, None, false, false);
                }
            }
            _ => {}
        }
    }

    fn condition(&mut self, n: &Node, yes: Id, no: Id) {
        match kind(n) {
            K::AndExpr | K::OrExpr if let (Some(a), Some(b)) = (slot(n, 0), slot(n, 2)) => {
                let next = self.cfg.node(None);
                if kind(n) == K::AndExpr {
                    self.condition(&a, next, no)
                } else {
                    self.condition(&a, yes, next)
                }
                self.cfg.resume(next);
                self.condition(&b, yes, no);
            }
            K::UnaryExpr
                if token(n, 0).as_deref() == Some("!")
                    && let Some(inner) = slot(n, 1) =>
            {
                self.condition(&inner, no, yes)
            }
            K::LetExpr if let Some(pattern) = slot(n, 1) => {
                let value = self.eval(slot(n, 3));
                let matched = self.cfg.node(None);
                self.test_pattern(&pattern, value.clone(), matched, no);
                self.cfg.resume(matched);
                self.bind(&pattern, value, None, false, false);
                self.cfg.jump(yes);
            }
            _ => {
                let value = self.expr(n);
                self.cfg.branch_on(n, value, yes, no);
            }
        }
    }

    pub(super) fn choose(&mut self, n: &Node) -> V {
        let scope = self.cfg.scope();
        let yes = self.cfg.node(None);
        let no = self.cfg.node(None);
        let done = self.cfg.node(None);
        let result = self.cfg.temporary("if".into());
        let is_if = kind(n) == K::IfExpr;
        let test = if is_if { slot(n, 1) } else { Some(n.clone()) };
        if let Some(test) = test {
            self.condition(&test, yes, no)
        }
        self.cfg.resume(yes);
        let v = if is_if {
            self.eval(slot(n, 2))
        } else {
            self.cfg.value(n, Op::Const(Constant::Bool(true)), [])
        };
        self.cfg.assign(n, result.clone(), v);
        self.cfg.leave_scope(scope);
        self.cfg.jump(done);
        self.cfg.resume(no);
        let v = if !is_if {
            self.cfg.value(n, Op::Const(Constant::Bool(false)), [])
        } else if let Some(alt) = slot(n, 3).and_then(|a| slot(&a, 1)) {
            self.expr(&alt)
        } else {
            self.unit(n)
        };
        self.cfg.assign(n, result.clone(), v);
        self.cfg.join(done);
        self.cfg.value(n, Op::Copy, [V::Local(result)])
    }

    pub(super) fn match_expr(&mut self, n: &Node) -> V {
        let value = self.eval(slot(n, 1));
        let done = self.cfg.structural_node(n, CfgNodeRole::SwitchJoin);
        let result = self.cfg.temporary("match".into());
        for arm in children(n).iter().filter(|a| kind(a) == K::MatchArm) {
            let Some(pat) = slot(arm, 1) else { continue };
            let scope = self.cfg.scope();
            let matched = self.cfg.node(Some(arm));
            let next = self.cfg.node(None);
            self.test_pattern(&pat, value.clone(), matched, next);
            self.cfg.resume(matched);
            self.bind(&pat, value.clone(), None, false, false);
            if let Some(guard) = slot(arm, 2).and_then(|g| slot(&g, 1)) {
                let body = self.cfg.node(None);
                self.condition(&guard, body, next);
                self.cfg.resume(body);
            }
            let v = slot(arm, 4).map_or(V::Unknown, |e| self.moved(&e));
            self.cfg.assign(arm, result.clone(), v);
            self.cfg.leave_scope(scope);
            self.cfg.jump(done);
            self.cfg.resume(next);
        }
        // Rust requires exhaustive matches. An unmatched edge cannot fall through.
        self.cfg.resume(done);
        self.cfg.value(n, Op::Copy, [V::Local(result)])
    }

    pub(super) fn try_expr(&mut self, n: &Node) -> V {
        let value = self.eval(slot(n, 0));
        let present = self
            .cfg
            .value(n, Op::Unary(Unary::Present), [value.clone()]);
        let yes = self.cfg.node(None);
        let no = self.cfg.node(None);
        self.cfg.branch_on(n, present, yes, no);
        self.cfg.resume(no);
        self.cfg.return_value(n, Some(value.clone()));
        self.cfg.resume(yes);
        self.payload(n, value, "?")
    }

    pub(super) fn looping(&mut self, n: &Node, label: Option<String>) -> V {
        let scope = self.cfg.scope();
        let exit = self.cfg.structural_node(n, CfgNodeRole::LoopExit);
        let result = self.cfg.temporary("break".into());
        let target = self.cfg.target(exit);
        if kind(n) == K::Block {
            self.jumps.push(Jump {
                exit: target,
                label,
                advance: None,
                result: result.clone(),
            });
            let value = self.block(n);
            self.cfg.assign(n, result.clone(), value);
            self.cfg.join(exit);
        } else {
            let iterator = if kind(n) == K::ForExpr {
                let iter = self.eval(slot(n, 3));
                let it = self.fallible(
                    n,
                    Op::IterationStart {
                        asynchronous: false,
                        indexed: false,
                    },
                    [iter],
                );
                let saved = it.clone();
                let site = n.clone();
                self.cfg.protect(Some(n), move |cfg| {
                    cfg.value(
                        &site,
                        Op::IterationEnd {
                            asynchronous: false,
                        },
                        [saved.clone()],
                    );
                });
                Some(it)
            } else {
                None
            };
            let header = self.cfg.structural_node(n, CfgNodeRole::LoopHeader);
            let body = self.cfg.structural_node(n, CfgNodeRole::LoopBody);
            let advance = self.cfg.structural_node(n, CfgNodeRole::LoopUpdate);
            self.jumps.push(Jump {
                label,
                exit: target,
                advance: Some(self.cfg.target(advance)),
                result: result.clone(),
            });
            self.cfg.join(header);
            if let Some(it) = iterator {
                let more = self.fallible(
                    n,
                    Op::IterationNext {
                        asynchronous: false,
                    },
                    [it.clone()],
                );
                let end = self.cfg.node(None);
                self.cfg.branch_on(n, more, body, end);
                self.cfg.transfer(end, target, CfgEdgeKind::Normal);
                self.cfg.resume(body);
                let value = self.cfg.value(n, Op::IterationValue, [it]);
                if let Some(pattern) = slot(n, 1) {
                    self.bind(&pattern, value, None, false, false)
                }
            } else {
                if kind(n) == K::WhileExpr
                    && let Some(cond) = slot(n, 1)
                {
                    self.condition(&cond, body, exit)
                } else {
                    self.cfg.jump(body)
                }
                self.cfg.resume(body);
            }
            if let Some(block) = children(n).into_iter().rev().find(|c| kind(c) == K::Block) {
                self.block(&block);
            }
            self.cfg.join(advance);
            if let Some(back) = self.cfg.current.take() {
                self.cfg.branch(back, header, CfgBranchKind::LoopBack)
            }
            self.cfg.leave_scope(scope);
            self.cfg.resume(exit);
        }
        self.jumps.pop();
        if matches!(kind(n), K::LoopExpr | K::Block) {
            self.cfg.value(n, Op::Copy, [V::Local(result)])
        } else {
            self.unit(n)
        }
    }

    pub(super) fn jump(&mut self, n: &Node) -> V {
        let label = token(n, 1);
        let Some(j) = self.jumps.iter().rev().find(|j| {
            if label.is_some() {
                j.label == label
            } else {
                j.advance.is_some()
            }
        }) else {
            return V::Unknown;
        };
        let dest = if kind(n) == K::ContinueExpr {
            j.advance
        } else {
            Some(j.exit)
        };
        let place = j.result.clone();
        if kind(n) == K::BreakExpr {
            let value = if let Some(e) = slot(n, 2) {
                self.moved(&e)
            } else {
                self.unit(n)
            };
            self.cfg.assign(n, place, value);
        } else {
            self.unit(n);
        }
        if let (Some(from), Some(to)) = (self.cfg.current.take(), dest) {
            self.cfg.transfer(from, to, CfgEdgeKind::Normal)
        }
        V::Unknown
    }
}

pub(super) fn field_name(p: &Node) -> Option<String> {
    tokens(p)
        .into_iter()
        .find(|t| !matches!(t.as_str(), "ref" | "mut" | ".."))
}

pub(super) fn binding_name(p: &Node) -> Option<String> {
    let name = if kind(p) == K::PatternField {
        field_name(p)?
    } else {
        token(p, 0)?
    };
    (!matches!(name.as_str(), "_" | "None")).then_some(name)
}
