//! Evaluate operands left to right without using a native stack frame per
//! operator, call or member. A conditional chain has a shared null exit.
//! Parentheses and arguments start independent chains.
use super::*;

enum Receiver {
    None,
    Member,
    Delegate,
}

enum Step {
    Evaluate(Node),
    Unary(Node, Unary),
    Binary(Node, Node, Node),
    Chain(Node),
    FinishChain(Node),
    Present(Node),
    Callback(Node, String),
    MethodGroup(Node),
    Member(Node, Node),
    Index(Node, usize),
    Invoke {
        site: Node,
        first_argument: usize,
        name: String,
        receiver: Receiver,
        callback: Option<V>,
    },
    Argument(ast::Argument),
    Pass(CfgArgument),
}

#[derive(Default)]
struct Evaluation {
    work: Vec<Step>,
    values: Vec<V>,
    arguments: Vec<CallArgument>,
    exits: Vec<Option<Id>>,
}

pub(in crate::cfg) fn expression(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    contextual_expression(cfg, n, None)
}

pub(in crate::cfg) fn contextual_expression(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    target: Option<&str>,
) -> V {
    let mut evaluator = Evaluation::default();
    evaluator.evaluate(cfg, n.clone(), target);
    evaluator.run(cfg);
    debug_assert_eq!(evaluator.values.len(), 1);
    evaluator.pop()
}

pub(in crate::cfg) fn arguments(
    cfg: &mut CfgBuilder<'_>,
    args: &ast::CallArgs,
) -> Vec<CallArgument> {
    let mut evaluator = Evaluation::default();
    evaluator.schedule_arguments(args);
    evaluator.run(cfg);
    evaluator.arguments
}

impl Evaluation {
    fn pop(&mut self) -> V {
        self.values.pop().expect("evaluated operand")
    }

    fn run(&mut self, cfg: &mut CfgBuilder<'_>) {
        while let Some(step) = self.work.pop() {
            let value = match step {
                Step::Evaluate(node) => {
                    self.evaluate(cfg, node, None);
                    continue;
                }
                Step::Unary(n, op) => cfg.value(&n, Op::Unary(op), [self.pop()]),
                Step::Binary(n, a, b) => {
                    let right = self.pop();
                    binary_value(cfg, &n, &a, &b, self.pop(), right)
                }
                Step::Chain(n) => {
                    self.chain(cfg, n);
                    continue;
                }
                Step::FinishChain(n) => {
                    let Some(null) = self.exits.pop().expect("active access chain") else {
                        continue;
                    };
                    let slot = cfg.temporary(String::new());
                    let done = cfg.node(None);
                    cfg.assign(&n, slot.clone(), self.pop());
                    cfg.jump(done);
                    cfg.resume(null);
                    let absent = cfg.value(&n, Op::Const(Constant::Null), []);
                    cfg.assign(&n, slot.clone(), absent);
                    cfg.join(done);
                    cfg.value(&n, Op::Copy, [V::Local(slot)])
                }
                Step::Present(base) => {
                    let value = self.values.last().expect("evaluated receiver").clone();
                    let null = *self
                        .exits
                        .last_mut()
                        .unwrap()
                        .get_or_insert_with(|| cfg.node(None));
                    let present = cfg.node(None);
                    let test = cfg.value(&base, Op::Unary(Unary::Present), [value]);
                    cfg.branch_on(&base, test, present, null);
                    cfg.resume(present);
                    continue;
                }
                Step::Callback(callee, name) => cfg.callback_target(&callee, self.pop(), &name),
                Step::MethodGroup(n) => cfg.method_group(&n, Some(self.pop())),
                Step::Member(n, tail) => {
                    let addr = cfg.value(&n, Op::FieldAddr(member_name(&tail)), [self.pop()]);
                    fallible(cfg, &n, Op::Load, [addr])
                }
                Step::Index(n, count) => {
                    let inputs = self.values.split_off(self.values.len() - count - 1);
                    let addr = cfg.value(&n, Op::IndexAddr, inputs);
                    fallible(cfg, &n, Op::Load, [addr])
                }
                Step::Invoke {
                    site,
                    first_argument,
                    name,
                    receiver,
                    callback,
                } => {
                    let is_delegate = matches!(receiver, Receiver::Delegate);
                    let receiver = (!matches!(receiver, Receiver::None)).then(|| self.pop());
                    let args = self.arguments.split_off(first_argument);
                    cfg.invoke_with_callback(&site, receiver, name, args, callback, is_delegate)
                }
                Step::Argument(arg) => {
                    self.argument(cfg, arg);
                    continue;
                }
                Step::Pass(info) => {
                    let value = self.pop();
                    self.arguments.push(CallArgument {
                        info,
                        value,
                        write: None,
                    });
                    continue;
                }
            };
            self.values.push(value);
        }
    }

