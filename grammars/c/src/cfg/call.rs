use super::*;

fn intrinsic(name: &str, arity: usize) -> Option<FunctionSummary> {
    let mut summary = FunctionSummary {
        is_static: true,
        no_throw: true,
        ..Default::default()
    };
    match (name, arity) {
        ("malloc", 1) | ("calloc" | "realloc" | "fopen", 2) => summary.returns_owned = true,
        ("free" | "fclose", 1) => {
            summary.releases.insert(Target::Argument(0));
        }
        ("abort", 0) | ("exit" | "_Exit", 1) => summary.never_returns = true,
        _ => return None,
    }
    Some(summary)
}

impl Lower {
    pub(crate) fn arguments(&self, cfg: &mut CfgBuilder<'_>, list: &Node) -> Vec<CallArgument> {
        children(list)
            .into_iter()
            .filter_map(|arg| {
                let expected = self.expected_type(cfg, &arg).unwrap_or_default();
                let mode = parameter_mode(expected);
                let value = self.expected(cfg, &arg, pointer(expected));
                let write = if mode == ArgumentMode::Ref {
                    if expected.ends_with('&') {
                        self.location(cfg, &arg)
                    } else if kind(&arg) == K::UnaryExpr
                        && token(&arg, 0).as_deref() == Some("&")
                        && let Some(base) = slot(&arg, 1).map(unwrap)
                        && kind(&base) == K::NameExpr
                    {
                        self.location(cfg, &base)
                    } else if kind(&arg) == K::NameExpr
                        && let Some(out) = self.outputs.get(&cfg.place(spelling(&arg)))
                    {
                        Some(Destination::Local(out.clone()))
                    } else {
                        Some(Destination::Reference(value.clone()))
                    }
                } else {
                    None
                };
                Some(CallArgument {
                    info: CfgArgument {
                        syntax: cfg.local(&arg)?,
                        name: None,
                        mode,
                    },
                    value,
                    write,
                })
            })
            .collect()
    }

    pub(super) fn call(&self, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
        let (Some(callee), Some(list)) = (slot(n, 0), slot(n, 1)) else {
            return V::Unknown;
        };
        let callee = unwrap(callee);
        if let Some(v) = Language::special_call(self, cfg, n, &callee, &list) {
            return v;
        }
        let site = cfg.local(n);
        let mut delegate = false;
        let mut receiver = None;
        let name = if kind(&callee) == K::NameExpr {
            let name = spelling(&callee);
            if cfg.place(name.clone()).declaration.is_some()
                || cfg.context.captures.contains_key(&name)
                || site.is_some_and(|id| cfg.context.value_calls.contains(&id))
            {
                delegate = true;
                receiver = Some(self.expr(cfg, &callee));
            }
            name
        } else if let Some((base, op, name)) = member(&callee) {
            if !site.is_some_and(|id| cfg.context.static_calls.contains(&id)) {
                if op == "::" {
                    receiver = Some(cfg.value(&base, Op::TypeReference(spelling(&base)), []));
                } else if !Language::CPP
                    || site.is_some_and(|id| cfg.context.value_calls.contains(&id))
                {
                    receiver = Some(self.expr(cfg, &callee));
                    delegate = true;
                } else {
                    receiver = Some(self.expr(cfg, &base));
                }
            }
            name
        } else {
            delegate = true;
            // (*fp)(x) invokes fp itself, without loading a second pointer.
            let function =
                if kind(&callee) == K::UnaryExpr && token(&callee, 0).as_deref() == Some("*") {
                    slot(&callee, 1).unwrap_or(callee)
                } else {
                    callee
                };
            receiver = Some(self.expr(cfg, &function));
            String::new()
        };
        let args = self.arguments(cfg, &list);
        let mut resized = None;
        if receiver.is_none()
            && let Some(site) = site
            && let Some(summary) = intrinsic(&name, args.len())
        {
            cfg.intrinsic_calls.insert(site, summary);
            if name == "realloc" {
                resized = Some(args[0].value.clone())
            }
        }
        let result = if Language::CPP {
            let callback = if delegate { receiver.clone() } else { None };
            cfg.invoke_with_callback(n, receiver, name, args, callback, delegate)
        } else {
            // C calls have no language-level exception continuation.
            let mut inputs = Vec::from_iter(receiver);
            let mut writes = Vec::new();
            let arguments = args
                .into_iter()
                .enumerate()
                .map(|(i, arg)| {
                    if let Some(dest) = arg.write {
                        writes.push((i, dest));
                    }
                    inputs.push(arg.value);
                    arg.info
                })
                .collect();
            let op = Op::Call {
                name,
                receiver: delegate,
                is_delegate: delegate,
                arguments,
            };
            let call = cfg.value(n, op, inputs);
            let result = cfg.value(n, Op::CallResult, [call.clone()]);
            for (i, dest) in writes {
                let v = cfg.value(n, Op::WriteBack(i), [call.clone()]);
                self.write(cfg, n, dest, v);
            }
            result
        };
        // Failure leaves the original allocation owned by the caller.
        if let Some(old) = resized {
            let ok = cfg.value(n, Op::Unary(Unary::Present), [result.clone()]);
            cfg.if_else(
                |c, y, no| c.branch_on(n, ok, y, no),
                |c| {
                    c.value(
                        n,
                        Op::Cleanup {
                            asynchronous: false,
                        },
                        [old],
                    );
                },
                |_| {},
            );
        }
        result
    }
}
