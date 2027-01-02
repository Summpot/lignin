//! Lexical inputs for detached blocks and closure creation sites.
use super::*;
use lignin_sem::{
    Capture, CaptureRoot, CfgContext, Closure,
    flow::Member,
    ssa::{FunctionSignature, Parameter},
};

fn variable(name: String, local_only: bool) -> Capture {
    Capture {
        root: CaptureRoot::Variable { name, local_only },
        writes: BTreeSet::new(),
        invokes: BTreeSet::new(),
    }
}

// A detached Block has no declaration parent. Model the implicit entry and
// naked-return reads as lexical environments, just like literal captures.
// These keys cannot collide with Go identifiers.
pub(super) const RECEIVER: &str = "$receiver";
pub(super) const POINTER_RECEIVER: &str = "$pointer_receiver";
pub(super) const PARAMS: &str = "$parameters";
pub(super) const RECOVERY: &str = "$recovery";
pub(super) fn results(cfg: &CfgBuilder<'_>) -> Vec<(String, String)> {
    cfg.context
        .enclosing_functions
        .iter()
        .filter_map(|(key, group)| {
            let (_, ty) = key.strip_prefix("$result:")?.split_once(':')?;
            let CaptureRoot::Variable { name, .. } = &group.captures.first()?.root else {
                return None;
            };
            Some((name.clone(), ty.to_owned()))
        })
        .collect()
}
pub(super) fn bindings(cfg: &CfgBuilder<'_>, key: &str) -> Vec<String> {
    cfg.context
        .enclosing_functions
        .get(key)
        .into_iter()
        .flat_map(|c| &c.captures)
        .filter_map(|c| match &c.root {
            CaptureRoot::Variable { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn context(
    b: &crate::GoBody<'_>,
    sig: &FunctionSignature,
    receiver: Option<&Parameter>,
    results: &[Parameter],
    recovery: impl Fn(&str) -> bool,
) -> CfgContext {
    let mut ctx = CfgContext::default();
    let mut outer = BTreeSet::new();
    for (key, params) in [
        (PARAMS, sig.parameters.as_slice()),
        (
            if receiver.is_some_and(|p| p.ty.starts_with('*')) {
                POINTER_RECEIVER
            } else {
                RECEIVER
            },
            receiver.map_or(&[][..], std::slice::from_ref),
        ),
    ] {
        let captures: Vec<_> = params
            .iter()
            .filter(|p| !p.name.is_empty())
            .map(|p| {
                outer.insert(p.name.clone());
                variable(p.name.clone(), false)
            })
            .collect();
        if !captures.is_empty() {
            ctx.enclosing_functions.insert(
                key.into(),
                Closure {
                    body: b.id.boundary,
                    captures,
                    may_invoke: false,
                },
            );
        }
    }
    // Named results are lexical cells initialized by the implicit zero
    // initializer for their declared type before the first statement.
    for (index, p) in results.iter().enumerate() {
        outer.insert(p.name.clone());
        ctx.enclosing_functions.insert(
            format!("$result:{index:010}:{}", p.ty),
            Closure {
                body: b.id.boundary,
                captures: vec![variable(p.name.clone(), false)],
                may_invoke: false,
            },
        );
    }
    let mut ancestor = b.declaration.syntax().parent();
    while let Some(node) = ancestor {
        if matches!(kind(&node), K::FuncDecl | K::FuncLit) {
            outer.extend(formals(&node));
        }
        ancestor = node.parent();
    }
    for (site, id, decl) in &b.closures {
        let mut free = Free::default();
        free.visit(decl, &mut BTreeSet::new());
        let captures = free
            .uses
            .into_iter()
            .map(|(name, mut c)| {
                if let CaptureRoot::Variable { local_only, .. } = &mut c.root {
                    *local_only = !outer.contains(&name);
                }
                c
            })
            .collect();
        ctx.closures.insert(
            *site,
            Closure {
                body: *id,
                captures,
                may_invoke: free.may_invoke,
            },
        );
    }
    for (site, n) in b.nodes() {
        if kind(&n) == K::DeferStmt
            && let Some(callee) = slot(&n, 1).and_then(|call| slot(&call, 0))
            && matches!(kind(&callee), K::NameExpr | K::SelectorOrTypeAssertExpr)
            && recovery(&spelling(&callee))
        {
            ctx.enclosing_functions
                .entry(RECOVERY.into())
                .or_insert_with(|| Closure {
                    body: b.id.boundary,
                    captures: vec![],
                    may_invoke: true,
                })
                .captures
                .push(variable(spelling(&callee), false));
        }
        if kind(&n) == K::CallExpr
            && let Some(base) = slot(&n, 0)
            && kind(&base) == K::NameExpr
        {
            let name = spelling(&base);
            if sig.parameters.iter().any(|p| p.name == name) || sig.fields.contains_key(&name) {
                ctx.value_calls.insert(site);
            }
        }
    }
    ctx
}

fn formals(n: &Node) -> impl Iterator<Item = String> {
    children(n)
        .into_iter()
        .filter(|p| kind(p) == K::NamedParamList)
        .flat_map(|p| source::parameters(Some(p)))
        .map(|p| p.name)
}

#[derive(Default)]
struct Free {
    uses: BTreeMap<String, Capture>,
    may_invoke: bool,
}

fn path(n: &Node) -> Option<(String, Vec<Member>)> {
    let n = unwrap_expr(n.clone());
    if kind(&n) == K::NameExpr {
        return Some((spelling(&n), vec![]));
    }
    let part = match kind(&n) {
        K::SelectorOrTypeAssertExpr => Member::Field(token(&slot(&n, 1)?, 1)?),
        K::IndexOrTypeArgsExpr => Member::AnyIndex,
        K::DerefExpr => Member::Field("*".into()),
        _ => return None,
    };
    let (name, mut fields) = path(&slot(&n, usize::from(kind(&n) == K::DerefExpr))?)?;
    fields.push(part);
    Some((name, fields))
}

impl Free {
    fn record(&mut self, n: &Node, bound: &BTreeSet<String>, invoke: bool) {
        if let Some((name, fields)) = path(n)
            && name != "_"
            && !bound.contains(&name)
        {
            let c = self
                .uses
                .entry(name.clone())
                .or_insert_with(|| variable(name, true));
            if invoke {
                c.invokes.insert(fields);
            } else {
                c.writes.insert(fields);
            }
        }
    }
    fn visit(&mut self, n: &Node, bound: &mut BTreeSet<String>) {
        let mut scope;
        let bound = if matches!(
            kind(n),
            K::FuncLit
                | K::Block
                | K::IfStmt
                | K::SwitchStmt
                | K::CaseClause
                | K::CommClause
                | K::ForStmt
        ) {
            scope = bound.clone();
            &mut scope
        } else {
            bound
        };
        match kind(n) {
            K::FuncLit => bound.extend(formals(n)),
            K::VarSpec | K::ConstSpec => {
                if let Some(rhs) = child(n, K::ExprList) {
                    self.visit(&rhs, bound)
                }
                bound.extend(names(n));
                return;
            }
            K::AssignStmt | K::HeaderAssignStmt => {
                let a = assignment(n);
                for rhs in a.rhs {
                    self.visit(&rhs, bound)
                }
                for lhs in a.lhs {
                    if a.op == ":=" {
                        bound.insert(spelling(&lhs));
                    } else {
                        self.record(&lhs, bound, false);
                        self.visit(&lhs, bound)
                    }
                }
                return;
            }
            K::CallExpr => {
                self.may_invoke = true;
                if let Some(callee) = slot(n, 0) {
                    self.record(&callee, bound, true)
                }
            }
            K::NameExpr => {
                let name = spelling(n);
                if !bound.contains(&name) && name != "_" {
                    self.uses
                        .entry(name.clone())
                        .or_insert_with(|| variable(name, true));
                }
            }
            _ => {}
        }
        for c in children(n) {
            self.visit(&c, bound)
        }
    }
}

pub(super) fn recovers(decl: &Node) -> bool {
    let mut stack = children(decl);
    while let Some(n) = stack.pop() {
        if kind(&n) == K::CallExpr && slot(&n, 0).is_some_and(|c| spelling(&c) == "recover") {
            return true;
        }
        if !matches!(kind(&n), K::FuncLit | K::GoStmt | K::DeferStmt) {
            stack.extend(children(&n))
        }
    }
    false
}