    fn evaluate(&mut self, cfg: &mut CfgBuilder<'_>, mut n: Node, mut target: Option<&str>) {
        if cfg.current.is_none() {
            cfg.omit(&n);
            self.values.push(V::Unknown);
            return;
        }
        loop {
            match kind(&n) {
                K::ParenExpr if let Some(inner) = unparen(&n) => n = inner,
                K::UnaryExpr | K::UpdateExpr => {
                    let post = kind(&n) == K::UpdateExpr;
                    let op = token(&n, usize::from(post)).unwrap_or_default();
                    let unary = match op.as_str() {
                        "ref" | "++" | "--" => break,
                        "!" if post => None,
                        "!" => Some(Unary::Not),
                        "-" => Some(Unary::Neg),
                        "~" => Some(Unary::Complement),
                        "+" => None,
                        _ => Some(Unary::Other),
                    };
                    let Some(inner) = operand(&n) else {
                        self.values.push(V::Unknown);
                        return;
                    };
                    if let Some(op) = unary {
                        self.work.push(Step::Unary(n, op));
                        target = None;
                    }
                    n = inner;
                }
                k if operators::candidate(k) => {
                    let parts = children(&n);
                    let [a, b] = parts.as_slice() else {
                        self.values.push(V::Unknown);
                        return;
                    };
                    self.work.push(Step::Binary(n, a.clone(), b.clone()));
                    self.work.push(Step::Evaluate(b.clone()));
                    n = a.clone();
                    target = None;
                }
                K::CallExpr | K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
                    self.exits.push(None);
                    self.work.push(Step::FinishChain(n.clone()));
                    self.work.push(Step::Chain(n));
                    return;
                }
                _ => break,
            }
        }
        self.values.push(core_expression(cfg, &n, target));
    }

    fn chain(&mut self, cfg: &mut CfgBuilder<'_>, n: Node) {
        match kind(&n) {
            K::CallExpr => self.call(cfg, n),
            K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
                let parts = children(&n);
                let [lhs, tail] = parts.as_slice() else {
                    self.values.push(V::Unknown);
                    return;
                };
                match method_group(cfg, &n) {
                    Some(true) => {
                        self.values.push(cfg.method_group(&n, None));
                        return;
                    }
                    Some(false) => self.work.push(Step::MethodGroup(n.clone())),
                    None => {
                        if let Some(indices) = index_values(tail) {
                            self.work.push(Step::Index(n.clone(), indices.len()));
                            self.work
                                .extend(indices.into_iter().rev().map(Step::Evaluate));
                        } else {
                            self.work.push(Step::Member(n.clone(), tail.clone()));
                        }
                    }
                }
                self.receiver(cfg, &n, lhs);
            }
            _ => self.work.push(Step::Evaluate(n)),
        }
    }

    fn receiver(&mut self, cfg: &mut CfgBuilder<'_>, member: &Node, base: &Node) {
        if let Some(ty) = static_owner(cfg, member, base) {
            self.values.push(cfg.value(base, Op::TypeReference(ty), []));
            return;
        }
        if kind(member) == K::ConditionalAccessExpr {
            self.work.push(Step::Present(base.clone()));
        }
        self.work.push(Step::Chain(base.clone()));
    }

    fn call(&mut self, cfg: &mut CfgBuilder<'_>, n: Node) {
        let site = cfg.local(&n);
        if site.is_some_and(|id| cfg.context.conditional_calls.get(&id) == Some(&false)) {
            cfg.omit(&n);
            self.values.push(V::Unknown);
            return;
        }
        let call = ast::CallExpr::cast(n.clone()).unwrap();
        let (Ok(callee), Ok(args)) = (call.lhs(), call.op()) else {
            self.values.push(V::Unknown);
            return;
        };
        let mut callee = syntax(callee);
        if kind(&callee) == K::InstantiationExpr
            && let Some(base) = operand(&callee)
        {
            callee = base;
        }
        if matches!(kind(&callee), K::MemberExpr | K::ConditionalAccessExpr)
            && let [base, tail] = children(&callee).as_slice()
            && (kind(tail) == K::MemberTail || child(tail, K::MemberTail).is_some())
        {
            let name = member_name(tail);
            if let Some(id) = site
                && matches!(name.as_str(), "IsNullOrEmpty" | "IsNullOrWhiteSpace")
                && base.token_at_slot(0, text).is_some_and(|t| {
                    K::from_raw(t.kind()) == K::BUILTIN && t.text(text) == "string"
                })
                && args.items().flatten().count() == 1
            {
                use lignin_sem::flow::{Conditional, FunctionSummary, Nullness, Target};
                cfg.intrinsic_calls.insert(
                    id,
                    FunctionSummary {
                        is_static: true,
                        no_throw: true,
                        return_null: Nullness::NonNull,
                        conditions: [Conditional {
                            condition: Target::Result,
                            truth: false,
                            subject: Target::Argument(0),
                            nullness: Nullness::NonNull,
                        }]
                        .into(),
                        ..Default::default()
                    },
                );
            }

            if site.is_some_and(|id| cfg.context.static_calls.contains(&id)) {
                self.invoke(n, &args, name, Receiver::None, None);
            } else {
                // Unresolved Invoke may dispatch a delegate. A declared method
                // of that name on an ordinary receiver takes precedence.
                let receiver = if name == "Invoke"
                    && !site.is_some_and(|id| cfg.context.operations.member_calls.contains(&id))
                {
                    Receiver::Delegate
                } else {
                    Receiver::Member
                };
                self.invoke(n, &args, name.clone(), receiver, None);
                self.work.push(Step::Callback(callee.clone(), name));
                self.receiver(cfg, &callee, base);
            }
        } else if kind(&callee) == K::NameExpr {
            let name = spelling(&callee);
            if name == "nameof" {
                self.values.push(cfg.value(
                    &n,
                    Op::Const(Constant::Text(spelling(args.syntax()))),
                    [],
                ));
                return;
            }
            let place = cfg.place(name.clone());
            let callback = local_function(cfg, &callee, &place);
            if callback.is_none()
                && (place.declaration.is_some()
                    || cfg.context.captures.contains_key(&name)
                    || site.is_some_and(|id| cfg.context.value_calls.contains(&id)))
            {
                self.invoke(n, &args, "Invoke".into(), Receiver::Delegate, None);
                self.work.push(Step::Evaluate(callee));
            } else {
                self.invoke(n, &args, name, Receiver::None, callback);
            }
        } else {
            self.invoke(n, &args, String::new(), Receiver::Delegate, None);
            self.work.push(Step::Chain(callee));
        }
    }

    fn invoke(
        &mut self,
        site: Node,
        args: &ast::CallArgs,
        name: String,
        receiver: Receiver,
        callback: Option<V>,
    ) {
        self.work.push(Step::Invoke {
            site,
            first_argument: self.arguments.len(),
            name,
            receiver,
            callback,
        });
        self.schedule_arguments(args);
    }

    fn schedule_arguments(&mut self, args: &ast::CallArgs) {
        let start = self.work.len();
        self.work.extend(args.items().flatten().map(Step::Argument));
        self.work[start..].reverse();
    }

    fn argument(&mut self, cfg: &mut CfgBuilder<'_>, arg: ast::Argument) {
        let Some(site) = cfg.local(arg.syntax()) else {
            return;
        };
        let Ok(value) = arg.value() else {
            return;
        };
        let value = value.syntax();
        let mode = match kind(value) {
            K::OutValue => ArgumentMode::Out,
            K::RefValue if token(value, 0).as_deref() == Some("in") => ArgumentMode::In,
            K::RefValue => ArgumentMode::Ref,
            _ => ArgumentMode::Value,
        };
        let expr = if mode == ArgumentMode::Value {
            value.clone()
        } else {
            let Some(inner) = operand(value) else {
                return;
            };
            inner
        };
        let write = if matches!(mode, ArgumentMode::Out | ArgumentMode::Ref) {
            location(cfg, &expr)
        } else {
            None
        };
        let name = arg
            .label()
            .and_then(|label| label.name().ok())
            .map(|t| t.text(text).to_owned());

        let info = CfgArgument {
            syntax: site,
            name,
            mode,
        };
        if mode == ArgumentMode::Out || write.is_some() {
            let value = match &write {
                Some(dest) if mode != ArgumentMode::Out => read(cfg, &expr, dest),
                _ => V::Uninitialized,
            };
            self.arguments.push(CallArgument { info, value, write });
        } else {
            self.work.push(Step::Pass(info));
            self.work.push(Step::Evaluate(expr));
        }
    }
}

