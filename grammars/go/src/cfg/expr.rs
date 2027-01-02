//! Evaluation order, lvalues, and saved call operands.
use super::*;
use lignin_sem::{
    CallArgument, CfgArgument, Destination,
    flow::{FunctionSummary, Nullness, Target},
};

pub(super) fn condition(cfg: &mut CfgBuilder<'_>, n: &Node, yes: Id, no: Id) {
    let n = unwrap_expr(n.clone());
    if matches!(kind(&n), K::AndExpr | K::OrExpr)
        && let (Some(a), Some(b)) = (slot(&n, 0), slot(&n, 2))
    {
        let next = cfg.node(None);
        if kind(&n) == K::AndExpr {
            condition(cfg, &a, next, no)
        } else {
            condition(cfg, &a, yes, next)
        }
        cfg.resume(next);
        condition(cfg, &b, yes, no);
    } else if kind(&n) == K::UnaryExpr
        && token(&n, 0).as_deref() == Some("!")
        && let Some(v) = slot(&n, 1)
    {
        condition(cfg, &v, no, yes)
    } else {
        let v = expr(cfg, &n);
        cfg.branch_on(&n, v, yes, no)
    }
}

pub(super) fn binary(cfg: &mut CfgBuilder<'_>, n: &Node, op: &str, a: V, b: V) -> V {
    use Binary::*;
    let op = match op {
        "==" => Eq,
        "!=" => Ne,
        "<" => Lt,
        "<=" => Le,
        ">" => Gt,
        ">=" => Ge,
        "+" => Add,
        "-" => Sub,
        "*" => Mul,
        "/" => Div,
        "%" => Rem,
        "&" => And,
        "|" => Or,
        "^" => Xor,
        "<<" => Shl,
        ">>" => Shr,
        "&^" => {
            let b = cfg.value(n, Op::Unary(Unary::Complement), [b]);
            return cfg.value(n, Op::Binary(And), [a, b]);
        }
        _ => Other,
    };
    if matches!(op, Div | Rem) {
        fallible(cfg, n, Op::Binary(op), [a, b])
    } else {
        cfg.value(n, Op::Binary(op), [a, b])
    }
}

pub(super) fn zero(cfg: &mut CfgBuilder<'_>, n: &Node, ty: &str) -> V {
    let c = match ty {
        "bool" => Constant::Bool(false),
        "string" => Constant::Text(String::new()),
        t if source::scalar(t) => Constant::Int(0),
        _ => Constant::Null,
    };
    cfg.value(n, Op::Const(c), [])
}

fn member(n: &Node) -> Option<String> {
    let tail = slot(n, 1)?;
    token(&tail, 1).filter(|s| s != "(")
}

fn index_inputs(cfg: &mut CfgBuilder<'_>, n: &Node) -> (Vec<V>, bool) {
    let mut args = vec![];
    let mut slice = false;
    if let Some(base) = slot(n, 0) {
        args.push(expr(cfg, &base))
    }
    if let Some(parts) = slot(n, 1) {
        for item in children(&parts) {
            slice |= item
                .children_with_tokens(text)
                .iter()
                .any(|e| matches!(e,SyntaxElement::Token(t) if K::from_raw(t.kind())==K::COLON));
            for v in children(&item) {
                args.push(expr(cfg, &v))
            }
        }
    }
    (args, slice)
}

