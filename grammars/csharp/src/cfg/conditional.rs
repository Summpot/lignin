//! Conditional method arguments disappear with the invocation. The symbol
//! expression is evaluated in the declaring scope and tested in the caller.
use super::source::{Project, Scope};
use super::*;
use std::collections::BTreeSet;

pub(super) fn attributed_method(body: &Node) -> Option<Node> {
    let decl = body.parent()?;
    if kind(&decl) != K::MethodDecl {
        return None;
    }
    let member = decl.parent()?;
    child(&member, K::Attributes).map(|_| member)
}

fn string_literal(raw: &str) -> Option<String> {
    if let Some(verbatim) = raw.strip_prefix("@\"") {
        return Some(verbatim.strip_suffix('"')?.replace("\"\"", "\""));
    }
    string_text(raw.strip_prefix('"')?.strip_suffix('"')?)
}

fn string_text(content: &str) -> Option<String> {
    let mut chars = content.chars().peekable();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let escape = chars.next()?;
        let digits = match escape {
            'x' | 'u' => 4,
            'U' => 8,
            // Other escapes cannot occur in a conditional symbol identifier.
            _ => return None,
        };
        let mut code = 0u32;
        let mut len = 0;
        while len < digits
            && let Some(n) = chars.peek().and_then(|c| c.to_digit(16))
        {
            chars.next();
            code = (code << 4) | n;
            len += 1;
        }
        if len == 0 || (escape != 'x' && len != digits) {
            return None;
        }
        out.push(char::from_u32(code)?);
    }
    Some(out)
}

/// Interpolation is constant only for string holes without a format or
/// alignment. Keep text and holes in lexical order, including anonymous lists.
fn interpolate(
    node: &Node,
    out: &mut String,
    evaluate: &mut impl FnMut(&Node) -> Option<String>,
) -> Option<()> {
    for element in node.children_with_tokens(text) {
        match element {
            SyntaxElement::Node(part)
                if part.header().is_list()
                    || matches!(
                        kind(&part),
                        K::Unknown
                            | K::RegularInterpolation
                            | K::RawInterpolation
                            | K::Hole
                            | K::VerbatimHole
                            | K::Interpolation
                            | K::RawHole
                    ) =>
            {
                interpolate(&part, out, evaluate)?
            }
            SyntaxElement::Node(expr) => out.push_str(&evaluate(&expr)?),
            SyntaxElement::Token(tok) => match K::from_raw(tok.kind()) {
                K::StringText => out.push_str(&string_text(tok.text(text))?),
                K::VerbatimText | K::RawText => {
                    let part = tok.text(text);
                    if part.contains(['\r', '\n']) {
                        return None;
                    }
                    out.push_str(part);
                }
                K::COLON | K::COMMA | K::FormatText | K::FormatEnd | K::VEscape => return None,
                _ => {}
            },
        }
    }
    Some(())
}

fn symbol_value(
    project: &Project,
    scope: &Scope,
    value: &Node,
    seen: &mut BTreeSet<String>,
    remaining: &mut usize,
) -> Option<String> {
    // A chain of constants can double the number of additions at each
    // level without ever forming a cycle. Bound the total expansion.
    *remaining = remaining.checked_sub(1)?;
    match kind(value) {
        K::LiteralExpr => string_literal(&spelling(value)),
        K::InterpolatedString | K::VerbatimInterpolation => {
            let mut symbol = String::new();
            interpolate(value, &mut symbol, &mut |expr| {
                symbol_value(project, scope, expr, seen, remaining)
            })?;
            Some(symbol)
        }
        K::RawString => {
            let raw = spelling(value);
            let quotes = raw.chars().take_while(|c| *c == '"').count();
            let delimiter = "\"".repeat(quotes);
            let s = raw.strip_prefix(&delimiter)?.strip_suffix(&delimiter)?;
            (!s.contains(['\r', '\n'])).then(|| s.to_owned())
        }
        K::ParenExpr => {
            let item = child(value, K::TupleItem)?;
            symbol_value(project, scope, &expr::operand(&item)?, seen, remaining)
        }
        K::AddExpr if token(value, 1).as_deref() == Some("+") => {
            let parts = children(value);
            let [left, right] = parts.as_slice() else {
                return None;
            };
            let mut symbol = symbol_value(project, scope, left, seen, remaining)?;
            symbol.push_str(&symbol_value(project, scope, right, seen, remaining)?);
            Some(symbol)
        }
        K::CallExpr => {
            let call = ast::CallExpr::cast(value.clone())?;
            if spelling(call.lhs().ok()?.syntax()) != "nameof" {
                return None;
            }
            let arg = call.op().ok()?.items().flatten().next()?.value().ok()?;
            let name = match kind(arg.syntax()) {
                K::NameExpr => spelling(arg.syntax()),
                K::MemberExpr => expr::member_name(&child(arg.syntax(), K::MemberTail)?),
                _ => return None,
            };
            Some(name.trim_start_matches('@').into())
        }
        K::NameExpr | K::MemberExpr => {
            let path = spelling(value);
            let (owner, name) = if let Some((ty, name)) = path.rsplit_once('.') {
                (project.lookup(scope, ty)?, name)
            } else {
                let owners = project.unqualified(scope, &path, None).owners;
                let [owner] = owners.as_slice() else {
                    return None;
                };
                (owner.clone(), path.as_str())
            };
            let key = format!("{owner}.{name}");
            let (declaring, expr) = project.constants.get(&key)?;
            if seen.len() >= 32 || !seen.insert(key.clone()) {
                return None;
            }
            let result = symbol_value(project, declaring, expr, seen, remaining);
            seen.remove(&key);
            result
        }
        _ => None,
    }
}

