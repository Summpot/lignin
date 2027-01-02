//! Lexical cells are captured at creation and invalidated only by invocations.
//! Resolve block-scoped bindings at the use site, including uses in child bodies.
use super::*;
use lignin_base::TextRange;
use lignin_sem::{Capture, CaptureRoot, Closure, flow::Member};

fn path(n: &Node) -> Option<(String, Vec<Member>)> {
    match kind(n) {
        K::NameExpr => Some((spelling(n), vec![])),
        K::Expr if spelling(n) == "this" => Some(("this".into(), vec![])),
        K::ParenExpr => path(&first(n)?),
        K::MemberExpr | K::IndexExpr | K::OptionalExpr => {
            let (root, mut path) = path(&slot(n, 0)?)?;
            let tail = slot(n, 1)?;
            if let Some(name) = child(&tail, K::PropertyName) {
                path.push(Member::Field(spelling(&name)));
            } else if kind(&tail) == K::IndexTail || child(&tail, K::IndexTail).is_some() {
                path.push(Member::AnyIndex);
            }
            Some((root, path))
        }
        _ => None,
    }
}

#[derive(Default, Clone)]
struct Usage {
    writes: BTreeSet<Vec<Member>>,
    invokes: BTreeSet<Vec<Member>>,
}

#[derive(Default)]
struct Scope {
    bindings: BTreeMap<String, Vec<TextRange>>,
    free: BTreeMap<String, Usage>,
    functions: BTreeMap<String, usize>,
    // Direct calls to immutable function-valued bindings have a precise
    // target even though the same function can also be passed as a value.
    direct: BTreeMap<LocalNodeIndex, usize>,
    calls: BTreeSet<LocalNodeIndex>,
    may_invoke: bool,
}

impl Scope {
    fn contains(&self, name: &str, n: &Node) -> bool {
        self.bindings
            .get(name)
            .is_some_and(|spans| spans.iter().any(|s| s.contains(n.text_range().start())))
    }

    fn collect(body: &Body<'_>) -> Self {
        let mut scope = Scope::default();
        for p in &body.info.signature.parameters {
            scope
                .bindings
                .entry(p.name.clone())
                .or_default()
                .push(body.syntax.text_range());
        }
        for (_, n) in body.nodes().filter(|(_, n)| kind(n) == K::BindingName) {
            let mut range = body.syntax.text_range();
            for p in std::iter::successors(n.parent(), Node::parent) {
                match kind(&p) {
                    K::VarBindings if has_token(&p, "var") => break,
                    K::Block | K::CatchClause | K::ForStmt | K::SwitchStmt => {
                        range = p.text_range();
                        break;
                    }
                    _ => {}
                }
            }
            scope.bindings.entry(spelling(&n)).or_default().push(range);
        }
        for (site, n) in body.nodes() {
            let (subject, write, invoke) = match kind(&n) {
                K::CallExpr | K::OptionalExpr
                    if kind(&n) == K::CallExpr
                        || slot(&n, 1).is_some_and(|t| child(&t, K::CallArgs).is_some()) =>
                {
                    scope.may_invoke = true;
                    (first(&n), false, true)
                }
                K::AssignmentExpr | K::UpdateExpr => (first(&n), true, false),
                K::UnaryExpr if matches!(token(&n, 0).as_deref(), Some("++" | "--")) => {
                    (first(&n), true, false)
                }
                K::NameExpr | K::Expr => (Some(n.clone()), false, false),
                _ => continue,
            };
            let Some((name, members)) = subject.as_ref().and_then(path) else {
                continue;
            };
            if scope.contains(&name, &n) {
                if invoke && members.is_empty() {
                    scope.calls.insert(site);
                }
                continue;
            }
            let usage = scope.free.entry(name).or_default();
            if write {
                usage.writes.insert(members);
            } else if invoke {
                usage.invokes.insert(members);
            }
        }
        scope
    }
}

