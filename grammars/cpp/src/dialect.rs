//! C++ extensions to the declarator, expression and statement lowering in C.
mod capture;
mod cleanup;
mod smart;

use crate::{
    CppLanguage,
    bodies::Body,
    cfg::{source::qualify, *},
};

impl Dialect for CppLanguage {
    const CPP: bool = true;
    fn wrapper(k: K) -> bool {
        k == K::InitDeclaratorValue
    }

    fn collect(project: &mut Project, file: FileId, n: &Node, scope: &str) -> Option<String> {
        match kind(n) {
            K::NamespaceDecl => {
                let mut path = Vec::new();
                for el in n.children_with_tokens(text) {
                    match el {
                        SyntaxElement::Token(t) if K::from_raw(t.kind()) == K::IDENT => {
                            path.push(t.text(text).to_owned())
                        }
                        SyntaxElement::Node(group) if group.header().is_list() => {
                            path.extend(
                                tokens(&group)
                                    .into_iter()
                                    .filter(|s| !matches!(s.as_str(), "::" | "inline")),
                            );
                        }
                        _ => {}
                    }
                }
                if path.is_empty() {
                    path.push(format!("<anonymous:{}>", file.0));
                    project
                        .imports
                        .entry((file, scope.into()))
                        .or_default()
                        .insert(qualify(scope, &path[0]));
                }
                let name = qualify(scope, &path.join("::"));
                project.namespaces.insert(name.clone());
                return Some(name);
            }
            K::UsingDecl if let Some(ns) = child(n, K::NamedType) => {
                project
                    .imports
                    .entry((file, scope.to_owned()))
                    .or_default()
                    .insert(spelling(&ns));
            }
            K::BaseSpecifier if let Some(base) = child(n, K::NamedType) => {
                project
                    .bases
                    .entry(scope.to_owned())
                    .or_default()
                    .push(spelling(&base));
            }
            _ => {}
        }
        None
    }
    fn qualifier(n: &Node) -> String {
        children(n)
            .iter()
            .filter(|c| kind(c) == K::QualifierPart)
            .filter_map(|c| token(c, 0))
            .collect::<Vec<_>>()
            .join("::")
    }
    fn is_function(n: &Node) -> bool {
        matches!(
            kind(n),
            K::ConstructorDecl | K::OperatorDecl | K::LambdaExpr
        )
    }
    fn signature(n: &Node, sig: &mut FunctionSignature) {
        match kind(n) {
            K::ConstructorDecl => {
                sig.constructor = token(n, 4).is_none();
                sig.name = token(n, 5).unwrap_or_default();
                if !sig.constructor {
                    sig.name.insert(0, '~');
                }
            }
            K::OperatorDecl => {
                sig.name = child(n, K::OperatorName)
                    .map(|name| spelling(&name))
                    .unwrap_or_default();
                if let Some(ty) = child(n, K::ResultType)
                    && let Some(base) = child(&ty, K::Type)
                {
                    sig.return_type = declared_type(&base_type(&base), &ty);
                }
            }
            _ => {}
        }
        if let Some(trailing) = child(n, K::TypeRef) {
            sig.return_type = spelling(&trailing);
        }
    }
    fn context(body: &Body<'_>, sig: &FunctionSignature, ctx: &mut CfgContext) {
        capture::context(body, sig, ctx);
    }

    fn local_import(n: &Node) -> Option<String> {
        if kind(n) != K::UsingDecl {
            return None;
        }
        child(n, K::NamedType).map(|name| spelling(&name))
    }

