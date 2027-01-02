use super::*;

fn binary(op: &str) -> Binary {
    use Binary::*;
    match op {
        "==" => Eq,
        "!=" | "not_eq" => Ne,
        "<" => Lt,
        "<=" => Le,
        ">" => Gt,
        ">=" => Ge,
        "+" => Add,
        "-" => Sub,
        "*" => Mul,
        "/" => Div,
        "%" => Rem,
        "&" | "bitand" | "and_eq" => And,
        "|" | "bitor" | "or_eq" => Or,
        "^" | "xor" | "xor_eq" => Xor,
        "<<" => Shl,
        ">>" => Shr,
        _ => Other,
    }
}

fn infix(n: &Node) -> bool {
    matches!(
        kind(n),
        K::MulExpr
            | K::AddExpr
            | K::ShiftExpr
            | K::RelationalExpr
            | K::EqualityExpr
            | K::BitAndExpr
            | K::BitXorExpr
            | K::BitOrExpr
    )
}

impl Lower {
    pub(crate) fn eval(&self, cfg: &mut CfgBuilder<'_>, n: Option<Node>) -> V {
        n.map_or(V::Unknown, |v| self.expr(cfg, &v))
    }

    pub(crate) fn expr(&self, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
        self.expected(cfg, n, false)
    }

    pub(crate) fn expected(&self, cfg: &mut CfgBuilder<'_>, n: &Node, as_pointer: bool) -> V {
        if cfg.current.is_none() {
            return V::Unknown;
        }
        if let Some(is_static) = cfg
            .local(n)
            .and_then(|id| cfg.context.method_groups.get(&id))
            .copied()
        {
            let receiver = if is_static {
                None
            } else {
                slot(n, 0).map(|base| self.expr(cfg, &base))
            };
            return cfg.method_group(n, receiver);
        }
        match kind(n) {
            K::ExprList
            | K::ParenExpr
            | K::DirectedExpr
            | K::InitItem
            | K::InitList
            | K::CallArgs => {
                let mut parts = children(n);
                let last = parts.pop();
                for part in parts {
                    self.expr(cfg, &part);
                }
                match last {
                    Some(v) => self.expected(cfg, &v, as_pointer),
                    None => cfg.value(
                        n,
                        Op::Const(if as_pointer {
                            Constant::Null
                        } else {
                            Constant::Int(0)
                        }),
                        [],
                    ),
                }
            }
            K::NameExpr if matches!(spelling(n).as_str(), "NULL" | "__null") => {
                cfg.value(n, Op::Const(Constant::Null), [])
            }
            K::LiteralExpr => {
                let s = spelling(n);
                let value = literal(&s, as_pointer);
                let ty = match &value {
                    Constant::Bool(_) => "bool",
                    Constant::Int(_) => "int",
                    Constant::Other(_) if s.starts_with('\'') => "char",
                    Constant::Other(_) if s.ends_with(['F', 'f']) => "float",
                    Constant::Other(_) => "double",
                    _ => "",
                };
                typed(cfg, n, Inst::new(Op::Const(value), []), ty)
            }
            K::StringExpr => typed(
                cfg,
                n,
                Inst::new(Op::Const(Constant::Text(spelling(n))), []),
                "char*",
            ),
            K::NameExpr | K::MemberExpr | K::IndexExpr => self
                .location(cfg, n)
                .map_or(V::Unknown, |d| self.read(cfg, n, &d)),
            K::CastExpr => {
                let ty = self.ty(cfg, n);
                let Some(v) = slot(n, 3) else {
                    return V::Unknown;
                };
                if kind(&v) == K::InitList {
                    return self.aggregate(cfg, n, &ty, Some(&v));
                }
                let arg = self.expected(cfg, &v, pointer(&ty));
                cfg.value(n, Op::Cast { ty, safe: false }, [arg])
            }
            K::UnaryExpr | K::UpdateExpr => self.unary(cfg, n),
            K::CallExpr => self.call(cfg, n),
            K::AssignmentExpr => self.assignment(cfg, n),
            K::ConditionalExpr => self.conditional(cfg, n, as_pointer),
            K::AndExpr | K::OrExpr => {
                let place = cfg.temporary("condition".into());
                cfg.if_else(
                    |c, y, no| self.condition(c, n, y, no),
                    |c| {
                        c.emit(
                            n,
                            Inst::new(Op::Const(Constant::Bool(true)), []).bind(place.clone()),
                        );
                    },
                    |c| {
                        c.emit(
                            n,
                            Inst::new(Op::Const(Constant::Bool(false)), []).bind(place.clone()),
                        );
                    },
                );
                cfg.value(n, Op::Copy, [V::Local(place)])
            }
            _ if infix(n) => self.infix(cfg, n),
            K::SizeExpr => cfg.value(n, Op::Unknown, []),
            K::Block => {
                self.statement(cfg, n);
                V::Unknown
            }
            _ => Language::expression(self, cfg, n),
        }
    }

