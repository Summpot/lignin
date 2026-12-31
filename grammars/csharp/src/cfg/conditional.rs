use super::*;
use std::collections::BTreeSet;

#[derive(Default)]
struct Imports {
    diagnostics: bool,
    aliases: BTreeMap<String, String>,
    shadowed: BTreeSet<String>,
}

impl Imports {
    fn at(node: &Node) -> Self {
        let mut imports = Self::default();
        let mut scope = Some(node.clone());
        while let Some(n) = scope {
            scope = n.parent();
            if !matches!(
                kind(&n),
                K::NamespaceBody | K::CompilationUnit | K::TypeBody
            ) {
                continue;
            }
            for item in children(&n) {
                if kind(&item) == K::UsingDirective
                    && let Some(path) = child(&item, K::Type)
                {
                    let path = spelling(&path);
                    let path = path.trim_start_matches("global::");
                    if let Some(name) = token(&item, 4) {
                        imports
                            .aliases
                            .entry(name)
                            .or_insert_with(|| path.to_owned());
                    } else if path == "System.Diagnostics" {
                        imports.diagnostics = true;
                    }
                } else if let Some(decl) = ast::TypeDecl::cast(item)
                    && let Ok(ty) = decl.value()
                {
                    let slot = if kind(ty.syntax()) == K::RecordDecl {
                        2
                    } else {
                        1
                    };
                    imports.shadowed.extend(token(ty.syntax(), slot));
                }
            }
        }
        imports
    }

    fn framework_name(&self, name: &str) -> Option<String> {
        if let Some(path) = name.strip_prefix("global::") {
            return Some(path.to_owned());
        }
        let first = name.split('.').next()?;
        if self.shadowed.contains(first) {
            return None;
        }
        if let Some(path) = self.aliases.get(first) {
            return Some(format!("{path}{}", &name[first.len()..]));
        }
        if self.diagnostics && first == name {
            return Some(format!("System.Diagnostics.{name}"));
        }
        Some(name.to_owned())
    }
}

pub(super) fn attributes(member: &Node) -> BTreeSet<String> {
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
            if !name.contains("Conditional") {
                continue;
            }
            let imports = Imports::at(member);
            if name == "Conditional" && imports.shadowed.contains("ConditionalAttribute") {
                continue;
            }
            match imports.framework_name(&name).as_deref() {
                Some(
                    "System.Diagnostics.Conditional" | "System.Diagnostics.ConditionalAttribute",
                ) => {}
                _ => continue,
            }
            if let Some(args) = attr.args()
                && let Some(arg) = args.items().flatten().next()
                && let Ok(value) = arg.value()
                && kind(value.syntax()) == K::LiteralExpr
                && let Some(symbol) = spelling(value.syntax())
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
            {
                symbols.insert(symbol.to_owned());
            }
        }
    }
    symbols
}

/// Recognize unambiguous framework assertions in the absence of a host
/// binding. A selected project or metadata symbol takes precedence.
pub(super) fn framework_calls(
    body: &crate::CsharpBody<'_>,
    sig: &lignin_sem::ssa::FunctionSignature,
    symbols: &BTreeSet<String>,
    context: &mut lignin_sem::CfgContext,
) {
    if !body.syntax.green().arena.token_text.contains("Assert") {
        return;
    }
    let mut imports = None;
    for (site, node) in body.nodes() {
        let Some(call) = ast::CallExpr::cast(node) else {
            continue;
        };
        let Ok(callee) = call.lhs() else { continue };
        if kind(callee.syntax()) != K::MemberExpr {
            continue;
        }
        let parts = children(callee.syntax());
        let [base, tail] = parts.as_slice() else {
            continue;
        };
        if token(tail, 1).as_deref() != Some("Assert") {
            continue;
        }
        let qualifier = spelling(base);
        let imports = imports.get_or_insert_with(|| {
            let mut imports = Imports::at(&body.syntax);
            imports
                .shadowed
                .extend(sig.parameters.iter().map(|p| p.name.clone()));
            imports.shadowed.extend(sig.fields.keys().cloned());
            imports
                .shadowed
                .extend(body.nodes().filter_map(|(_, n)| expr::declared_name(&n)));
            imports
        });
        let required = match imports.framework_name(&qualifier).as_deref() {
            Some("System.Diagnostics.Debug") => "DEBUG",
            Some("System.Diagnostics.Trace") => "TRACE",
            _ => continue,
        };
        context
            .conditional_calls
            .insert(site, symbols.contains(required));
        context.static_calls.insert(site);
    }
}
