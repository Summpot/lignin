use super::expr::{declared_name, member_name, operand};
use super::*;
use lignin_sem::flow::Member;
use std::collections::BTreeSet;

pub(super) fn local_function(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    place: &lignin_sem::CfgPlace,
) -> Option<V> {
    let context = cfg.context.clone();
    let closure = match place.declaration {
        Some(id) => context.closures.get(&id)?,
        None => context.enclosing_functions.get(&place.name)?,
    };
    Some(cfg.capture(n, Some(closure.body), &closure.captures))
}

pub(super) fn capture(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let context = cfg.context.clone();
    if let Some(closure) = cfg.local(n).and_then(|id| context.closures.get(&id)) {
        cfg.capture(n, Some(closure.body), &closure.captures)
    } else {
        cfg.capture(n, None, &captures(n, None, &[]))
    }
}

pub(super) fn captures(
    n: &Node,
    sig: Option<&lignin_sem::ssa::FunctionSignature>,
    functions: &[(String, Node, Node)],
) -> Vec<lignin_sem::Capture> {
    use lignin_sem::{Capture, CaptureRoot};
    // When the declaration is available, a callee may itself be a delegate
    // parameter. A type qualifier is not a captured variable.
    let enclosing = enclosing_names(n);
    let mut used = BTreeMap::new();
    let mut work = vec![n];
    let mut seen = BTreeSet::new();
    while let Some(decl) = work.pop() {
        let start = decl.text_range().start();
        if !seen.insert(start) {
            continue;
        }
        for (name, usage) in free_names(decl) {
            if let Some((_, _, function)) = functions.iter().find(|(candidate, scope, _)| {
                let range = scope.text_range();
                *candidate == name && range.start() <= start && start < range.end()
            }) {
                work.push(function);
            } else {
                usage.record(&mut used, name);
            }
        }
    }
    used.into_iter()
        .map(|(name, usage)| {
            let local_only = enclosing
                .as_ref()
                .map_or(usage.direct_call, |names| !names.contains(&name));
            let mut writes = usage.writes;
            if usage.written {
                writes.insert(Vec::new());
            }
            let root = if name == "this" {
                CaptureRoot::Receiver
            } else if local_only
                && let Some(sig) = sig
                && let Some(field) = sig.fields.get(&name)
            {
                let (root, field) = if field.global {
                    (
                        CaptureRoot::Global,
                        Member::Static {
                            owner: sig.owner.clone(),
                            name,
                        },
                    )
                } else {
                    (CaptureRoot::Receiver, Member::Field(name))
                };
                writes = writes
                    .into_iter()
                    .map(|mut path| {
                        path.insert(0, field.clone());
                        path
                    })
                    .collect();
                root
            } else {
                CaptureRoot::Variable { name, local_only }
            };
            Capture { root, writes }
        })
        .collect()
}