pub(super) fn attributes(project: &Project, scope: &Scope, member: &Node) -> BTreeSet<String> {
    let mut symbols = BTreeSet::new();
    for group in children(member)
        .into_iter()
        .filter(|n| kind(n) == K::Attributes)
    {
        for attr in children(&group)
            .into_iter()
            .filter_map(ast::Attribute::cast)
        {
            let Ok(name) = attr.name() else { continue };
            let name = spelling(name.syntax());
            let owner = project
                .lookup(scope, &name)
                .or_else(|| project.lookup(scope, &format!("{name}Attribute")));
            const ATTRIBUTE: &str = "System.Diagnostics.ConditionalAttribute";
            if !matches!(
                owner.as_deref(),
                Some(ATTRIBUTE | "System.Diagnostics.Conditional")
            ) || !project.framework(ATTRIBUTE)
            {
                continue;
            }
            let symbol = attr
                .args()
                .and_then(|args| args.items().flatten().next())
                .and_then(|arg| arg.value().ok())
                .and_then(|value| {
                    symbol_value(
                        project,
                        scope,
                        value.syntax(),
                        &mut BTreeSet::new(),
                        &mut 256,
                    )
                });
            // An unresolved attribute could enable the call independently.
            let Some(symbol) = symbol else {
                return BTreeSet::new();
            };
            symbols.insert(symbol);
        }
    }
    symbols
}

pub(super) fn framework_symbol(owner: &str, name: &str) -> Option<&'static str> {
    let common = matches!(
        name,
        "Assert"
            | "Fail"
            | "Write"
            | "WriteIf"
            | "WriteLine"
            | "WriteLineIf"
            | "Close"
            | "Flush"
            | "Indent"
            | "Unindent"
    );
    match owner {
        "System.Diagnostics.Debug" if common || name == "Print" => Some("DEBUG"),
        "System.Diagnostics.Trace"
            if common || matches!(name, "TraceInformation" | "TraceWarning" | "TraceError") =>
        {
            Some("TRACE")
        }
        _ => None,
    }
}

pub(super) struct FrameworkCall {
    site: lignin_base::LocalNodeIndex,
    qualifier: Option<String>,
    name: String,
}

pub(super) fn candidate(site: lignin_base::LocalNodeIndex, callee: &Node) -> Option<FrameworkCall> {
    let name = match kind(callee) {
        K::MemberExpr => expr::member_name(&callee.child_at_slot(1, text)?),
        K::NameExpr => spelling(callee),
        _ => return None,
    };
    if framework_symbol("System.Diagnostics.Debug", &name).is_none()
        && framework_symbol("System.Diagnostics.Trace", &name).is_none()
    {
        return None;
    }
    let qualifier = if kind(callee) == K::MemberExpr {
        Some(spelling(&callee.child_at_slot(0, text)?))
    } else {
        None
    };
    Some(FrameworkCall {
        site,
        qualifier,
        name,
    })
}

/// The workspace applies explicit source and metadata bindings first.
pub(super) fn framework_calls(
    project: &Project,
    scope: &Scope,
    body: &crate::CsharpBody<'_>,
    sig: &lignin_sem::ssa::FunctionSignature,
    symbols: &BTreeSet<String>,
    calls: Vec<FrameworkCall>,
    context: &mut lignin_sem::CfgContext,
) {
    let locals: BTreeSet<_> = body
        .nodes()
        .filter_map(|(_, n)| expr::declared_name(&n).or_else(|| local_function_name(&n)))
        .collect();
    for call in calls {
        let first = call
            .qualifier
            .as_deref()
            .unwrap_or(&call.name)
            .split('.')
            .next()
            .unwrap();
        if sig.fields.contains_key(first)
            || sig.parameters.iter().any(|p| p.name == first)
            || locals.contains(first)
        {
            continue;
        }
        let owner = match &call.qualifier {
            Some(name) => project.lookup(scope, name),
            None => {
                let mut owners = project.unqualified(scope, &call.name, None).owners;
                if owners.len() != 1 {
                    continue;
                }
                owners.pop()
            }
        };
        let Some(owner) = owner.filter(|ty| project.framework(ty)) else {
            continue;
        };
        if let Some(flag) = framework_symbol(&owner, &call.name) {
            context
                .conditional_calls
                .insert(call.site, symbols.contains(flag));
            context.static_calls.insert(call.site);
        }
    }
}