fn binary_value(cfg: &mut CfgBuilder<'_>, n: &Node, a: &Node, b: &Node, l: V, r: V) -> V {
    if let Some(site) = cfg.local(n)
        && let Some(bound) = cfg.context.operations.operators.get(&site)
        && let (Some(left), Some(right)) = (cfg.local(a), cfg.local(b))
    {
        let name = bound.name.clone();
        let arguments = [(left, l), (right, r)]
            .into_iter()
            .map(|(syntax, value)| CallArgument {
                info: CfgArgument {
                    syntax,
                    name: None,
                    mode: ArgumentMode::Value,
                },
                value,
                write: None,
            })
            .collect();
        return cfg.invoke(n, None, name, arguments);
    }
    let op = match kind(n) {
        K::GreaterEqualExpr => Binary::Ge,
        K::UnsignedShiftExpr => Binary::UnsignedShr,
        K::RightShiftExpr => Binary::Shr,
        _ => binary(token(n, 1).as_deref().unwrap_or_default()),
    };
    if matches!(op, Binary::Div | Binary::Rem) {
        fallible(cfg, n, Op::Binary(op), [l, r])
    } else if matches!(
        op,
        Binary::Eq | Binary::Ne | Binary::Lt | Binary::Le | Binary::Gt | Binary::Ge
    ) {
        let mut test = Inst::new(Op::Binary(op), [l, r]);
        test.ty = Some("bool".into());
        cfg.emit(n, test).map_or(V::Unknown, V::Result)
    } else {
        cfg.value(n, Op::Binary(op), [l, r])
    }
}