    fn range_loop(lower: &Lower, cfg: &mut CfgBuilder<'_>, n: &Node, body: &Node) -> bool {
        let Some(range) = child(n, K::RangeClause) else {
            return false;
        };
        let source = lower.eval(cfg, slot(&range, 3));
        let start = cfg.fallible(
            &range,
            Inst::new(
                Op::IterationStart {
                    asynchronous: false,
                    indexed: false,
                },
                [source],
            ),
        );
        let Some(start) = start else { return true };
        let site = range.clone();
        cfg.protect(Some(&range), move |c| {
            c.value(
                &site,
                Op::IterationEnd {
                    asynchronous: false,
                },
                [V::Result(start)],
            );
        });
        cfg.loop_body(
            n,
            false,
            |c, yes, no| {
                let test = c.fallible(
                    &range,
                    Inst::new(
                        Op::IterationNext {
                            asynchronous: false,
                        },
                        [V::Result(start)],
                    ),
                );
                c.branch_on(&range, test.map_or(V::Unknown, V::Result), yes, no);
            },
            |c| {
                let scope = c.scope();
                if let (Some(spec), Some(decl)) = (slot(&range, 0), slot(&range, 1))
                    && let Some(v) = variable(&decl)
                {
                    let ty = declared_type(&base_type(&spec), &decl);
                    let p = c.declare(&v, spelling(&v));
                    lower.types.borrow_mut().insert(p.clone(), ty.clone());
                    typed(
                        c,
                        &v,
                        Inst::new(Op::IterationValue, [V::Result(start)]).bind(p.clone()),
                        &ty,
                    );
                    Self::protect(c, &v, p, &ty);
                }
                lower.statement(c, body);
                c.leave_scope(scope);
            },
            |_| {},
        );
        true
    }
    fn condition(lower: &Lower, cfg: &mut CfgBuilder<'_>, n: &Node) -> Option<Node> {
        match kind(n) {
            K::ParenthesizedCondition => child(n, K::Condition),
            K::Condition => {
                if let Some(init) = slot(n, 0) {
                    lower.statement(cfg, &init);
                }
                slot(n, 1)
            }
            _ => None,
        }
    }
    fn pointer_test(n: &Node) -> bool {
        kind(n) == K::ConditionDecl
            && declarators(n)
                .iter()
                .any(|(_, _, ty)| pointer(ty) || ty == "auto" || Self::payload(ty).is_some())
    }
    fn statement(lower: &Lower, cfg: &mut CfgBuilder<'_>, n: &Node) {
        match kind(n) {
            K::TryStmt | K::Initializers => cleanup::try_statement(lower, cfg, n),
            K::ImmediateBlock | K::ExpansionStmt | K::MacroBlock => {
                if let Some(s) = children(n).last() {
                    lower.statement(cfg, s);
                }
            }
            _ => {}
        }
    }

    fn expression(lower: &Lower, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
        match kind(n) {
            K::Expr if spelling(n) == "this" => cfg.value(n, Op::Receiver, []),
            K::ScopeExpr => cfg.value(
                n,
                Op::Copy,
                [V::Local(
                    cfg.place(spelling(n).trim_start_matches("::").into()),
                )],
            ),
            K::ParenthesizedCondition | K::Condition => {
                let test = Self::condition(lower, cfg, n);
                lower.eval(cfg, test)
            }
            K::ConditionDecl => lower.declaration(cfg, n),
            K::LambdaExpr => capture::create(lower, cfg, n),
            K::ThrowExpr => {
                let value = slot(n, 1).map(|v| lower.expr(cfg, &v));
                cfg.throw_value(n, value);
                V::Unknown
            }
            K::NewExpr => {
                if let Some(placement) = slot(n, 2) {
                    lower.arguments(cfg, &placement);
                }
                let ty = child(n, K::Type).map(|t| base_type(&t)).unwrap_or_default();
                for dim in children(n)
                    .into_iter()
                    .filter(|c| kind(c) == K::ArraySuffix)
                {
                    lower.eval(cfg, children(&dim).pop());
                }
                let args = slot(n, 6)
                    .map(|v| lower.arguments(cfg, &v))
                    .unwrap_or_default();
                let v = cfg.construct(n, ty.clone(), args);
                typed(cfg, n, Inst::new(Op::Copy, [v]), &format!("{ty}*"))
            }
            K::DeleteExpr => {
                let v = lower.eval(cfg, slot(n, 3));
                cfg.value(
                    n,
                    Op::Cleanup {
                        asynchronous: false,
                    },
                    [v],
                )
            }
            K::AssignListExpr => lower.assignment(cfg, n),
            K::ConstructExpr => {
                let ty = slot(n, 0).map(|c| spelling(&c)).unwrap_or_default();
                Self::initialize(lower, cfg, n, &ty, slot(n, 1).as_ref())
            }
            K::InstantiationExpr => lower.eval(cfg, slot(n, 0)),
            K::GreaterExpr | K::RightShiftExpr | K::ThreeWayExpr => {
                let lhs = lower.eval(cfg, slot(n, 0));
                let rhs = lower.eval(
                    cfg,
                    slot(n, 2).or_else(|| slot(n, 1).and_then(|t| slot(&t, 2))),
                );
                let op = match kind(n) {
                    K::GreaterExpr => Binary::Gt,
                    K::RightShiftExpr => Binary::Shr,
                    _ => Binary::Other,
                };
                cfg.value(n, Op::Binary(op), [lhs, rhs])
            }
            K::BuiltinCast | K::ExplicitCast => {
                let ty = Self::expression_type(n);
                let v = children(n)
                    .last()
                    .map_or(V::Unknown, |v| lower.expected(cfg, v, pointer(&ty)));
                cfg.value(
                    n,
                    Op::Cast {
                        ty,
                        safe: token(n, 0).as_deref() == Some("dynamic_cast"),
                    },
                    [v],
                )
            }
            _ => V::Unknown,
        }
    }

