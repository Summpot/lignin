use super::*;

fn binary(op: &str) -> Binary {
    match op {
        "+" => Binary::Add,
        "-" => Binary::Sub,
        "*" => Binary::Mul,
        "/" => Binary::Div,
        "%" => Binary::Rem,
        "==" => Binary::Eq,
        "!=" => Binary::Ne,
        "<" => Binary::Lt,
        "<=" => Binary::Le,
        ">" => Binary::Gt,
        ">=" => Binary::Ge,
        "&" => Binary::And,
        "|" => Binary::Or,
        "^" => Binary::Xor,
        "<<" => Binary::Shl,
        ">>" => Binary::Shr,
        _ => Binary::Other,
    }
}

fn literal(n: &Node) -> Constant {
    let s = spelling(n);
    match s.as_str() {
        "true" => Constant::Bool(true),
        "false" => Constant::Bool(false),
        _ if s.starts_with('"') => Constant::Text(s),
        _ => {
            let digits = s.replace('_', "");
            let (radix, digits) = if let Some(d) = digits.strip_prefix("0x") {
                (16, d)
            } else if let Some(d) = digits.strip_prefix("0b") {
                (2, d)
            } else if let Some(d) = digits.strip_prefix("0o") {
                (8, d)
            } else {
                (10, digits.as_str())
            };
            let digits = digits.split(['i', 'u']).next().unwrap_or_default();
            i64::from_str_radix(digits, radix).map_or(Constant::Other(s), Constant::Int)
        }
    }
}

impl Lower<'_, '_> {
    pub(super) fn expr(&mut self, n: &Node) -> V {
        if self.cfg.current.is_none() {
            self.cfg.omit(n);
            return V::Unknown;
        }
        match kind(n) {
            K::Block => self.block(n),
            K::UnsafeBlock | K::ConstBlock | K::TryBlock => self.eval(child(n, K::Block)),
            K::NameExpr | K::AbsolutePathExpr | K::PathExpr => {
                let name = path(n);
                if name.rsplit("::").next() == Some("None") {
                    return self.absent(n, "Option");
                }
                if name == "self" {
                    return self.cfg.value(n, Op::Receiver, []);
                }
                if self
                    .cfg
                    .local(n)
                    .is_some_and(|s| self.cfg.context.method_groups.contains_key(&s))
                {
                    return self.cfg.method_group(n, None);
                }
                if let Some(v) = self.local_function(n, &name) {
                    return v;
                }
                self.cfg
                    .value(n, Op::Copy, [V::Local(self.cfg.place(name))])
            }
            K::LiteralExpr => self.cfg.value(n, Op::Const(literal(n)), []),
            K::IfExpr | K::AndExpr | K::OrExpr => self.choose(n),
            K::MatchExpr => self.match_expr(n),
            K::TryExpr => self.try_expr(n),
            K::ForExpr | K::WhileExpr | K::LoopExpr => self.looping(n, None),
            K::LabeledExpr => slot(n, 2).map_or(V::Unknown, |e| self.looping(&e, token(n, 0))),
            K::ContinueExpr | K::BreakExpr => self.jump(n),
            K::ReturnExpr => {
                let value = slot(n, 1).map(|v| self.moved(&v));
                self.cfg.return_value(n, value);
                V::Unknown
            }
            K::MacroCall | K::MacroItem => {
                let name = slot(n, 0).map(|p| path(&p)).unwrap_or_default();
                if matches!(
                    name.rsplit("::").next(),
                    Some("panic" | "unreachable" | "todo" | "unimplemented")
                ) {
                    self.cfg.throw_value(n, None);
                    V::Unknown
                } else {
                    self.cfg.value(n, Op::Unknown, [])
                }
            }
            K::ClosureExpr => {
                let closure = self
                    .cfg
                    .local(n)
                    .and_then(|s| self.cfg.context.closures.get(&s))
                    .cloned();
                if let Some(c) = closure {
                    self.cfg.capture(n, Some(c.body), &c.captures, c.may_invoke)
                } else {
                    self.cfg.capture(n, None, &[], false)
                }
            }
            K::CallExpr => self.call(n),
            K::StructExpr => self.structure(n),
            K::TupleExpr | K::ArrayExpr => self.aggregate(n),
            K::Argument => self.eval(slot(n, 1)),
            K::FieldExpr if field(n).as_deref() == Some("await") => {
                let v = self.eval(slot(n, 0));
                self.fallible(n, Op::Await, [v])
            }
            K::FieldExpr | K::IndexExpr => {
                let dest = self.place(n);
                self.read(n, &dest)
            }
            K::AssignmentExpr | K::ShiftAssignExpr => self.assignment(n),
            K::BorrowExpr => {
                let Some(inner) = slot(n, 3) else {
                    return V::Unknown;
                };
                match self.place(&inner) {
                    Destination::Local(p) => self.cfg.value(n, Op::Reference(Some(p)), []),
                    Destination::Address(a) => self.fallible(n, Op::Reference(None), [a]),
                    Destination::Reference(r) => r,
                }
            }
            K::UnaryExpr => {
                let value = self.eval(slot(n, 1));
                let op = match token(n, 0).as_deref() {
                    Some("*") => return self.cfg.value(n, Op::RefRead(vec![]), [value]),
                    Some("!") => Unary::Not,
                    Some("-") => Unary::Neg,
                    _ => Unary::Other,
                };
                self.cfg.value(n, Op::Unary(op), [value])
            }
            K::CastExpr => {
                let value = self.eval(slot(n, 0));
                let ty = slot(n, 1)
                    .and_then(|t| slot(&t, 1))
                    .map(|t| spelling(&t))
                    .unwrap_or_default();
                self.cfg.value(n, Op::Cast { ty, safe: false }, [value])
            }
            K::AddExpr
            | K::MulExpr
            | K::CompareExpr
            | K::BitAndExpr
            | K::BitOrExpr
            | K::BitXorExpr
            | K::LeftShiftExpr
            | K::RightShiftExpr
            | K::GreaterOrEqualExpr => {
                let lhs = self.eval(slot(n, 0));
                let (op, rhs) = if let Some(tail) = slot(n, 1) {
                    let op = match kind(&tail) {
                        K::ShiftLeft => Binary::Shl,
                        K::ShiftRight => Binary::Shr,
                        _ => Binary::Ge,
                    };
                    (op, self.eval(slot(&tail, 2)))
                } else {
                    (
                        binary(&token(n, 1).unwrap_or_default()),
                        self.eval(slot(n, 2)),
                    )
                };
                self.arithmetic(n, op, lhs, rhs)
            }
            K::RangeExpr | K::RangeTail => {
                let (start, end) = if kind(n) == K::RangeExpr {
                    (slot(n, 0), slot(n, 1).and_then(|t| slot(&t, 1)))
                } else {
                    (None, slot(n, 1))
                };
                let start = self.eval(start);
                let end = self.eval(end);
                self.cfg.value(
                    n,
                    Op::Tuple(vec![("start".into(), None), ("end".into(), None)]),
                    [start, end],
                )
            }
            _ => self.cfg.value(n, Op::Unknown, []),
        }
    }