pub(super) fn attach(bodies: &mut [Body<'_>]) {
    let ids: BTreeMap<_, _> = bodies.iter().enumerate().map(|(i, b)| (b.id, i)).collect();
    let mut scopes: Vec<_> = bodies.iter().map(Scope::collect).collect();
    let mut parents = vec![None; bodies.len()];
    let mut available = vec![BTreeSet::new(); bodies.len()];
    let mut visible = vec![BTreeMap::new(); bodies.len()];
    let mut constants = vec![BTreeMap::new(); bodies.len()];
    for (i, b) in bodies.iter().enumerate() {
        let Some(&p) = b.parent.as_ref().and_then(|id| ids.get(id)) else {
            continue;
        };
        parents[i] = Some(p);
        if matches!(b.declaration, Declaration::Function(_)) {
            scopes[p].functions.insert(b.info.signature.name.clone(), i);
        } else if matches!(
            b.declaration,
            Declaration::Arrow(_) | Declaration::FunctionExpression(_)
        ) && let Some(binding) = enclosing(b.declaration.syntax(), K::ConstBinding)
            && let Some(name) = bound_name(&binding)
            && name == b.info.signature.name
            && let Some(spans) = scopes[p].bindings.get(&name)
            && spans.len() == 1
        {
            constants[p].insert(name, (spans[0], i));
        }
    }
    for (i, b) in bodies.iter().enumerate() {
        if !constants[i].is_empty() {
            for (site, call) in b.nodes().filter(|(_, n)| kind(n) == K::CallExpr) {
                if let Some(callee) = first(&call).filter(|c| kind(c) == K::NameExpr)
                    && let Some(&(span, target)) = constants[i].get(&spelling(&callee))
                    && span.contains(call.text_range().start())
                {
                    scopes[i].direct.insert(site, target);
                }
            }
        }
        if let Some(p) = parents[i] {
            let decl = b.declaration.syntax();
            if !matches!(bodies[p].declaration, Declaration::Module(_)) {
                visible[i] = visible[p].clone();
            }
            available[i] = available[p].clone();
            for name in scopes[p]
                .bindings
                .keys()
                .filter(|s| scopes[p].contains(s, decl))
            {
                available[i].insert(name.clone());
                visible[i].remove(name);
                // A captured const function remains the same callable even
                // in a sibling body. This also handles recursive arrows.
                if let Some((_, target)) = constants[p].get(name) {
                    visible[i].insert(name.clone(), *target);
                }
            }
            if matches!(b.declaration, Declaration::Arrow(_)) {
                available[i].insert("this".into());
            } else {
                available[i].remove("this");
            }
        }
        visible[i].extend(scopes[i].functions.clone());
        if let Declaration::FunctionExpression(f) = &b.declaration
            && let Some(name) = f.name()
        {
            visible[i].insert(name.text(text).into(), i);
        }
    }
    // A named local can invoke a sibling, including in recursive cycles.
    // Forward its effects to the outer cells, stopping at shadowing bindings.
    let closures: Vec<_> = (0..bodies.len())
        .map(|i| {
            let mut captures = BTreeMap::<String, Usage>::new();
            let mut seen = BTreeSet::new();
            let mut work = vec![i];
            let mut may_invoke = false;
            while let Some(j) = work.pop() {
                if !seen.insert(j) {
                    continue;
                }
                may_invoke |= scopes[j].may_invoke;
                work.extend(scopes[j].direct.values().copied());
                for (name, usage) in &scopes[j].free {
                    if let Some(&k) = visible[j].get(name) {
                        if !usage.invokes.is_empty() {
                            work.push(k);
                        }
                    } else if available[i].contains(name) {
                        let entry = captures.entry(name.clone()).or_default();
                        entry.writes.extend(usage.writes.iter().cloned());
                        entry.invokes.extend(usage.invokes.iter().cloned());
                    }
                }
            }
            Closure {
                body: bodies[i].id.boundary,
                may_invoke,
                captures: captures
                    .into_iter()
                    .map(|(name, u)| Capture {
                        root: if name == "this" {
                            CaptureRoot::Receiver
                        } else {
                            CaptureRoot::Variable {
                                name,
                                local_only: false,
                            }
                        },
                        writes: u.writes,
                        invokes: u.invokes,
                    })
                    .collect(),
            }
        })
        .collect();
    for i in 0..bodies.len() {
        if let Some(p) = parents[i]
            && let Some(site) = bodies[p]
                .ast_ids
                .local_of(bodies[i].declaration.syntax().green().node)
        {
            bodies[p]
                .info
                .context
                .closures
                .insert(site, closures[i].clone());
        }
        let context = &mut bodies[i].info.context;
        for (&site, &child) in &scopes[i].direct {
            context.closures.insert(site, closures[child].clone());
        }
        context.value_calls = std::mem::take(&mut scopes[i].calls);
        for (name, &j) in &visible[i] {
            if scopes[i].free.contains_key(name) {
                context
                    .enclosing_functions
                    .insert(name.clone(), closures[j].clone());
            }
        }
        for (index, c) in closures[i].captures.iter().enumerate() {
            if let CaptureRoot::Variable { name, .. } = &c.root {
                context.captures.insert(
                    name.clone(),
                    lignin_sem::cfg::CapturedSlot { index, ty: None },
                );
            }
        }
    }
}
