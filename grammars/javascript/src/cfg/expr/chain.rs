//! Evaluate a whole postfix chain in one pass. Each optional link jumps to
//! the same undefined result, skipping all later keys, arguments and calls.
//! Parentheses end a chain and introduce a new evaluation of the result.
use super::*;

pub(super) fn member(tail: &Node) -> String {
    child(tail, K::PropertyName)
        .as_ref()
        .map(spelling)
        .unwrap_or_else(|| spelling(tail).trim_start_matches(['?', '.']).to_owned())
}

pub(super) fn argument(cfg: &CfgBuilder<'_>, n: &Node, value: V) -> CallArgument {
    CallArgument {
        info: CfgArgument {
            syntax: cfg.local(n).unwrap_or_default(),
            name: None,
            mode: ArgumentMode::Value,
        },
        value,
        write: None,
    }
}

fn arguments(cfg: &mut CfgBuilder<'_>, tail: &Node) -> Vec<CallArgument> {
    if kind(tail) == K::TemplateLiteral {
        let v = expression(cfg, tail);
        return vec![argument(cfg, tail, v)];
    }
    children(tail)
        .iter()
        .map(|n| {
            let v = expression(cfg, n);
            argument(cfg, n, v)
        })
        .collect()
}

fn tail(step: &Node) -> Option<Node> {
    let t = slot(step, 1)?;
    if kind(&t) == K::OptionalTail
        && let Some(item) = child(&t, K::IndexTail).or_else(|| child(&t, K::CallArgs))
    {
        return Some(item);
    }
    Some(t)
}

fn direct_call(
    cfg: &mut CfgBuilder<'_>,
    site: &Node,
    callee: &Node,
    key: String,
    args: &Node,
) -> V {
    let context = cfg.context.clone();
    let local = cfg.local(site);
    let mut name = key.clone();
    let mut callback = None;
    let mut delegate = false;
    let direct = local.and_then(|id| context.closures.get(&id));
    let receiver = if let Some(c) = direct.or_else(|| {
        context
            .enclosing_functions
            .get(&key)
            .filter(|_| cfg.place(key.clone()).declaration.is_none())
    }) {
        callback = Some(cfg.capture(callee, Some(c.body), &c.captures, c.may_invoke));
        None
    } else if cfg.place(key.clone()).declaration.is_some()
        || context.captures.contains_key(&key)
        || local.is_some_and(|id| context.value_calls.contains(&id))
    {
        delegate = true;
        Some(expression(cfg, callee))
    } else if let Some((owner, actual)) = local
        .and_then(|id| context.static_members.get(&id))
        .and_then(|path| path.rsplit_once('.'))
    {
        name = actual.to_owned();
        Some(cfg.value(callee, Op::TypeReference(owner.into()), []))
    } else {
        None
    };
    let args = arguments(cfg, args);
    cfg.invoke_with_callback(site, receiver, name, args, callback, delegate)
}

fn optional(cfg: &mut CfgBuilder<'_>, site: &Node, v: &V, skip: &mut Option<Id>) {
    let absent = *skip.get_or_insert_with(|| cfg.node(None));
    let more = cfg.node(None);
    let present = cfg.value(site, Op::Unary(Unary::Present), [v.clone()]);
    cfg.branch_on(site, present, more, absent);
    cfg.resume(more);
}

fn is_step(n: &Node) -> bool {
    matches!(
        kind(n),
        K::CallExpr | K::MemberExpr | K::OptionalExpr | K::IndexExpr | K::TaggedTemplate
    ) || matches!(tag(n), "NonNullExpr" | "InstantiationExpr")
}