    fn arithmetic(&mut self, n: &Node, op: Binary, a: V, b: V) -> V {
        if matches!(op, Binary::Div | Binary::Rem) {
            self.fallible(n, Op::Binary(op), [a, b])
        } else {
            self.cfg.value(n, Op::Binary(op), [a, b])
        }
    }

    fn receiver(&mut self, n: &Node) -> V {
        let v = self.expr(n);
        if kind(n) == K::NameExpr && self.cfg.is_reference(&self.cfg.place(spelling(n))) {
            self.cfg.value(n, Op::RefRead(vec![]), [v])
        } else {
            v
        }
    }

    fn place(&mut self, n: &Node) -> Destination {
        match kind(n) {
            K::NameExpr => Destination::Local(self.cfg.place(spelling(n))),
            K::FieldExpr | K::IndexExpr => {
                let base = slot(n, 0).map_or(V::Unknown, |v| self.receiver(&v));
                let address = if kind(n) == K::FieldExpr {
                    self.cfg
                        .value(n, Op::FieldAddr(field(n).unwrap_or_default()), [base])
                } else {
                    let index = self.eval(slot(n, 1).and_then(|t| slot(&t, 1)));
                    self.cfg.value(n, Op::IndexAddr, [base, index])
                };
                Destination::Address(address)
            }
            K::UnaryExpr if token(n, 0).as_deref() == Some("*") => {
                Destination::Reference(self.eval(slot(n, 1)))
            }
            _ => Destination::Reference(self.expr(n)),
        }
    }

