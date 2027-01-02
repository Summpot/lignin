//! Lexical inputs of Java lambdas. A captured reference is effectively
//! final, but its fields and array elements can still be mutated.
use super::*;
use lignin_sem::{Capture, CaptureRoot, Closure, flow::Member, ssa::FunctionSignature};

pub(super) fn lambda(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let context = cfg.context.clone();
    if let Some(closure) = cfg.local(n).and_then(|id| context.closures.get(&id)) {
        cfg.capture(n, Some(closure.body), &closure.captures, closure.may_invoke)
    } else {
        let (inputs, calls) = captures(n, None);
        cfg.capture(n, None, &inputs, calls)
    }
}

pub(super) fn closures(
    body: &crate::JavaBody<'_>,
    sig: &FunctionSignature,
) -> lignin_sem::CfgContext {
    let mut context = lignin_sem::CfgContext::default();
    for (site, id, decl) in &body.closures {
        let (captures, may_invoke) = captures(decl, Some(sig));
        context.closures.insert(
            *site,
            Closure {
                body: *id,
                captures,
                may_invoke,
            },
        );
    }
    context
}

fn captures(decl: &Node, sig: Option<&FunctionSignature>) -> (Vec<Capture>, bool) {
    let mut used = BTreeMap::new();
    let mut bound = BTreeSet::new();
    let mut calls = false;
    let mut work = vec![decl.clone()];
    while let Some(n) = work.pop() {
        match kind(&n) {
            K::LambdaExpr => {
                bound.extend(source::parameters(&n).into_iter().map(|p| p.name));
                work.extend(child(&n, K::LambdaTail));
                continue;
            }
            K::Variable => bound.extend(token(&n, 0)),
            K::CatchClause => bound.extend(token(&n, 5)),
            K::Pattern => bound.extend(token(&n, 2)),
            K::ClassBody => continue,
            K::CallExpr | K::NewExpr => calls = true,
            K::Expr | K::NameExpr => {
                let name = if kind(&n) == K::Expr {
                    "this".into()
                } else {
                    spelling(&n)
                };
                if n.parent().is_some_and(|p| kind(&p) == K::CallExpr) {
                    continue;
                }
                let entry = used.entry(name).or_insert_with(Vec::new);
                entry.push(n);
                continue;
            }
            _ => {}
        }
        work.extend(children(&n));
    }
    let mut enclosing = BTreeSet::new();
    for parent in std::iter::successors(decl.parent(), Node::parent) {
        match kind(&parent) {
            K::MethodDecl | K::ConstructorDecl | K::LambdaExpr | K::RecordDecl => {
                enclosing.extend(source::parameters(&parent).into_iter().map(|p| p.name))
            }
            K::CatchClause => enclosing.extend(token(&parent, 5)),
            K::Block | K::ForStmt | K::TryStmt => {
                let mut pending = children(&parent);
                while let Some(v) = pending.pop() {
                    match kind(&v) {
                        K::Declaration | K::Resources => pending.extend(children(&v)),
                        K::TypedDecl | K::LocalDecl => {
                            enclosing.extend(variables(&v).into_iter().map(|(_, name, _)| name))
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let mut captures = Vec::new();
    for (name, uses) in used {
        if bound.contains(&name) {
            continue;
        }
        let mut prefix = Vec::new();
        let root = if name == "this" {
            CaptureRoot::Receiver
        } else if !enclosing.contains(&name)
            && let Some(sig) = sig
            && let Some(field) = sig.fields.get(&name)
        {
            if field.global {
                prefix.push(Member::Static {
                    owner: sig.owner.clone(),
                    name,
                });
                CaptureRoot::Global
            } else {
                prefix.push(Member::Field(name));
                CaptureRoot::Receiver
            }
        } else {
            CaptureRoot::Variable {
                local_only: sig.is_some() && !enclosing.contains(&name),
                name,
            }
        };
        let mut capture = Capture {
            root,
            writes: BTreeSet::new(),
            invokes: BTreeSet::new(),
        };
        for n in uses {
            usage(n, prefix.clone(), &mut capture)
        }
        captures.push(capture);
    }
    (captures, calls)
}

fn usage(mut current: Node, mut path: Vec<Member>, capture: &mut Capture) {
    while let Some(parent) = current.parent() {
        let lhs = current.parent_slot_index() == Some(0);
        match kind(&parent) {
            K::MemberExpr if lhs => {
                let Some(name) = child(&parent, K::MemberTail).and_then(|t| token(&t, 2)) else {
                    break;
                };
                path.push(Member::Field(name));
            }
            K::IndexExpr if lhs => path.push(Member::AnyIndex),
            K::ParenExpr | K::Unknown => {}
            K::Arguments => {
                capture.invokes.insert(path);
                break;
            }
            K::CallExpr if lhs => {
                path.pop();
                capture.invokes.insert(path.clone());
                path.push(Member::Any);
                capture.writes.insert(path);
                break;
            }
            K::AssignmentExpr if lhs => {
                capture.writes.insert(path);
                break;
            }
            K::UpdateExpr | K::UnaryExpr
                if matches!(
                    token(&parent, usize::from(kind(&parent) == K::UpdateExpr)).as_deref(),
                    Some("++" | "--")
                ) =>
            {
                capture.writes.insert(path);
                break;
            }
            _ => break,
        }
        current = parent;
    }
}