    /// Keep a left-associative Pratt chain off the native stack.
    fn infix(&self, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
        let mut left = n.clone();
        let mut ops = vec![];
        while infix(&left) {
            let (Some(a), Some(b)) = (slot(&left, 0), slot(&left, 2)) else {
                return V::Unknown;
            };
            let ptr = kind(&left) == K::EqualityExpr
                && (pointer(&self.ty(cfg, &a)) || pointer(&self.ty(cfg, &b)));
            ops.push((left, b, ptr));
            left = a;
        }
        let mut value = self.expected(cfg, &left, ops.last().is_some_and(|(_, _, p)| *p));
        for (site, right, ptr) in ops.into_iter().rev() {
            let op = binary(&token(&site, 1).unwrap_or_default());
            let rhs = self.expected(cfg, &right, ptr);
            value = cfg.value(&site, Op::Binary(op), [value, rhs]);
        }
        value
    }

    fn truth(&self, cfg: &mut CfgBuilder<'_>, n: &Node, v: V) -> V {
        let ty = self.ty(cfg, n);
        if pointer(&ty)
            || Language::payload(&ty).is_some()
            || Language::pointer_test(n)
            || (ty.is_empty() && matches!(kind(n), K::NameExpr | K::MemberExpr | K::IndexExpr))
        {
            cfg.value(n, Op::Unary(Unary::Present), [v])
        } else if !ty.is_empty() && scalar(&ty) && !matches!(ty.as_str(), "bool" | "_Bool" | "auto")
        {
            let zero = cfg.value(n, Op::Const(Constant::Int(0)), []);
            cfg.value(n, Op::Binary(Binary::Ne), [v, zero])
        } else {
            v
        }
    }

    pub(crate) fn condition(&self, cfg: &mut CfgBuilder<'_>, n: &Node, yes: Id, no: Id) {
        let n = unwrap(n.clone());
        if kind(&n) == K::ExprList {
            let mut list = children(&n);
            if let Some(last) = list.pop() {
                for v in list {
                    self.expr(cfg, &v);
                }
                return self.condition(cfg, &last, yes, no);
            }
        }
        if matches!(kind(&n), K::AndExpr | K::OrExpr)
            && let (Some(a), Some(b)) = (slot(&n, 0), slot(&n, 2))
        {
            let next = cfg.node(None);
            if kind(&n) == K::AndExpr {
                self.condition(cfg, &a, next, no);
            } else {
                self.condition(cfg, &a, yes, next);
            }
            cfg.resume(next);
            return self.condition(cfg, &b, yes, no);
        }
        if kind(&n) == K::UnaryExpr
            && matches!(token(&n, 0).as_deref(), Some("!" | "not"))
            && let Some(arg) = slot(&n, 1)
        {
            return self.condition(cfg, &arg, no, yes);
        }
        if let Some(test) = Language::condition(self, cfg, &n) {
            return self.condition(cfg, &test, yes, no);
        }
        let v = self.expr(cfg, &n);
        let test = self.truth(cfg, &n, v);
        cfg.branch_on(&n, test, yes, no)
    }

