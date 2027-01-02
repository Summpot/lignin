//! Lexical free variables and the paths changed by invoking a closure.
use super::*;
use lignin_sem::{Capture, CaptureRoot, flow::Member};

fn names(pattern: &Node, out: &mut BTreeSet<String>) {
    match kind(pattern) {
        K::BindingPattern | K::PatternField if child(pattern, K::Pattern).is_none() => {
            out.extend(control::binding_name(pattern))
        }
        K::NamedParam => out.extend(token(pattern, 1)),
        K::ReceiverParam => {
            out.insert("self".into());
        }
        K::Type | K::Attribute => {}
        _ => {
            for c in children(pattern) {
                names(&c, out)
            }
        }
    }
}

#[derive(Default)]
struct Uses {
    free: BTreeMap<String, Capture>,
    calls: bool,
    moved: bool,
}

impl Uses {
    fn path(
        &mut self,
        n: &Node,
        locals: &BTreeSet<String>,
        members: &mut Vec<Member>,
        write: bool,
        call: bool,
    ) {
        match kind(n) {
            K::NameExpr => {
                let name = spelling(n);
                if locals.contains(&name) || name == "None" {
                    return;
                }
                let c = self.free.entry(name.clone()).or_insert_with(|| Capture {
                    root: if name == "self" {
                        CaptureRoot::Receiver
                    } else {
                        CaptureRoot::Variable {
                            name,
                            local_only: true,
                        }
                    },
                    writes: Default::default(),
                    invokes: Default::default(),
                });
                let path = members.iter().rev().cloned().collect::<Vec<_>>();
                if write && !self.moved {
                    c.writes.insert(path.clone());
                }
                if call {
                    c.invokes.insert(path);
                }
            }
            K::FieldExpr | K::IndexExpr => {
                if kind(n) == K::IndexExpr {
                    if let Some(i) = slot(n, 1) {
                        self.visit(&i, &mut locals.clone())
                    }
                    members.push(Member::AnyIndex);
                } else {
                    members.push(Member::Field(field(n).unwrap_or_default()));
                }
                if let Some(v) = slot(n, 0) {
                    self.path(&v, locals, members, write, call)
                }
            }
            K::UnaryExpr | K::BorrowExpr => {
                if let Some(e) = children(n).last() {
                    self.path(e, locals, members, write, call)
                }
            }
            _ => self.visit(n, &mut locals.clone()),
        }
    }

    fn visit(&mut self, n: &Node, locals: &mut BTreeSet<String>) {
        match kind(n) {
            K::FunctionItem | K::PathExpr | K::MacroCall | K::Type | K::Pattern | K::Attribute => {}
            K::Block | K::MatchArm | K::ClosureExpr | K::ForExpr | K::WhileExpr | K::IfExpr => {
                let mut scope = locals.clone();
                for c in children(n) {
                    match kind(&c) {
                        K::Pattern | K::ClosureParams => names(&c, &mut scope),
                        _ => self.visit(&c, &mut scope),
                    }
                }
            }
            K::LetStmt | K::LetExpr => {
                for c in children(n) {
                    self.visit(&c, locals)
                }
                if let Some(p) = slot(n, 1) {
                    names(&p, locals)
                }
            }
            K::AssignmentExpr | K::ShiftAssignExpr | K::CallExpr | K::BorrowExpr => {
                let call = kind(n) == K::CallExpr;
                self.calls |= call;
                let write = !call && (kind(n) != K::BorrowExpr || token(n, 2).is_some());
                for (i, c) in children(n).iter().enumerate() {
                    if i == 0 {
                        self.path(c, locals, &mut Vec::new(), write, call)
                    } else {
                        self.visit(c, locals)
                    }
                }
            }
            K::NameExpr => self.path(n, locals, &mut Vec::new(), false, false),
            _ => {
                for c in children(n) {
                    self.visit(&c, locals)
                }
            }
        }
    }
}

fn function(body: BoundaryId) -> Closure {
    Closure {
        body,
        captures: Vec::new(),
        may_invoke: false,
    }
}

pub(crate) fn context(body: &RustBody<'_>) -> CfgContext {
    let mut ctx = CfgContext::default();
    let mut params = BTreeSet::new();
    for ancestor in std::iter::successors(Some(body.declaration.syntax().clone()), Node::parent) {
        match kind(&ancestor) {
            K::FunctionItem | K::ClosureExpr => {
                if let Some(p) = child(
                    &ancestor,
                    if kind(&ancestor) == K::FunctionItem {
                        K::ParamList
                    } else {
                        K::ClosureParams
                    },
                ) {
                    names(&p, &mut params)
                }
                if kind(&ancestor) == K::FunctionItem {
                    break;
                }
            }
            K::Block => {
                for stmt in children(&ancestor) {
                    if stmt.text_range().start() >= body.syntax.text_range().start() {
                        break;
                    }
                    if kind(&stmt) == K::LetStmt
                        && let Some(p) = slot(&stmt, 1)
                    {
                        names(&p, &mut params)
                    }
                }
            }
            _ => {}
        }
    }
    for (name, id) in &body.functions {
        ctx.enclosing_functions.insert(name.clone(), function(*id));
    }
    for (site, id, decl) in &body.nested {
        let mut closure = function(*id);
        if let RustDeclaration::Closure(c) = decl {
            let mut uses = Uses {
                moved: token(c.syntax(), 1).is_some(),
                ..Default::default()
            };
            uses.visit(c.syntax(), &mut BTreeSet::new());
            for (name, mut capture) in uses.free {
                if let CaptureRoot::Variable { local_only, .. } = &mut capture.root {
                    *local_only = !params.contains(&name);
                    if *local_only && body.functions.contains_key(&name) {
                        continue;
                    }
                }
                closure.captures.push(capture)
            }
            closure.may_invoke = uses.calls;
        }
        ctx.closures.insert(*site, closure);
    }
    for (site, n) in body.nodes() {
        if kind(&n) == K::CallExpr
            && let Some(f) = slot(&n, 0)
            && kind(&f) == K::NameExpr
            && params.contains(&spelling(&f))
        {
            ctx.value_calls.insert(site);
        }
    }
    ctx
}
