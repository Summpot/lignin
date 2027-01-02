//! Python determines local names for an entire function, including assignments
//! after a use. A nonlocal declaration instead selects an enclosing cell.
use super::*;
use crate::{PythonBody, PythonDeclaration};
use lignin_sem::{Capture, CaptureRoot, Closure, flow::Member};

/// Walk only binding positions. A subscript or attribute write uses the base
/// object without introducing a local named after that object.
fn targets(n: &Node, mut visit: impl FnMut(Node)) {
    let mut pending = Vec::new();
    match kind(n) {
        K::AssignStmt => {
            if let [lhs, tail] = children(n).as_slice() {
                let mut fields = children(tail);
                fields.pop();
                pending.extend(fields.into_iter().filter(|x| kind(x) == K::ExprList));
                pending.push(lhs.clone());
            }
        }
        K::WithItem => pending.extend(children(n).get(1).cloned()),
        K::NamedExpr | K::ForStmt => pending.extend(children(n).into_iter().next()),
        _ => return,
    }
    while let Some(t) = pending.pop() {
        match kind(&t) {
            K::NameExpr | K::AttrExpr | K::SubscriptExpr => visit(t),
            _ => pending.extend(children(&t)),
        }
    }
}

/// Give each name one declaration throughout the code object, before entering
/// branches and protected scopes. Seed it from the entry slot if it rebinds
/// a parameter. This also keeps local slots separate from same-named fields.
pub(super) fn declare_locals(cfg: &mut CfgBuilder<'_>, root: &Node) {
    let mut pending = vec![root.clone()];
    let mut names = BTreeMap::new();
    let mut nonlocal = BTreeSet::new();
    while let Some(node) = pending.pop() {
        match kind(&node) {
            K::FuncDef | K::LambdaExpr | K::ClassDef => continue,
            K::NonlocalStmt | K::GlobalStmt => nonlocal.extend(tokens(&node)),
            _ => targets(&node, |t| {
                if kind(&t) == K::NameExpr {
                    names.entry(spelling(&t)).or_insert(t);
                }
            }),
        }
        pending.extend(children(&node).into_iter().rev());
    }
    for (name, node) in names {
        if !nonlocal.contains(&name) {
            let input = V::Local(cfg.place(name.clone()));
            let place = cfg.declare(&node, name);
            cfg.assign(root, place, input);
        }
    }
}

#[derive(Default)]
struct Scope {
    locals: BTreeSet<String>,
    nonlocal: BTreeSet<String>,
    names: BTreeSet<String>,
    writes: Vec<(String, Vec<Member>)>,
    calls: Vec<(String, Vec<Member>)>,
    functions: BTreeMap<String, usize>,
}

fn path(n: &Node) -> Option<(String, Vec<Member>)> {
    match kind(n) {
        K::NameExpr => Some((spelling(n), vec![])),
        K::AttrExpr | K::SubscriptExpr => {
            let parts = children(n);
            let [base, tail] = parts.as_slice() else {
                return None;
            };
            let (name, mut members) = path(base)?;
            members.push(if kind(n) == K::AttrExpr {
                Member::Field(spelling(tail).trim_start_matches('.').into())
            } else {
                Member::AnyIndex
            });
            Some((name, members))
        }
        _ => None,
    }
}

impl Scope {
    fn collect(body: &PythonBody<'_>) -> Self {
        let mut s = Self::default();
        for p in &body.info.signature.parameters {
            s.locals.insert(p.name.clone());
        }
        let mut global = BTreeSet::new();
        for (_, n) in body.nodes() {
            match kind(&n) {
                K::NonlocalStmt | K::GlobalStmt => {
                    let names = tokens(&n)
                        .into_iter()
                        .skip(1)
                        .filter(|x| lignin_sem::driver::identifier(x));
                    if kind(&n) == K::GlobalStmt {
                        global.extend(names);
                    } else {
                        s.nonlocal.extend(names);
                    }
                }
                K::NameExpr => {
                    s.names.insert(spelling(&n));
                }
                K::CallExpr => {
                    if let Some(p) = children(&n).first().and_then(path) {
                        s.calls.push(p);
                    }
                }
                _ => targets(&n, |target| {
                    if let Some((name, members)) = path(&target) {
                        if members.is_empty() {
                            s.locals.insert(name.clone());
                        }
                        s.writes.push((name, members));
                    }
                }),
            }
        }
        s.locals.retain(|name| !s.nonlocal.contains(name));
        s.locals.extend(global);
        s
    }
}

