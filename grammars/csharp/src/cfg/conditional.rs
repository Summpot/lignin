use super::*;
use std::collections::BTreeSet;

#[derive(Default)]
struct Imports {
    diagnostics: bool,
    statics: BTreeSet<String>,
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
                    } else if token(&item, 2).as_deref() == Some("static") {
                        imports.statics.insert(path.into());
                    } else if path == "System.Diagnostics" {
                        imports.diagnostics = true;
                    }
                } else if kind(&item) == K::MemberDecl
                    && let Some(method) =
                        child(&item, K::MethodDecl).and_then(ast::MethodDecl::cast)
                    && let Ok(name) = method.name()
                {
                    imports.shadowed.insert(name.text(text).to_owned());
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

fn symbol_value(member: &Node, value: &Node, seen: &mut BTreeSet<String>) -> Option<String> {
    match kind(value) {
        K::LiteralExpr => {
            let raw = spelling(value);
            let symbol = raw.strip_prefix('"')?.strip_suffix('"')?;
            (!symbol.contains('\\')).then(|| symbol.to_owned())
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
        K::NameExpr => {
            let key = spelling(value);
            if !seen.insert(key.clone()) || seen.len() > 32 {
                return None;
            }
            let mut scope = member.parent()?;
            while kind(&scope) != K::TypeBody {
                scope = scope.parent()?;
            }
            for item in children(&scope) {
                if !has_modifier(&item, K::KwConst) {
                    continue;
                }
                let vars = child(&item, K::FieldDecl).and_then(|f| child(&f, K::Declarators));
                let Some(vars) = vars else { continue };
                for var in children(&vars).into_iter().filter_map(ast::Variable::cast) {
                    if spelling(var.name().ok()?.syntax()) == key {
                        return symbol_value(member, var.value()?.syntax(), seen);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

pub(super) fn attributes(member: &Node) -> BTreeSet<String> {
    let mut symbols = BTreeSet::new();
    let mut imports = None;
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
            if !name.contains("Conditional")
                && !member.green().arena.token_text.contains("Conditional")
            {
                continue;
            }
            let imports = imports.get_or_insert_with(|| Imports::at(member));
            if name == "Conditional" && imports.shadowed.contains("ConditionalAttribute") {
                continue;
            }
            match imports.framework_name(&name).as_deref() {
                Some(
                    "System.Diagnostics.Conditional" | "System.Diagnostics.ConditionalAttribute",
                ) => {}
                _ => continue,
            }
            let symbol = attr
                .args()
                .and_then(|args| args.items().flatten().next())
                .and_then(|arg| arg.value().ok())
                .and_then(|value| symbol_value(member, value.syntax(), &mut BTreeSet::new()));
            // An unresolved attribute could enable the call independently.
            let Some(symbol) = symbol else {
                return BTreeSet::new();
            };
            symbols.insert(symbol);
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
        let qualifier = match kind(callee.syntax()) {
            K::MemberExpr => {
                let parts = children(callee.syntax());
                let [base, tail] = parts.as_slice() else {
                    continue;
                };
                if token(tail, 1).as_deref() != Some("Assert") {
                    continue;
                }
                Some(spelling(base))
            }
            K::NameExpr if spelling(callee.syntax()) == "Assert" => None,
            _ => continue,
        };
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
        let owner = match qualifier {
            Some(name) => imports.framework_name(&name),
            None if imports.statics.len() == 1 && !imports.shadowed.contains("Assert") => {
                imports.statics.first().cloned()
            }
            _ => None,
        };
        let required = match owner.as_deref() {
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