    fn expression_type(n: &Node) -> String {
        match kind(n) {
            K::NewExpr => child(n, K::Type).map(|t| format!("{}*", base_type(&t))),
            K::ExplicitCast => child(n, K::TypeRef).map(|t| spelling(&t)),
            K::BuiltinCast => child(n, K::PrimitiveType).map(|t| spelling(&t)),
            K::ConstructExpr => slot(n, 0).map(|t| spelling(&t)),
            _ => None,
        }
        .unwrap_or_default()
    }

    fn payload(ty: &str) -> Option<&str> {
        smart::payload(ty)
    }
    fn call_type(lower: &Lower, cfg: &CfgBuilder<'_>, callee: &Node) -> String {
        smart::result_type(lower, cfg, callee)
    }
    fn special_call(
        lower: &Lower,
        cfg: &mut CfgBuilder<'_>,
        n: &Node,
        callee: &Node,
        list: &Node,
    ) -> Option<V> {
        if cfg
            .local(n)
            .is_some_and(|site| cfg.context.operations.member_calls.contains(&site))
        {
            let receiver = lower.expr(cfg, callee);
            let args = lower.arguments(cfg, list);
            return Some(cfg.invoke(n, Some(receiver), "operator()".into(), args));
        }
        smart::invoke(lower, cfg, n, callee, list)
    }

    fn initialize(
        lower: &Lower,
        cfg: &mut CfgBuilder<'_>,
        item: &Node,
        ty: &str,
        init: Option<&Node>,
    ) -> V {
        if Self::payload(ty).is_some() {
            return smart::initialize(lower, cfg, item, ty, init);
        }
        if !scalar(ty)
            && !pointer(ty)
            && !ty.ends_with('&')
            && init.is_none_or(|v| matches!(kind(v), K::CallArgs | K::InitList))
        {
            let args = init.map(|v| lower.arguments(cfg, v)).unwrap_or_default();
            return cfg.construct(item, ty.into(), args);
        }
        init.map_or(V::Uninitialized, |v| lower.expected(cfg, v, pointer(ty)))
    }

    fn protect(cfg: &mut CfgBuilder<'_>, item: &Node, place: CfgPlace, ty: &str) {
        if scalar(ty) || pointer(ty) || ty.ends_with('&') {
            return;
        }
        let site = item.clone();
        // Registration happens after construction. A failed initialization
        // unwinds only earlier objects. Read the current slot after resets.
        cfg.protect(Some(item), move |c| {
            c.value(
                &site,
                Op::Cleanup {
                    asynchronous: false,
                },
                [V::Local(place.clone())],
            );
        });
    }
}