    fn read(&mut self, n: &Node, dest: &Destination) -> V {
        match dest {
            Destination::Local(p) => self.cfg.value(n, Op::Copy, [V::Local(p.clone())]),
            Destination::Address(a) => self.fallible(n, Op::Load, [a.clone()]),
            Destination::Reference(r) => self.cfg.value(n, Op::RefRead(vec![]), [r.clone()]),
        }
    }

    fn assignment(&mut self, n: &Node) -> V {
        let Some(lhs) = slot(n, 0) else {
            return V::Unknown;
        };
        let (op, rhs) = if kind(n) == K::ShiftAssignExpr {
            (">>=".into(), slot(n, 1).and_then(|t| slot(&t, 3)))
        } else {
            (token(n, 1).unwrap_or_default(), slot(n, 2))
        };
        // Rust evaluates the RHS of assignment before the destination.
        let mut v = rhs.map_or(V::Unknown, |e| self.moved(&e));
        let dest = self.place(&lhs);
        if op != "=" {
            let old = self.read(&lhs, &dest);
            v = self.arithmetic(n, binary(op.trim_end_matches('=')), old, v);
        }
        match dest {
            Destination::Local(p) => {
                if let Some(flag) = self.drops.get(&p) {
                    cleanup(self.cfg, n, &p, flag);
                }
                self.drop_flag(n, &p, true);
                self.cfg.assign(n, p, v);
            }
            Destination::Address(a) => {
                self.fallible(n, Op::Store, [a, v]);
            }
            Destination::Reference(r) => {
                self.cfg.value(n, Op::RefStore, [r, v]);
            }
        }
        self.unit(n)
    }

    fn aggregate(&mut self, n: &Node) -> V {
        let values = children(n).iter().map(|a| self.expr(a)).collect::<Vec<_>>();
        if kind(n) == K::TupleExpr {
            if values.len() == 1
                && !slot(n, 1).is_some_and(|l| {
                    l.children_with_tokens(text)
                        .iter()
                        .any(|e| matches!(e,SyntaxElement::Token(t) if t.text(text)==","))
                })
            {
                return values[0].clone();
            }
            let names = (0..values.len()).map(|i| (i.to_string(), None)).collect();
            return self.cfg.value(n, Op::Tuple(names), values);
        }
        let array = self.cfg.construct(n, "[]".into(), vec![]);
        if let Some(id) = self.cfg.local(n) {
            self.cfg.array_shapes.insert(id, vec![values.len()]);
        }
        for (i, v) in values.into_iter().enumerate() {
            let index = self.cfg.value(n, Op::Const(Constant::Int(i as i64)), []);
            let addr = self.cfg.value(n, Op::IndexAddr, [array.clone(), index]);
            self.cfg.value(n, Op::Store, [addr, v]);
        }
        array
    }

    fn structure(&mut self, n: &Node) -> V {
        let ty = slot(n, 0).map(|v| path(&v)).unwrap_or_default();
        let mut fields = Vec::new();
        if let Some(list) = slot(n, 1) {
            for f in children(&list) {
                let expr = children(&f)
                    .into_iter()
                    .find(|e| ast::Expr::can_cast(kind(e)));
                let name = control::field_name(&f);
                let value = if let Some(e) = expr {
                    self.moved(&e)
                } else if let Some(name) = &name {
                    self.cfg
                        .value(&f, Op::Copy, [V::Local(self.cfg.place(name.clone()))])
                } else {
                    continue;
                };
                if let Some(name) = name {
                    fields.push((f, name, value))
                }
            }
        }
        let object = self.cfg.construct(n, ty, vec![]);
        for (site, name, value) in fields {
            let addr = self.cfg.value(&site, Op::FieldAddr(name), [object.clone()]);
            self.cfg.value(&site, Op::Store, [addr, value]);
        }
        object
    }

    fn absent(&mut self, n: &Node, ty: &str) -> V {
        self.optional(n, ty, Inst::new(Op::Const(Constant::Null), []))
    }

    fn optional(&mut self, n: &Node, ty: &str, mut inst: Inst) -> V {
        inst.ty = Some(ty.into());
        self.cfg.emit(n, inst).map_or(V::Unknown, V::Result)
    }

