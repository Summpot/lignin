use super::*;
use lignin_sem::{Capture, CaptureRoot, Closure, cfg::CapturedSlot, flow::Member};

/// Capture defaults apply only to odr-used outer variables. Explicit
/// captures override the default independently for each lexical cell.
#[derive(Default)]
struct Captures {
    default: Option<bool>,
    by_ref: BTreeMap<String, bool>,
    inputs: BTreeMap<String, Capture>,
    calls: bool,
    outer: BTreeSet<String>,
}

fn parts(n: &Node) -> Vec<Node> {
    child(n, K::Captures)
        .map(|cs| children(&cs))
        .unwrap_or_default()
}

fn name(n: &Node) -> Option<String> {
    n.children_with_tokens(text)
        .into_iter()
        .find_map(|el| match el {
            SyntaxElement::Token(t) if matches!(K::from_raw(t.kind()), K::IDENT | K::KwThis) => {
                Some(t.text(text).to_owned())
            }
            _ => None,
        })
}

impl Captures {
    fn collect(n: &Node, sig: Option<&FunctionSignature>) -> Self {
        let mut env = Self::default();
        for p in std::iter::successors(n.parent(), Node::parent) {
            if matches!(
                kind(&p),
                K::FuncDecl
                    | K::ConstructorDecl
                    | K::OperatorDecl
                    | K::LambdaExpr
                    | K::IndirectFuncDecl
            ) {
                env.outer
                    .extend(source::parameters(&p).into_iter().map(|p| p.name));
                env.outer.extend(parts(&p).iter().filter_map(name));
            }
        }
        for item in parts(n) {
            let by_ref = token(&item, 0).as_deref() == Some("&");
            if let Some(name) = name(&item) {
                env.by_ref.insert(name.clone(), by_ref);
                env.outer.insert(name.clone());
                env.input(&name, false);
            } else {
                env.default = Some(by_ref);
            }
        }
        let mut bound = source::parameters(n).into_iter().map(|p| p.name).collect();
        if let Some(block) = child(n, K::Block) {
            env.visit(&block, &mut bound, sig);
        }
        env
    }

    fn input(&mut self, name: &str, local_only: bool) -> &mut Capture {
        self.inputs
            .entry(name.to_owned())
            .or_insert_with(|| Capture {
                root: if name == "this" {
                    CaptureRoot::Receiver
                } else {
                    CaptureRoot::Variable {
                        name: name.into(),
                        local_only,
                    }
                },
                writes: Default::default(),
                invokes: Default::default(),
            })
    }

    fn visit(&mut self, n: &Node, bound: &mut BTreeSet<String>, sig: Option<&FunctionSignature>) {
        let mut inner;
        let bound = if matches!(
            kind(n),
            K::Block | K::ForStmt | K::IfStmt | K::LambdaExpr | K::CatchClause
        ) {
            inner = bound.clone();
            if kind(n) == K::LambdaExpr {
                inner.extend(source::parameters(n).into_iter().map(|p| p.name));
            }
            &mut inner
        } else {
            bound
        };
        match kind(n) {
            K::Type | K::TypeRef | K::TypeQuery | K::RecordBody => return,
            K::Variable => {
                bound.insert(spelling(n));
            }
            K::CallExpr => self.calls = true,
            K::NameExpr | K::Expr => {
                let mut name = spelling(n);
                if bound.contains(&name) || matches!(name.as_str(), "NULL" | "nullptr") {
                    return;
                }
                let mut path = vec![];
                if !self.outer.contains(&name) && sig.is_some_and(|s| s.fields.contains_key(&name))
                {
                    path.push(Member::Field(name));
                    name = "this".into();
                }
                let Some(by_ref) = self.by_ref.get(&name).copied().or(self.default) else {
                    return;
                };
                let local_only = !self.outer.contains(&name);
                let capture = self.input(&name, local_only);
                let mut current = n.clone();
                let mut indirect = false;
                while let Some(parent) = current.parent() {
                    let lhs = current.parent_slot_index() == Some(0);
                    match kind(&parent) {
                        K::MemberExpr if lhs => {
                            let Some((_, op, field)) = member(&parent) else {
                                break;
                            };
                            indirect |= op == "->";
                            path.push(Member::Field(field));
                        }
                        K::IndexExpr if lhs => {
                            indirect = true;
                            path.push(Member::AnyIndex);
                        }
                        K::UnaryExpr if token(&parent, 0).as_deref() == Some("*") => {
                            indirect = true;
                            path.push(Member::Field("*".into()));
                        }
                        K::CallExpr if lhs => {
                            capture.invokes.insert(path);
                            break;
                        }
                        K::AssignmentExpr | K::AssignListExpr | K::UpdateExpr if lhs => {
                            if by_ref || indirect {
                                capture.writes.insert(path);
                            }
                            break;
                        }
                        K::UnaryExpr
                            if matches!(token(&parent, 0).as_deref(), Some("++" | "--")) =>
                        {
                            if by_ref || indirect {
                                capture.writes.insert(path);
                            }
                            break;
                        }
                        K::ExprList | K::ParenExpr | K::Unknown => {}
                        _ => break,
                    }
                    current = parent;
                }
                return;
            }
            _ => {}
        }
        for c in children(n) {
            self.visit(&c, bound, sig);
        }
    }
}

pub(super) fn context(body: &Body<'_>, sig: &FunctionSignature, ctx: &mut CfgContext) {
    for (site, id, decl) in &body.nested {
        if kind(decl) != K::LambdaExpr {
            continue;
        }
        let env = Captures::collect(decl, Some(sig));
        ctx.closures.insert(
            *site,
            Closure {
                body: *id,
                captures: env.inputs.into_values().collect(),
                may_invoke: env.calls,
            },
        );
    }
    let decl = body.declaration.syntax();
    if kind(decl) == K::LambdaExpr {
        for (index, (name, _)) in Captures::collect(decl, Some(sig))
            .inputs
            .into_iter()
            .enumerate()
        {
            ctx.captures.insert(name, CapturedSlot { index, ty: None });
        }
    }
}

pub(super) fn create(lower: &Lower, cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let scope = cfg.scope();
    // Init-captures are evaluated by the enclosing function.
    for item in parts(n) {
        if let (Some(name), Some(init)) = (name(&item), children(&item).pop()) {
            let v = lower.expr(cfg, &init);
            let p = cfg.declare(&item, name);
            cfg.assign(&item, p, v);
        }
    }
    let context = cfg.context.clone();
    let v = if let Some(c) = cfg.local(n).and_then(|i| context.closures.get(&i)) {
        cfg.capture(n, Some(c.body), &c.captures, c.may_invoke)
    } else {
        let env = Captures::collect(n, None);
        cfg.capture(
            n,
            None,
            &env.inputs.into_values().collect::<Vec<_>>(),
            env.calls,
        )
    };
    cfg.leave_scope(scope);
    v
}