    fn conditional(&self, cfg: &mut CfgBuilder<'_>, n: &Node, ptr: bool) -> V {
        let (Some(test), Some(tail)) = (slot(n, 0), slot(n, 1)) else {
            return V::Unknown;
        };
        let (a, b) = (slot(&tail, 1), slot(&tail, 3));
        let ptr = ptr
            || [&a, &b]
                .into_iter()
                .flatten()
                .any(|e| pointer(&self.ty(cfg, e)));
        let temp = cfg.temporary("conditional".into());
        let yes = cfg.node(None);
        let no = cfg.node(None);
        let done = cfg.node(None);
        let saved = if a.is_some() {
            self.condition(cfg, &test, yes, no);
            V::Unknown
        } else {
            // GNU omitted middle operand evaluates the test exactly once.
            let v = self.expr(cfg, &test);
            let truth = self.truth(cfg, &test, v.clone());
            cfg.branch_on(&test, truth, yes, no);
            v
        };
        cfg.resume(yes);
        let v = a.map_or(saved, |e| self.expected(cfg, &e, ptr));
        cfg.assign(n, temp.clone(), v);
        cfg.jump(done);
        cfg.resume(no);
        let v = b.map_or(V::Unknown, |e| self.expected(cfg, &e, ptr));
        cfg.assign(n, temp.clone(), v);
        cfg.join(done);
        cfg.value(n, Op::Copy, [V::Local(temp)])
    }

    fn unary(&self, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
        let prefix = kind(n) == K::UnaryExpr;
        let op = token(n, usize::from(!prefix)).unwrap_or_default();
        let Some(arg) = slot(n, usize::from(prefix)) else {
            return V::Unknown;
        };
        match op.as_str() {
            "&" | "bitand" => self.address(cfg, n, &arg),
            "*" => self
                .location(cfg, n)
                .map_or(V::Unknown, |d| self.read(cfg, n, &d)),
            "++" | "--" => {
                let Some(dest) = self.location(cfg, &arg) else {
                    return V::Unknown;
                };
                let old = self.read(cfg, &arg, &dest);
                let one = cfg.value(n, Op::Const(Constant::Int(1)), []);
                let v = cfg.value(
                    n,
                    Op::Binary(if op == "++" { Binary::Add } else { Binary::Sub }),
                    [old.clone(), one],
                );
                self.write(cfg, n, dest, v.clone());
                if prefix { v } else { old }
            }
            _ => {
                let mut v = self.expr(cfg, &arg);
                let op = match op.as_str() {
                    "!" | "not" => {
                        v = self.truth(cfg, &arg, v);
                        Unary::Not
                    }
                    "-" => Unary::Neg,
                    "~" | "compl" => Unary::Complement,
                    "+" | "__extension__" => return v,
                    _ => Unary::Other,
                };
                cfg.value(n, Op::Unary(op), [v])
            }
        }
    }

    pub(crate) fn address(&self, cfg: &mut CfgBuilder<'_>, site: &Node, n: &Node) -> V {
        let n = unwrap(n.clone());
        let ty = self.ty(cfg, &n);
        // Aggregate storage already has a stable object identity. Both s.x
        // and (&s)->x must address the same heap cell.
        if kind(&n) == K::NameExpr
            && ((!scalar(&ty) && !pointer(&ty))
                || cfg
                    .local(&n)
                    .is_some_and(|i| cfg.context.method_groups.contains_key(&i)))
        {
            let v = self.expr(cfg, &n);
            return typed(cfg, site, Inst::new(Op::Copy, [v]), &format!("{ty}*"));
        }
        match self.location(cfg, &n) {
            Some(Destination::Local(p)) => typed(
                cfg,
                site,
                Inst::new(Op::Reference(Some(p)), []),
                &format!("{ty}*"),
            ),
            Some(Destination::Address(a)) => cfg.value(site, Op::Reference(None), [a]),
            Some(Destination::Reference(v)) => v,
            None => V::Unknown,
        }
    }