pub(super) fn location(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Destination> {
    match kind(n) {
        K::ParenExpr => location(cfg, &slot(n, 1)?),
        K::NameExpr => {
            let name = spelling(n);
            (name != "_").then(|| Destination::Local(cfg.place(name)))
        }
        K::DerefExpr => {
            let p = expr(cfg, &slot(n, 1)?);
            Some(Destination::Reference(p))
        }
        K::SelectorOrTypeAssertExpr => {
            let field = member(n)?;
            let owner = cfg
                .local(n)
                .and_then(|i| cfg.context.static_members.get(&i))
                .cloned();
            let base = if let Some(owner) = owner {
                cfg.value(n, Op::TypeReference(owner), [])
            } else {
                expr(cfg, &slot(n, 0)?)
            };
            Some(Destination::Address(cfg.value(
                n,
                Op::FieldAddr(field),
                [base],
            )))
        }
        K::IndexOrTypeArgsExpr => {
            let (args, _) = index_inputs(cfg, n);
            (!args.is_empty()).then(|| Destination::Address(cfg.value(n, Op::IndexAddr, args)))
        }
        _ => None,
    }
}

pub(super) fn read(cfg: &mut CfgBuilder<'_>, n: &Node, d: &Destination) -> V {
    match d {
        Destination::Local(p) => cfg.value(n, Op::Copy, [V::Local(p.clone())]),
        Destination::Address(a) => fallible(cfg, n, Op::Load, [a.clone()]),
        Destination::Reference(p) => {
            // A Go pointer can be nil even when its storage isn't a managed
            // reference. Keep the faulting access distinct from alias selection.
            let a = cfg.value(n, Op::FieldAddr("*".into()), [p.clone()]);
            fallible(cfg, n, Op::Load, [a]);
            cfg.value(n, Op::RefRead(vec![]), [p.clone()])
        }
    }
}
pub(super) fn write(cfg: &mut CfgBuilder<'_>, n: &Node, d: Destination, v: V, ty: Option<String>) {
    match d {
        Destination::Local(p) => {
            typed(cfg, n, Inst::new(Op::Copy, [v]).bind(p), ty);
        }
        Destination::Address(a) => {
            fallible(cfg, n, Op::Store, [a, v]);
        }
        Destination::Reference(p) => {
            let a = cfg.value(n, Op::FieldAddr("*".into()), [p.clone()]);
            fallible(cfg, n, Op::Store, [a, v.clone()]);
            cfg.value(n, Op::RefStore, [p, v]);
        }
    }
}

fn composite(cfg: &mut CfgBuilder<'_>, n: &Node, pointer: bool) -> V {
    let ty = slot(n, 0).as_ref().map(spelling).unwrap_or_default();
    let indexed = ty.starts_with('[') || ty.starts_with("map[");
    let ty = if pointer { format!("*{ty}") } else { ty };
    let obj = cfg.construct(n, ty, vec![]);
    let Some(body) = child(n, K::CompositeBody) else {
        return obj;
    };
    for (i, elem) in children(&body).into_iter().enumerate() {
        let parts = children(&elem);
        let Some(value) = parts.last() else { continue };
        let key = parts.first().filter(|_| parts.len() > 1);
        let addr = if indexed {
            let idx = if let Some(k) = key {
                expr(cfg, k)
            } else {
                cfg.value(&elem, Op::Const(Constant::Int(i as i64)), [])
            };
            cfg.value(&elem, Op::IndexAddr, [obj.clone(), idx])
        } else {
            cfg.value(
                &elem,
                Op::FieldAddr(key.map(spelling).unwrap_or_else(|| i.to_string())),
                [obj.clone()],
            )
        };
        let v = expr(cfg, value);
        cfg.value(&elem, Op::Store, [addr, v]);
    }
    obj
}

fn unary(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let Some(arg) = slot(n, 1) else {
        return V::Unknown;
    };
    let word = token(n, 0).unwrap_or_default();
    if word == "&" {
        let arg = unwrap_expr(arg);
        if matches!(
            kind(&arg),
            K::CompositeLitExpr | K::StructLitExpr | K::MapLitExpr | K::SliceOrArrayLitExpr
        ) {
            return composite(cfg, &arg, true);
        }
        return match location(cfg, &arg) {
            Some(Destination::Local(p)) => cfg.value(n, Op::Reference(Some(p)), []),
            Some(Destination::Address(a)) => fallible(cfg, n, Op::Reference(None), [a]),
            Some(Destination::Reference(p)) => p,
            None => V::Unknown,
        };
    }
    let v = expr(cfg, &arg);
    let op = match word.as_str() {
        "!" => Unary::Not,
        "-" => Unary::Neg,
        "^" => Unary::Complement,
        "<-" => return cfg.value(n, Op::Unknown, [v]),
        _ => Unary::Other,
    };
    cfg.value(n, Op::Unary(op), [v])
}

pub(super) fn assertion(n: &Node) -> Option<(Node, String)> {
    if kind(n) != K::SelectorOrTypeAssertExpr || member(n).is_some() {
        return None;
    }
    let tail = slot(n, 1)?;
    let ty = children(&tail)
        .first()
        .map(spelling)
        .unwrap_or_else(|| "type".into());
    Some((slot(n, 0)?, ty))
}

pub(super) fn expr(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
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
            slot(n, 0).map(|base| expr(cfg, &base))
        };
        return cfg.method_group(n, receiver);
    }
    match kind(n) {
        K::NameExpr => {
            let name = spelling(n);
            let p = cfg.place(name.clone());
            let c = match name.as_str() {
                "nil" => Constant::Null,
                "true" | "false" => Constant::Bool(name == "true"),
                _ => return cfg.value(n, Op::Copy, [V::Local(p)]),
            };
            cfg.value(n, Op::Const(c), [])
        }
        K::Expr => {
            let s = spelling(n);
            let c = if s.starts_with(['"', '`']) {
                Constant::Text(s)
            } else {
                s.replace('_', "")
                    .parse()
                    .map_or(Constant::Other(s), Constant::Int)
            };
            cfg.value(n, Op::Const(c), [])
        }
        K::AndExpr | K::OrExpr => {
            let place = cfg.temporary("condition".into());
            cfg.if_else(
                |c, y, f| condition(c, n, y, f),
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
        K::CmpExpr | K::AddExpr | K::MulExpr => {
            // Pratt chains are left-deep. Keep the pending RHS operations
            // on the heap so a long expression doesn't exhaust the stack.
            let mut left = n.clone();
            let mut pending = Vec::new();
            while matches!(kind(&left), K::CmpExpr | K::AddExpr | K::MulExpr) {
                let (Some(lhs), Some(rhs)) = (slot(&left, 0), slot(&left, 2)) else {
                    return V::Unknown;
                };
                pending.push((left, rhs));
                left = lhs;
            }
            let mut value = expr(cfg, &left);
            for (op, rhs) in pending.into_iter().rev() {
                let rhs = expr(cfg, &rhs);
                value = binary(cfg, &op, &token(&op, 1).unwrap_or_default(), value, rhs);
            }
            value
        }
        K::UnaryExpr => unary(cfg, n),
        K::SelectorOrTypeAssertExpr if let Some((base, ty)) = assertion(n) => {
            let v = expr(cfg, &base);
            if ty == "type" {
                v
            } else {
                let ok = cfg.value(n, Op::TypeTest(ty.clone()), [v.clone()]);
                let good = cfg.node(None);
                let bad = cfg.node(None);
                cfg.branch_on(n, ok, good, bad);
                cfg.resume(bad);
                cfg.throw_value(n, None);
                cfg.resume(good);
                cfg.value(n, Op::Cast { ty, safe: false }, [v])
            }
        }
        K::SelectorOrTypeAssertExpr | K::DerefExpr => {
            location(cfg, n).map_or(V::Unknown, |d| read(cfg, n, &d))
        }
        K::IndexOrTypeArgsExpr | K::IndexListExpr => {
            let (args, slice) = index_inputs(cfg, n);
            if args.is_empty() {
                return V::Unknown;
            }
            if slice {
                return fallible(cfg, n, Op::Copy, args);
            }
            let a = cfg.value(n, Op::IndexAddr, args);
            fallible(cfg, n, Op::Load, [a])
        }
        K::CallExpr => Call::prepare(cfg, n).map_or(V::Unknown, |call| call.invoke(cfg)),
        K::CompositeLitExpr | K::StructLitExpr | K::MapLitExpr | K::SliceOrArrayLitExpr => {
            composite(cfg, n, false)
        }
        K::FuncLit => {
            let ctx = cfg.context.clone();
            if let Some(c) = cfg.local(n).and_then(|id| ctx.closures.get(&id)) {
                cfg.capture(n, Some(c.body), &c.captures, c.may_invoke)
            } else {
                cfg.capture(n, None, &[], false)
            }
        }
        _ => children(n).first().map_or(V::Unknown, |v| expr(cfg, v)),
    }
}

pub(super) struct Call {
    pub site: Node,
    name: String,
    receiver: Option<V>,
    delegate: bool,
    args: Vec<(CfgArgument, V)>,
    allocation: Option<String>,
    pub recovers: bool,
}

impl Call {
    pub fn prepare(cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Self> {
        let site = cfg.local(n);
        let mut callee = unwrap_expr(slot(n, 0)?);
        if matches!(kind(&callee), K::IndexListExpr | K::IndexOrTypeArgsExpr)
            && let Some(base) = slot(&callee, 0)
            && (kind(&callee) == K::IndexListExpr
                || kind(&base) == K::NameExpr
                    && cfg.place(spelling(&base)).declaration.is_none()
                    && !capture::bindings(cfg, capture::PARAMS).contains(&spelling(&base)))
        {
            callee = base;
        }
        let mut receiver = None;
        let mut delegate = false;
        let mut recovers = false;
        let name = if kind(&callee) == K::NameExpr {
            let name = spelling(&callee);
            if cfg.place(name.clone()).declaration.is_some()
                || cfg.context.captures.contains_key(&name)
                || site.is_some_and(|id| cfg.context.value_calls.contains(&id))
            {
                delegate = true;
                receiver = Some(expr(cfg, &callee));
            }
            name
        } else if kind(&callee) == K::SelectorOrTypeAssertExpr
            && let Some(field) = member(&callee)
        {
            if !site.is_some_and(|id| cfg.context.static_calls.contains(&id)) && !opens_file(cfg, n)
            {
                receiver = slot(&callee, 0).map(|base| expr(cfg, &base));
            }
            field
        } else {
            delegate = true;
            recovers = kind(&callee) == K::FuncLit && capture::recovers(&callee);
            receiver = Some(expr(cfg, &callee));
            String::new()
        };
        let mut args = vec![];
        let mut allocation = None;
        if let Some(list) = slot(n, 1) {
            for (i, arg) in children(&list).into_iter().enumerate() {
                if i == 0
                    && !delegate
                    && receiver.is_none()
                    && matches!(name.as_str(), "make" | "new")
                {
                    let ty = spelling(&arg);
                    allocation = Some(if name == "new" { format!("*{ty}") } else { ty });
                    continue;
                }
                let value = expr(cfg, &arg);
                if let Some(syntax) = cfg.local(&arg) {
                    args.push((
                        CfgArgument {
                            syntax,
                            name: None,
                            mode: Default::default(),
                        },
                        value,
                    ))
                }
            }
        }
        if !delegate
            && cfg
                .context
                .enclosing_functions
                .contains_key(capture::RECOVERY)
        {
            recovers = capture::bindings(cfg, capture::RECOVERY).contains(&spelling(&callee));
        }
        Some(Self {
            site: n.clone(),
            name,
            receiver,
            delegate,
            args,
            allocation,
            recovers,
        })
    }

    pub fn invoke(&self, cfg: &mut CfgBuilder<'_>) -> V {
        let n = &self.site;
        let args = self
            .args
            .iter()
            .map(|(info, v)| CallArgument {
                info: info.clone(),
                value: v.clone(),
                write: None,
            })
            .collect();
        if let Some(ty) = &self.allocation {
            return cfg.construct(n, ty.clone(), args);
        }
        if self.receiver.is_some()
            && self.name == "Close"
            && let Some(id) = cfg.local(n)
        {
            cfg.intrinsic_calls.insert(
                id,
                FunctionSummary {
                    releases: [Target::Receiver].into(),
                    ..Default::default()
                },
            );
        }
        if self.receiver.is_none() && slot(n, 0).is_some_and(|c| kind(&c) == K::NameExpr) {
            if self.name == "panic" {
                cfg.throw_value(n, self.args.first().map(|(_, v)| v.clone()));
                return V::Unknown;
            }
            if matches!(
                self.name.as_str(),
                "len" | "cap" | "recover" | "append" | "close"
            ) && let Some(id) = cfg.local(n)
            {
                let non_null = matches!(self.name.as_str(), "len" | "cap")
                    || self.name == "append" && self.args.len() > 1;
                cfg.intrinsic_calls.insert(
                    id,
                    FunctionSummary {
                        is_static: true,
                        no_throw: matches!(self.name.as_str(), "len" | "cap" | "recover"),
                        return_null: if non_null {
                            Nullness::NonNull
                        } else {
                            Nullness::Maybe
                        },
                        ..Default::default()
                    },
                );
            }
        }
        let callback = self.delegate.then(|| self.receiver.clone()).flatten();
        cfg.invoke_with_callback(
            n,
            self.receiver.clone(),
            self.name.clone(),
            args,
            callback,
            self.delegate,
        )
    }
}

fn opens_file(cfg: &CfgBuilder<'_>, n: &Node) -> bool {
    kind(n) == K::CallExpr
        && slot(n, 0).is_some_and(|c| {
            kind(&c) == K::SelectorOrTypeAssertExpr
                && matches!(
                    member(&c).as_deref(),
                    Some("Open" | "OpenFile" | "Create" | "CreateTemp")
                )
                && slot(&c, 0)
                    .is_some_and(|base| kind(&base) == K::NameExpr && spelling(&base) == "os")
        })
        && cfg.place("os".into()).declaration.is_none()
        && !capture::bindings(cfg, capture::PARAMS)
            .iter()
            .any(|name| name == "os")
}

/// File ownership starts only on the success arm of the (file, error)
/// result. Keep the error value live so subsequent guards select that arm.
pub(super) fn file_result(cfg: &mut CfgBuilder<'_>, call: &Node, target: &Node) -> Option<Vec<V>> {
    if !opens_file(cfg, call) {
        return None;
    }
    let result = expr(cfg, call);
    let err = cfg.value(call, Op::TupleElement("1".into()), [result]);
    let file = cfg.temporary("opened file".into());
    let ok = cfg.value(call, Op::Unary(Unary::IsNull), [err.clone()]);
    cfg.if_else(
        |c, y, n| c.branch_on(call, ok, y, n),
        |c| {
            if let Some(site) = c.local(target) {
                c.intrinsic_calls.insert(
                    site,
                    FunctionSummary {
                        returns_owned: true,
                        no_throw: true,
                        ..Default::default()
                    },
                );
            }
            let opened = c.construct(target, "*os.File".into(), vec![]);
            c.assign(target, file.clone(), opened);
        },
        |c| {
            c.emit(
                target,
                Inst::new(Op::Const(Constant::Null), []).bind(file.clone()),
            );
        },
    );
    Some(vec![V::Local(file), err])
}