fn enclosing_names(n: &Node) -> Option<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    let mut has_declaration = false;
    let mut ancestor = n.parent();
    while let Some(owner) = ancestor {
        ancestor = owner.parent();
        match kind(&owner) {
            K::MethodDecl
            | K::ConstructorDecl
            | K::OperatorDecl
            | K::ConversionDecl
            | K::LambdaExpr
            | K::AnonymousMethod
            | K::PropertyDecl
            | K::Accessor => {
                has_declaration = true;
                let mut stack = children(&owner);
                while let Some(part) = stack.pop() {
                    match kind(&part) {
                        K::ParamList
                        | K::ConditionalParams
                        | K::LambdaParams
                        | K::LambdaExprParams => {
                            names.extend(declared_name(&part));
                            stack.extend(children(&part));
                        }
                        K::Parameter | K::LambdaParam => names.extend(declared_name(&part)),
                        _ => {}
                    }
                }
                if let Some(accessor) = ast::Accessor::cast(owner)
                    && accessor
                        .name()
                        .is_ok_and(|t| matches!(t.text(text), "set" | "init" | "add" | "remove"))
                {
                    names.insert("value".into());
                }
            }
            // Outer lexical variables are not in the inner body's local ID space.
            K::Block => {
                let mut stack = children(&owner);
                while let Some(part) = stack.pop() {
                    match kind(&part) {
                        K::VarDecl | K::LocalDecl | K::Declarators | K::Variable | K::UsingStmt => {
                            stack.extend(children(&part))
                        }
                        K::VariableName => names.extend(declared_name(&part)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    // A detached block has no parameter list. A free name there may be a
    // parameter even when none of the block's local declarations match it.
    has_declaration.then_some(names)
}

#[derive(Clone, Default)]
struct Usage {
    direct_call: bool,
    written: bool,
    writes: BTreeSet<Vec<Member>>,
}

impl Usage {
    fn record(self, used: &mut BTreeMap<String, Self>, name: String) {
        use std::collections::btree_map::Entry;
        match used.entry(name) {
            Entry::Occupied(mut entry) => entry.get_mut().merge(self),
            Entry::Vacant(entry) => {
                entry.insert(self);
            }
        }
    }

    fn merge(&mut self, other: Self) {
        self.direct_call &= other.direct_call;
        self.written |= other.written;
        self.writes.extend(other.writes);
    }

    fn of(node: &Node) -> Self {
        let mut current = node.clone();
        let mut path = Vec::new();
        let mut usage = Usage::default();
        while let Some(p) = current.parent() {
            let first = current.parent_slot_index() == Some(0);
            match kind(&p) {
                K::MemberExpr if first => {
                    let Some(tail) = child(&p, K::MemberTail) else {
                        break;
                    };
                    path.push(Member::Field(member_name(&tail)));
                }
                K::IndexExpr if first => path.push(Member::AnyIndex),
                K::CallExpr if first => {
                    if let Some(method) = path.last_mut() {
                        // A method can mutate its receiver without assigning
                        // the variable that holds it.
                        *method = Member::Any;
                        usage.writes.insert(path);
                    } else {
                        usage.direct_call = true;
                    }
                    break;
                }
                K::TupleItem | K::ParenExpr | K::Unknown => {}
                _ if p.header().is_list() => {}
                _ => {
                    let written = match kind(&p) {
                        K::AssignmentExpr => first,
                        K::OutValue => true,
                        K::RefValue => token(&p, 0).as_deref() == Some("ref"),
                        K::UnaryExpr | K::UpdateExpr => matches!(
                            token(&p, usize::from(kind(&p) == K::UpdateExpr)).as_deref(),
                            Some("++" | "--" | "ref")
                        ),
                        _ => false,
                    };
                    if written {
                        if path.is_empty() {
                            usage.written = true;
                        } else {
                            usage.writes.insert(path);
                        }
                    }
                    break;
                }
            }
            current = p;
        }
        usage
    }
}

fn free_names(n: &Node) -> BTreeMap<String, Usage> {
    let mut used = BTreeMap::new();
    let modifiers = if kind(n) == K::AnonymousMethod { 0 } else { 1 };
    if let Some(group) = n.child_at_slot(modifiers, text)
        && group
            .children_with_tokens(text)
            .iter()
            .any(|e| matches!(e, SyntaxElement::Token(t) if K::from_raw(t.kind()) == K::KwStatic))
    {
        return used;
    }
    let mut bound = BTreeSet::new();
    let mut locals = Vec::new();
    let mut stack = children(n);
    while let Some(node) = stack.pop() {
        bound.extend(declared_name(&node));
        match kind(&node) {
            K::LocalFunction => {
                if let Some(name) = local_function_name(&node) {
                    locals.push((name, node));
                }
                continue;
            }
            K::LambdaExpr | K::AnonymousMethod => {
                for (name, usage) in free_names(&node) {
                    usage.record(&mut used, name);
                }
                continue;
            }
            K::Expr if matches!(token(&node, 0).as_deref(), Some("this" | "base")) => {
                Usage::of(&node).record(&mut used, "this".into());
            }
            K::CallExpr
                if operand(&node).is_some_and(|callee| {
                    kind(&callee) == K::NameExpr && spelling(&callee) == "nameof"
                }) =>
            {
                continue;
            }
            K::NameExpr => {
                if node.parent_slot_index() == Some(0)
                    && let Some(p) = node.parent()
                    && kind(&p) == K::AssignmentExpr
                    && p.parent().is_some_and(|item| kind(&item) == K::InitItem)
                {
                    continue;
                }
                Usage::of(&node).record(&mut used, spelling(&node));
            }
            _ => {}
        }
        stack.extend(children(&node));
    }
    // A nested declaration on its own does not execute. Follow references,
    // including forward calls, and visit each declaration at most once.
    while let Some(index) = locals.iter().position(|(name, _)| used.contains_key(name)) {
        let (name, function) = locals.swap_remove(index);
        bound.insert(name);
        for (name, usage) in free_names(&function) {
            usage.record(&mut used, name);
        }
    }
    used.retain(|name, _| !bound.contains(name));
    used
}
