use super::*;

pub(super) fn field(index: usize) -> String {
    format!("Item{}", index + 1)
}

fn items(n: &Node) -> impl Iterator<Item = (Option<String>, Node)> {
    children(n)
        .into_iter()
        .filter_map(ast::TupleItem::cast)
        .filter_map(|item| {
            let value = syntax(item.value().ok()?);
            let label = item
                .label()
                .and_then(|label| label.name().ok())
                .map(|name| name.text(text).to_owned());
            Some((label, value))
        })
}

pub(super) fn named_items(n: &Node) -> impl Iterator<Item = (Option<String>, Node)> {
    items(n).map(|(label, value)| {
        let name = label.or_else(|| match kind(&value) {
            K::NameExpr => Some(spelling(&value)),
            K::MemberExpr => child(&value, K::MemberTail).as_ref().map(expr::member_name),
            _ => None,
        });
        (name, value)
    })
}

pub(super) fn literal(cfg: &mut CfgBuilder<'_>, n: &Node) -> V {
    let (names, values): (Vec<_>, Vec<_>) = named_items(n)
        .enumerate()
        .map(|(i, (name, value))| ((field(i), name), expression(cfg, &value)))
        .unzip();
    cfg.value(n, Op::Tuple(names), values)
}

pub(super) fn convert(cfg: &mut CfgBuilder<'_>, ty: &Node, value: V) -> V {
    let names: Vec<_> = children(ty)
        .into_iter()
        .filter_map(ast::TupleElement::cast)
        .enumerate()
        .map(|(i, element)| {
            (
                field(i),
                element.name().map(|name| name.text(text).to_owned()),
            )
        })
        .collect();
    let elements: Vec<_> = (0..names.len())
        .map(|i| cfg.value(ty, Op::TupleElement(field(i)), [value.clone()]))
        .collect();
    cfg.value(ty, Op::Tuple(names), elements)
}

enum Target {
    Place(Node, Destination),
    Nested(Vec<Target>),
    Discard,
}

fn targets(cfg: &mut CfgBuilder<'_>, n: &Node, declare: bool) -> Target {
    if kind(n) == K::Deconstruction {
        return Target::Nested(
            children(n)
                .iter()
                .map(|part| targets(cfg, part, declare))
                .collect(),
        );
    }
    if matches!(kind(n), K::NameExpr | K::DeclaredValue)
        && (spelling(n) == "_" || expr::declared_name(n).as_deref() == Some("_"))
        && cfg.place("_".into()).declaration.is_none()
    {
        return Target::Discard;
    }
    if declare && kind(n) == K::NameExpr {
        return Target::Place(n.clone(), Destination::Local(cfg.declare(n, spelling(n))));
    }
    expr::location(cfg, n).map_or(Target::Discard, |d| Target::Place(n.clone(), d))
}

fn extract(
    cfg: &mut CfgBuilder<'_>,
    n: &Node,
    target: Target,
    v: V,
    out: &mut Vec<(Node, Destination, V)>,
) {
    match target {
        Target::Nested(parts) => {
            for (i, part) in parts.into_iter().enumerate() {
                let element = cfg.value(n, Op::TupleElement(field(i)), [v.clone()]);
                extract(cfg, n, part, element, out);
            }
        }
        Target::Place(site, dest) => out.push((site, dest, v)),
        Target::Discard => {}
    }
}

/// Evaluate every address before the RHS. Save every component before the
/// first store, including when a later destination aliases an earlier source.
pub(super) fn assignment(cfg: &mut CfgBuilder<'_>, lhs: &Node, rhs: &Node) -> V {
    let target = targets(cfg, lhs, false);
    let value = expression(cfg, rhs);
    assign_targets(cfg, lhs, target, value.clone());
    value
}

pub(super) fn iteration(cfg: &mut CfgBuilder<'_>, lhs: &Node, value: V) {
    let target = targets(cfg, lhs, true);
    assign_targets(cfg, lhs, target, value);
}

fn assign_targets(cfg: &mut CfgBuilder<'_>, lhs: &Node, target: Target, value: V) {
    let mut writes = Vec::new();
    extract(cfg, lhs, target, value, &mut writes);
    for (site, dest, element) in writes {
        expr::write(cfg, &site, dest, element);
    }
}

pub(super) fn declare(cfg: &mut CfgBuilder<'_>, pattern: &Node, value: V) {
    fn visit(cfg: &mut CfgBuilder<'_>, root: &Node, n: &Node, value: &V, index: &mut usize) {
        for item in n.children_with_tokens(text) {
            match item {
                SyntaxElement::Node(inner) if kind(&inner) == K::Designation => {
                    let part = cfg.value(root, Op::TupleElement(field(*index)), [value.clone()]);
                    *index += 1;
                    declare(cfg, &inner, part);
                }
                SyntaxElement::Node(wrapper) => visit(cfg, root, &wrapper, value, index),
                SyntaxElement::Token(tok) if K::from_raw(tok.kind()) == K::IDENT => {
                    let name = tok.text(text);
                    if name != "_" {
                        let dest = cfg.declare(root, name.to_owned());
                        let part =
                            cfg.value(root, Op::TupleElement(field(*index)), [value.clone()]);
                        cfg.assign(root, dest, part);
                    }
                    *index += 1;
                }
                _ => {}
            }
        }
    }
    visit(cfg, pattern, pattern, &value, &mut 0);
}