    pub(crate) fn location(&self, cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Destination> {
        match kind(n) {
            K::NameExpr => {
                let p = cfg.place(spelling(n));
                if cfg.is_reference(&p)
                    && self
                        .types
                        .borrow()
                        .get(&p)
                        .is_some_and(|ty| ty.ends_with('&'))
                {
                    Some(Destination::Reference(V::Local(p)))
                } else {
                    Some(Destination::Local(p))
                }
            }
            K::ParenExpr | K::ExprList => {
                let mut args = children(n);
                let last = args.pop()?;
                for arg in args {
                    self.expr(cfg, &arg);
                }
                self.location(cfg, &last)
            }
            K::MemberExpr => {
                let (base, op, name) = member(n)?;
                let owner = cfg
                    .local(n)
                    .and_then(|i| cfg.context.static_members.get(&i))
                    .cloned();
                let v = if op == "::" || owner.is_some() {
                    cfg.value(
                        n,
                        Op::TypeReference(owner.unwrap_or_else(|| spelling(&base))),
                        [],
                    )
                } else {
                    self.expr(cfg, &base)
                };
                Some(Destination::Address(cfg.value(n, Op::FieldAddr(name), [v])))
            }
            K::IndexExpr => {
                let base = self.expr(cfg, &slot(n, 0)?);
                let index = self.eval(cfg, slot(&slot(n, 1)?, 1));
                Some(Destination::Address(cfg.value(
                    n,
                    Op::IndexAddr,
                    [base, index],
                )))
            }
            K::UnaryExpr if token(n, 0).as_deref() == Some("*") => {
                let arg = slot(n, 1)?;
                let v = self.expr(cfg, &arg);
                // Parameters and heap pointers have a symbolic pointee path.
                // A pointer to a lexical cell additionally selects an SSA slot.
                if (kind(&arg) == K::NameExpr && cfg.is_reference(&cfg.place(spelling(&arg))))
                    || (kind(&arg) == K::UnaryExpr && token(&arg, 0).as_deref() == Some("&"))
                {
                    Some(Destination::Reference(v))
                } else {
                    Some(Destination::Address(cfg.value(
                        n,
                        Op::FieldAddr("*".into()),
                        [v],
                    )))
                }
            }
            _ => None,
        }
    }

    pub(crate) fn read(&self, cfg: &mut CfgBuilder<'_>, n: &Node, d: &Destination) -> V {
        match d {
            Destination::Local(p) => cfg.value(n, Op::Copy, [V::Local(p.clone())]),
            Destination::Address(a) => cfg.value(n, Op::Load, [a.clone()]),
            Destination::Reference(p) => {
                let a = cfg.value(n, Op::FieldAddr("*".into()), [p.clone()]);
                cfg.value(n, Op::Load, [a]);
                cfg.value(n, Op::RefRead(vec![]), [p.clone()])
            }
        }
    }

    pub(crate) fn write(&self, cfg: &mut CfgBuilder<'_>, n: &Node, d: Destination, v: V) {
        match d {
            Destination::Local(p) => {
                cfg.assign(n, p, v);
            }
            Destination::Address(a) => {
                cfg.value(n, Op::Store, [a, v]);
            }
            Destination::Reference(p) => {
                let a = cfg.value(n, Op::FieldAddr("*".into()), [p.clone()]);
                cfg.value(n, Op::Store, [a, v.clone()]);
                cfg.value(n, Op::RefStore, [p, v]);
            }
        }
    }

    pub(crate) fn assignment(&self, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
        let Some(lhs) = slot(n, 0) else {
            return V::Unknown;
        };
        let ty = self.ty(cfg, &lhs);
        let rhs = slot(n, 2).or_else(|| slot(n, 1).and_then(|v| child(&v, K::InitList)));
        let mut v = rhs.map_or(V::Unknown, |r| self.expected(cfg, &r, pointer(&ty)));
        let Some(d) = self.location(cfg, &lhs) else {
            return v;
        };
        if let Some(op) = token(n, 1).filter(|op| op != "=") {
            let old = self.read(cfg, &lhs, &d);
            v = cfg.value(n, Op::Binary(binary(op.trim_end_matches('='))), [old, v]);
        }
        self.write(cfg, n, d, v.clone());
        if kind(&lhs) == K::UnaryExpr
            && token(&lhs, 0).as_deref() == Some("*")
            && let Some(base) = slot(&lhs, 1).map(unwrap)
            && kind(&base) == K::NameExpr
            && let Some(output) = self.outputs.get(&cfg.place(spelling(&base)))
        {
            cfg.assign(n, output.clone(), v.clone());
        }
        v
    }
}