    // One storage slot keeps Some(None) distinct from None. The checked
    // load proves presence before the payload itself is projected.
    pub(super) fn payload(&mut self, n: &Node, value: V, operation: &str) -> V {
        let addr = self
            .cfg
            .value(n, Op::FieldAddr(format!("${operation}")), [value]);
        let checked = self.fallible(n, Op::Load, [addr]);
        self.cfg.value(n, Op::TupleElement("0".into()), [checked])
    }

    fn local_function(&mut self, n: &Node, name: &str) -> Option<V> {
        let place = self.cfg.place(name.into());
        let c = if let Some(site) = place.declaration {
            self.cfg.context.closures.get(&site)
        } else {
            self.cfg.context.enclosing_functions.get(name)
        }?;
        Some(self.cfg.capture(n, Some(c.body), &[], false))
    }

    fn call(&mut self, n: &Node) -> V {
        let Some(mut f) = slot(n, 0) else {
            return V::Unknown;
        };
        while kind(&f) == K::PathExpr
            && slot(&f, 1).is_some_and(|tail| child(&tail, K::TypeArgs).is_some())
        {
            let Some(inner) = slot(&f, 0) else { break };
            f = inner;
        }
        let site = self.cfg.local(n);
        let mut delegate = false;
        let mut callback = None;
        let mut receiver = None;
        let method = kind(&f) == K::FieldExpr;
        let name = if method {
            receiver = slot(&f, 0).map(|e| self.receiver(&e));
            field(&f).unwrap_or_default()
        } else if matches!(kind(&f), K::PathExpr | K::NameExpr | K::AbsolutePathExpr) {
            let path = site
                .and_then(|s| self.cfg.context.static_members.get(&s))
                .cloned()
                .unwrap_or_else(|| path(&f));
            if let Some((owner, name)) = path.rsplit_once("::") {
                if !site.is_some_and(|s| self.cfg.context.static_calls.contains(&s)) {
                    receiver = Some(self.cfg.value(&f, Op::TypeReference(owner.into()), []));
                }
                name.into()
            } else {
                callback = self.local_function(&f, &path);
                if callback.is_none()
                    && (self.cfg.place(path.clone()).declaration.is_some()
                        || site.is_some_and(|s| self.cfg.context.value_calls.contains(&s))
                        || self.cfg.context.captures.contains_key(&path))
                {
                    receiver = Some(self.expr(&f));
                    callback = self.closures.get(&self.cfg.place(path.clone())).cloned();
                    delegate = true;
                }
                path
            }
        } else {
            delegate = true;
            receiver = Some(self.expr(&f));
            callback = receiver.clone();
            "call".into()
        };
        let mut args = Vec::new();
        if let Some(list) = slot(n, 1) {
            for arg in children(&list) {
                let Some(e) = slot(&arg, 1) else { continue };
                let value = self.moved(&e);
                args.push(CallArgument {
                    info: CfgArgument {
                        syntax: self.cfg.local(&arg).unwrap_or_default(),
                        name: None,
                        mode: Default::default(),
                    },
                    value,
                    write: None,
                });
            }
        }
        if method
            && let Some(base) = &receiver
            && !site.is_some_and(|s| self.cfg.context.operations.member_calls.contains(&s))
        {
            match name.as_str() {
                "is_some" | "is_none" | "is_ok" | "is_err" if args.is_empty() => {
                    let addr = self
                        .cfg
                        .value(n, Op::FieldAddr(format!("${name}")), [base.clone()]);
                    let test = self.cfg.value(n, Op::Load, [addr]);
                    return if matches!(name.as_str(), "is_none" | "is_err") {
                        self.cfg.value(n, Op::Unary(Unary::Not), [test])
                    } else {
                        test
                    };
                }
                "unwrap" | "expect" => return self.payload(n, base.clone(), &name),
                _ => {}
            }
        } else if !method && !delegate && callback.is_none() && args.len() == 1 {
            match name.as_str() {
                "Some" | "Ok" => {
                    let ty = if name == "Some" { "Option" } else { "Result" };
                    return self.optional(
                        n,
                        ty,
                        Inst::new(Op::Tuple(vec![("0".into(), None)]), [args.remove(0).value]),
                    );
                }
                "Err" => return self.absent(n, "Result"),
                "drop" => {
                    self.cfg.value(
                        n,
                        Op::Cleanup {
                            asynchronous: false,
                        },
                        [args.remove(0).value],
                    );
                    return self.unit(n);
                }
                _ => {}
            }
        }
        self.cfg
            .invoke_with_callback(n, receiver, name, args, callback, delegate)
    }
}