pub(super) fn evaluate(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let new = kind(n) == K::NewExpr;
    let mut head = if new {
        let Some(x) = first(n) else { return V::Unknown };
        x
    } else {
        n.clone()
    };
    let mut steps = Vec::new();
    while is_step(&head) {
        let Some(base) = slot(&head, 0) else {
            return V::Unknown;
        };
        if tag(&head) != "InstantiationExpr" {
            steps.push(head);
        }
        head = base;
    }
    steps.reverse();
    let context = cfg.context.clone();
    let mut skip = None;
    let mut i = 0;
    let mut value = None;
    if new {
        // Pratt binds all postfix operators inside new. Only the first set
        // of arguments belongs to construction in new C().method().
        let end = steps
            .iter()
            .position(|s| kind(s) == K::CallExpr)
            .unwrap_or(steps.len());
        let target = if end > 0 { &steps[end - 1] } else { &head };
        let ty = if matches!(kind(&head), K::NameExpr | K::Expr)
            && steps[..end].iter().all(|s| kind(s) == K::MemberExpr)
        {
            spelling(target)
        } else {
            expression(cfg, target);
            String::new()
        };
        let site = steps.get(end).unwrap_or(n);
        let args = steps
            .get(end)
            .and_then(tail)
            .map_or_else(Vec::new, |a| arguments(cfg, &a));
        value = Some(cfg.construct(site, ty, args));
        i = end + 1;
    } else if let Some((idx, call)) = steps.iter().enumerate().find(|(_, s)| {
        kind(s) == K::CallExpr
            && cfg
                .local(s)
                .is_some_and(|id| context.static_calls.contains(&id))
    }) && idx > 0
        && let Some(m) = tail(&steps[idx - 1])
        && let Some(args) = tail(call)
    {
        let args = arguments(cfg, &args);
        value = Some(cfg.invoke(call, None, member(&m), args));
        i = idx + 1;
    } else if kind(&head) == K::NameExpr
        && let Some(call) = steps.first()
        && matches!(kind(call), K::CallExpr | K::TaggedTemplate)
        && let Some(args) = tail(call)
    {
        value = Some(direct_call(cfg, call, &head, spelling(&head), &args));
        i = 1;
    }
    let mut value = value.unwrap_or_else(|| expression(cfg, &head));
    while let Some(step) = steps.get(i) {
        i += 1;
        if tag(step) == "NonNullExpr" {
            value = asserted(cfg, step, value);
            continue;
        }
        let Some(t) = tail(step) else { continue };
        if kind(step) == K::OptionalExpr {
            optional(cfg, step, &value, &mut skip);
        }
        let local = cfg.local(step);
        if local.is_some_and(|id| context.operations.member_calls.contains(&id)) {
            value = cfg.invoke(step, Some(value), format!("get {}", member(&t)), vec![]);
        } else if matches!(kind(&t), K::CallArgs | K::TemplateLiteral) {
            let callee = slot(step, 0).unwrap_or_else(|| head.clone());
            let name = match kind(&callee) {
                K::NameExpr => spelling(&callee),
                K::MemberExpr => tail(&callee).as_ref().map(member).unwrap_or_default(),
                _ => "<call>".into(),
            };
            let args = arguments(cfg, &t);
            value =
                cfg.invoke_with_callback(step, Some(value.clone()), name, args, Some(value), true);
        } else if kind(&t) != K::IndexTail
            && let Some(call) = steps.get(i)
            && matches!(kind(call), K::CallExpr | K::TaggedTemplate)
            && let Some(args) = tail(call)
        {
            i += 1;
            let name = if let Some((owner, name)) = cfg
                .local(call)
                .and_then(|id| context.static_members.get(&id))
                .and_then(|q| q.rsplit_once('.'))
            {
                value = cfg.value(step, Op::TypeReference(owner.into()), []);
                name.to_owned()
            } else {
                member(&t)
            };
            let callback = cfg.callback_target(step, value.clone(), &name);
            let args = arguments(cfg, &args);
            value = cfg.invoke_with_callback(call, Some(value), name, args, Some(callback), false);
        } else if let Some(&is_static) = local.and_then(|id| context.method_groups.get(&id)) {
            value = cfg.method_group(step, (!is_static).then_some(value));
        } else {
            if let Some(owner) = local.and_then(|id| context.static_members.get(&id)) {
                value = cfg.value(step, Op::TypeReference(owner.clone()), []);
            }
            let addr = address(cfg, step, value, &t);
            value = fallible(cfg, step, Op::Load, [addr]);
            value = typed_value(cfg, step, value);
        }
    }
    if let Some(absent) = skip {
        let result = cfg.temporary("optional chain".into());
        let done = cfg.node(None);
        cfg.assign(n, result.clone(), value);
        cfg.jump(done);
        cfg.resume(absent);
        let undefined = null(cfg, n);
        cfg.assign(n, result.clone(), undefined);
        cfg.join(done);
        value = cfg.value(n, Op::Copy, [V::Local(result)]);
    }
    value
}

/// Walk the two JSX layouts in source order. Attribute and child expressions
/// are evaluated now, whereas handler bodies are only captured.
pub(super) fn jsx(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let Some(body) = child(n, K::JsxBody) else {
        return V::Unknown;
    };
    let tag_node = children(&body)
        .into_iter()
        .find(|c| tag(c) == "JsxTag")
        .unwrap_or(body);
    let component = child(&tag_node, K::JsxName);
    let key = component.as_ref().map(spelling).unwrap_or_default();
    let mut receiver = None;
    let mut call_name = key.as_str();
    if let Some(node) = &component
        && key.contains('.')
    {
        let mut path = key.split('.');
        let mut base = name(cfg, node, path.next().unwrap_or_default().into());
        let mut tail = path.peekable();
        while let Some(part) = tail.next() {
            if tail.peek().is_none() {
                call_name = part;
                receiver = Some(base);
                break;
            }
            let addr = cfg.value(node, Op::FieldAddr(part.into()), [base]);
            base = fallible(cfg, node, Op::Load, [addr]);
        }
    }
    let props = cfg.construct(&tag_node, "<props>".into(), vec![]);
    let mut pending: Vec<_> = children(&tag_node)
        .into_iter()
        .rev()
        .map(|n| (n, None))
        .collect();
    let mut index = 0;
    while let Some((item, field)) = pending.pop() {
        let v = if matches!(kind(&item), K::JsxNested | K::JsxElement)
            || tag(&item) == "JsxAttributeElement"
        {
            jsx(cfg, &item)
        } else if kind(&item) == K::ExprList || ast::Expr::can_cast(kind(&item)) {
            expression(cfg, &item)
        } else {
            if kind(&item) != K::JsxName && tag(&item) != "TypeArgs" {
                let field = if kind(&item) == K::JsxAttribute || tag(&item) == "JsxNamedAttribute" {
                    child(&item, K::JsxName).as_ref().map(spelling)
                } else {
                    field
                };
                pending.extend(
                    children(&item)
                        .into_iter()
                        .rev()
                        .map(|c| (c, field.clone())),
                );
            }
            continue;
        };
        let addr = cfg.value(
            &item,
            Op::FieldAddr(field.unwrap_or_else(|| index.to_string())),
            [props.clone()],
        );
        cfg.value(&item, Op::Store, [addr, v]);
        index += 1;
    }
    if receiver.is_some() || key.starts_with(char::is_uppercase) {
        let args = vec![argument(cfg, &tag_node, props.clone())];
        cfg.invoke(n, receiver, call_name.into(), args);
    }
    props
}
