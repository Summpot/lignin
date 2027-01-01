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
    Some(cfg.capture(n, Some(closure.body), &closure.captures, closure.may_invoke))
}

pub(super) fn capture(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let context = cfg.context.clone();
    if let Some(closure) = cfg.local(n).and_then(|id| context.closures.get(&id)) {
        cfg.capture(n, Some(closure.body), &closure.captures, closure.may_invoke)
    } else {
        let (captures, may_invoke) = captures(n, None, &[]);
        cfg.capture(n, None, &captures, may_invoke)
    }
}

pub(super) fn captures(
    n: &Node,
    sig: Option<&lignin_sem::ssa::FunctionSignature>,
    functions: &[(String, Node, Node)],
) -> (Vec<lignin_sem::Capture>, bool) {
    use lignin_sem::{Capture, CaptureRoot};
    // When the declaration is available, a callee may itself be a delegate
    // parameter. A type qualifier is not a captured variable.
    let enclosing = enclosing_names(n);
    let mut used = BTreeMap::new();
    let mut may_invoke = false;
    let mut work = vec![n];
    let mut seen = BTreeSet::new();
    while let Some(decl) = work.pop() {
        let start = decl.text_range().start();
        if !seen.insert(start) {
            continue;
        }
        for (name, usage) in free_names(decl, &mut may_invoke) {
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
    let captures = used
        .into_iter()
        .map(|(name, usage)| {
            let local_only = enclosing
                .as_ref()
                .map_or(usage.direct_call, |names| !names.contains(&name));
            let mut writes = usage.writes;
            let mut invokes = usage.invokes;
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
                let prefix = |mut path: Vec<Member>| {
                    path.insert(0, field.clone());
                    path
                };
                writes = writes.into_iter().map(prefix).collect();
                invokes = invokes.into_iter().map(prefix).collect();
                root
            } else {
                CaptureRoot::Variable { name, local_only }
            };
            Capture {
                root,
                writes,
                invokes,
            }
        })
        .collect();
    (captures, may_invoke)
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
    invokes: BTreeSet<Vec<Member>>,
}

fn selection(tail: &Node) -> Member {
    let inner = child(tail, K::IndexTail);
    let tail = inner.as_ref().unwrap_or(tail);
    if kind(tail) != K::IndexTail {
        return Member::Field(member_name(tail));
    }
    let indices = children(tail)
        .into_iter()
        .map(|arg| {
            let value = ast::Argument::cast(arg)?.value().ok()?;
            (kind(value.syntax()) == K::LiteralExpr).then(|| expr::literal(value.syntax()))
        })
        .collect::<Option<Vec<_>>>();
    indices.map_or(Member::AnyIndex, Member::Index)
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
        self.invokes.extend(other.invokes);
    }

    fn of(node: &Node) -> Self {
        let mut current = node.clone();
        let mut path = Vec::new();
        let mut usage = Usage::default();
        while let Some(p) = current.parent() {
            let first = current.parent_slot_index() == Some(0);
            match kind(&p) {
                K::MemberExpr | K::ConditionalAccessExpr | K::IndexExpr if first => {
                    let Some(tail) = children(&p).pop() else {
                        break;
                    };
                    path.push(selection(&tail));
                }
                K::CallExpr if first => {
                    if matches!(path.last(), Some(Member::Field(name)) if name == "Invoke") {
                        path.pop();
                    } else if let Some(Member::Field(_)) = path.last() {
                        // A method can mutate its receiver without assigning
                        // the variable that holds it.
                        let mut receiver = path[..path.len() - 1].to_vec();
                        receiver.push(Member::Any);
                        usage.writes.insert(receiver);
                    } else if path.is_empty() {
                        usage.direct_call = true;
                    }
                    usage.invokes.insert(path);
                    break;
                }
                K::Argument => {
                    usage.invokes.insert(path);
                    break;
                }
                K::TupleItem | K::ParenExpr | K::Deconstruction | K::Unknown => {}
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

/// Detached bodies have no callee summaries. Resolve only the component
/// selected by the invocation, walking back through local initializers.
fn sources(n: &Node, path: &[Member], out: &mut Vec<(String, Vec<Member>)>) {
    match kind(n) {
        K::NameExpr => out.push((spelling(n), path.to_vec())),
        K::MemberExpr | K::IndexExpr | K::ConditionalAccessExpr => {
            if let [base, tail] = children(n).as_slice() {
                let mut selected = vec![selection(tail)];
                selected.extend_from_slice(path);
                sources(base, &selected, out);
            }
        }
        K::ConditionalExpr => {
            if let [_, tail] = children(n).as_slice() {
                for arm in children(tail) {
                    sources(&arm, path, out);
                }
            }
        }
        K::CoalesceExpr | K::AddExpr => {
            for value in children(n) {
                sources(&value, path, out);
            }
        }
        K::ParenExpr => {
            let items: Vec<_> = tuple::named_items(n).collect();
            if let [(_, value)] = items.as_slice() {
                sources(value, path, out);
            } else if let Some((Member::Field(name), rest)) = path.split_first() {
                for (i, (label, value)) in items.iter().enumerate() {
                    if label.as_ref() == Some(name) || *name == format!("Item{}", i + 1) {
                        sources(value, rest, out);
                    }
                }
            }
        }
        K::NewExpr => {
            if let Some(init) = operand(n).and_then(|creation| child(&creation, K::InitList)) {
                sources(&init, path, out);
            }
        }
        K::InitList | K::CollectionExpr => {
            let Some((index, rest)) = path.split_first() else {
                return;
            };
            for (i, item) in children(n)
                .into_iter()
                .filter(|item| matches!(kind(item), K::InitItem | K::CollectionElement))
                .enumerate()
            {
                let Some(value) = operand(&item) else {
                    continue;
                };
                match index {
                    Member::Index(indices) if indices.first() == Some(&Constant::Int(i as i64)) => {
                        if indices.len() > 1 {
                            let mut inner = vec![Member::Index(indices[1..].to_vec())];
                            inner.extend_from_slice(rest);
                            sources(&value, &inner, out);
                        } else {
                            sources(&value, rest, out);
                        }
                    }
                    Member::AnyIndex if kind(&value) == K::InitList => sources(&value, path, out),
                    Member::AnyIndex => sources(&value, rest, out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn free_names(n: &Node, may_invoke: &mut bool) -> BTreeMap<String, Usage> {
    let mut used = BTreeMap::new();
    let modifiers = if kind(n) == K::AnonymousMethod { 0 } else { 1 };
    if let Some(group) = n.child_at_slot(modifiers, text)
        && group
            .children_with_tokens(text)
            .iter()
            .any(|e| matches!(e, SyntaxElement::Token(t) if K::from_raw(t.kind()) == K::KwStatic))
    {
        // Static functions cannot capture locals but can still raise events.
        *may_invoke = true;
        return used;
    }
    let mut bound = BTreeSet::new();
    let mut locals = Vec::new();
    let mut aliases = BTreeMap::<String, Vec<(Node, bool)>>::new();
    let mut stack = children(n);
    while let Some(node) = stack.pop() {
        bound.extend(declared_name(&node));
        match kind(&node) {
            K::Variable => {
                if let Some(var) = ast::Variable::cast(node.clone())
                    && let (Ok(name), Some(value)) = (var.name(), var.value())
                {
                    let name = spelling(name.syntax());
                    if matches!(kind(value.syntax()), K::LambdaExpr | K::AnonymousMethod) {
                        bound.insert(name.clone());
                        locals.push((name, syntax(value)));
                        continue;
                    }
                    aliases
                        .entry(name)
                        .or_default()
                        .push((syntax(value), false));
                }
            }
            K::AssignmentExpr => {
                if let [dest, source] = children(&node).as_slice()
                    && kind(dest) == K::NameExpr
                {
                    aliases
                        .entry(spelling(dest))
                        .or_default()
                        .push((source.clone(), false));
                }
            }
            K::ForeachStmt => {
                if let Some(stmt) = ast::ForeachStmt::cast(node.clone())
                    && let (Ok(var), Ok(sequence)) = (stmt.variable(), stmt.source())
                {
                    aliases
                        .entry(spelling(var.syntax()))
                        .or_default()
                        .push((syntax(sequence), true));
                }
            }
            K::LocalFunction => {
                if let Some(name) = local_function_name(&node) {
                    locals.push((name, node));
                }
                continue;
            }
            K::LambdaExpr | K::AnonymousMethod => {
                for (name, usage) in free_names(&node, may_invoke) {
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
            K::CallExpr | K::NewExpr => *may_invoke = true,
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
        for (name, usage) in free_names(&function, may_invoke) {
            usage.record(&mut used, name);
        }
    }
    let mut pending = Vec::new();
    for (name, usage) in &used {
        if aliases.contains_key(name) {
            pending.extend(
                usage
                    .invokes
                    .iter()
                    .map(|path| (name.clone(), path.clone())),
            );
        }
    }
    while let Some((name, path)) = pending.pop() {
        let mut origins = Vec::new();
        for (expr, iteration) in aliases.get(&name).into_iter().flatten() {
            if *iteration {
                let mut element = vec![Member::AnyIndex];
                element.extend_from_slice(&path);
                sources(expr, &element, &mut origins);
            } else {
                sources(expr, &path, &mut origins);
            }
        }
        for (root, mut target) in origins {
            if target.len() > 4 {
                target.truncate(4);
                target.push(Member::Any);
            }
            if used
                .entry(root.clone())
                .or_default()
                .invokes
                .insert(target.clone())
            {
                pending.push((root, target));
            }
        }
    }
    used.retain(|name, _| !bound.contains(name));
    used
}