pub(super) fn attach(bodies: &mut [PythonBody<'_>], receivers: &mut [Option<String>]) {
    let ids: BTreeMap<_, _> = bodies.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut scopes: Vec<_> = bodies.iter().map(Scope::collect).collect();
    let mut parents = vec![None; bodies.len()];
    for (i, b) in bodies.iter().enumerate() {
        let Some(&parent) = b.parent.as_ref().and_then(|id| ids.get(id)) else {
            continue;
        };
        if matches!(b.declaration, PythonDeclaration::Function(_)) {
            if matches!(bodies[parent].declaration, PythonDeclaration::Module(_)) {
                continue;
            }
            scopes[parent]
                .functions
                .insert(b.info.signature.name.clone(), i);
        }
        parents[i] = Some(parent);
    }
    let mut visible = vec![BTreeMap::new(); bodies.len()];
    let mut available = vec![BTreeSet::new(); bodies.len()];
    for i in 0..bodies.len() {
        if let Some(p) = parents[i] {
            if receivers[i].is_none()
                && let Some(receiver) = &receivers[p]
                && !scopes[i].locals.contains(receiver)
            {
                receivers[i] = Some(receiver.clone());
            }
            visible[i] = visible[p].clone();
            available[i] = available[p].clone();
            available[i].extend(scopes[p].locals.iter().cloned());
        }
        visible[i].retain(|name, _| !scopes[i].locals.contains(name));
        visible[i].extend(scopes[i].functions.clone());
    }
    let mut closures = Vec::new();
    for i in 0..bodies.len() {
        let mut captures = BTreeMap::new();
        let mut seen = BTreeSet::new();
        let mut work = vec![i];
        let mut may_invoke = false;
        while let Some(j) = work.pop() {
            if !seen.insert(j) {
                continue;
            }
            let scope = &scopes[j];
            may_invoke |= !scope.calls.is_empty();
            for name in &scope.names {
                if let Some(&f) = visible[j].get(name) {
                    work.push(f);
                    continue;
                }
                let receiver = receivers[i].as_ref() == Some(name);
                if scope.locals.contains(name) || (!receiver && !available[i].contains(name)) {
                    continue;
                }
                let c = captures.entry(name.clone()).or_insert_with(|| Capture {
                    root: if receiver {
                        CaptureRoot::Receiver
                    } else {
                        CaptureRoot::Variable {
                            name: name.clone(),
                            local_only: false,
                        }
                    },
                    writes: Default::default(),
                    invokes: Default::default(),
                });
                for (root, members) in &scope.writes {
                    if root == name {
                        c.writes.insert(members.clone());
                    }
                }
                for (root, members) in &scope.calls {
                    if root == name {
                        c.invokes.insert(members.clone());
                    }
                }
            }
        }
        closures.push(Closure {
            body: bodies[i].id.boundary,
            captures: captures.into_values().collect(),
            may_invoke,
        });
    }
    for i in 0..bodies.len() {
        if let Some(p) = parents[i]
            && let Some(local) = bodies[p]
                .ast_ids
                .local_of(bodies[i].declaration.syntax().green().node)
        {
            bodies[p]
                .info
                .context
                .closures
                .insert(local, closures[i].clone());
        }
        let body = &mut bodies[i];
        let calls = body
            .nodes()
            .filter_map(|(id, n)| {
                if kind(&n) != K::CallExpr {
                    return None;
                }
                let name = child(&n, K::NameExpr).map(|x| spelling(&x))?;
                (scopes[i].locals.contains(&name) || available[i].contains(&name)).then_some(id)
            })
            .collect();
        body.info.context.value_calls = calls;
        for (name, &j) in &visible[i] {
            if scopes[i].names.contains(name) {
                body.info
                    .context
                    .enclosing_functions
                    .insert(name.clone(), closures[j].clone());
            }
        }
    }
}
