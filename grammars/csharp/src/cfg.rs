//! C# syntax and operand evaluation for the structured control-flow builder.

mod capture;
mod cleanup;
mod conditional;
mod control;
mod expr;
mod tuple;

use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_sem::{
    ArgumentMode, Binary, CallArgument, CfgArgument, CfgBranchKind as Branch, CfgBuilder,
    CfgEdgeKind as Edge, CfgInstruction as Inst, CfgNodeId as Id, Constant, Destination,
    Opcode as Op, Operand as V, Unary,
};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
use std::collections::BTreeMap;

use cleanup::{declaration, try_stmt, using_stmt};
use control::statement;
use expr::{arguments, condition, expression};

pub(super) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    if let Some(unit) = ast::CompilationUnit::cast(root.clone()) {
        let statements: Vec<_> = unit.items().flatten().map(syntax).collect();
        control::statements(cfg, &statements);
    } else if ast::Expr::can_cast(kind(root)) {
        return_value(cfg, root, Some(root));
    } else {
        statement(cfg, root);
    }
}

fn return_value(cfg: &mut CfgBuilder<'_>, n: &Node, value: Option<&Node>) {
    let value = value.map(|v| expression(cfg, v));
    cfg.return_value(n, value);
}

fn kind(node: &Node) -> K {
    K::from_raw(node.kind())
}

/// Lists and optional sequences are anonymous containers, not evaluation steps.
fn children(node: &Node) -> Vec<Node> {
    let mut out = Vec::new();
    for child in node.children(text) {
        if child.header().is_list() || kind(&child) == K::Unknown {
            out.extend(children(&child));
        } else {
            out.push(child);
        }
    }
    out
}

fn child(node: &Node, k: K) -> Option<Node> {
    children(node).into_iter().find(|c| kind(c) == k)
}

fn syntax<T: AstNode>(v: T) -> Node {
    v.syntax().clone()
}

/// Token spelling excludes comments, virtual list terminators and leading/trailing trivia.
fn spelling(node: &Node) -> String {
    fn append(node: &Node, out: &mut String) {
        for element in node.children_with_tokens(text) {
            match element {
                SyntaxElement::Node(n) => append(&n, out),
                SyntaxElement::Token(t) => out.push_str(t.text(text)),
            }
        }
    }
    let mut out = String::new();
    append(node, &mut out);
    out
}

fn token(node: &Node, index: usize) -> Option<String> {
    node.token_at_slot(index, text)
        .map(|t| t.text(text).to_owned())
}

fn has_modifier(declaration: &Node, modifier: K) -> bool {
    fn contains(n: &Node, modifier: K) -> bool {
        n.children_with_tokens(text).iter().any(|el| match el {
            SyntaxElement::Node(group) => contains(group, modifier),
            SyntaxElement::Token(t) => K::from_raw(t.kind()) == modifier,
        })
    }
    matches!(kind(declaration), K::MemberDecl | K::TypeDecl)
        && declaration
            .child_at_slot(1, text)
            .as_ref()
            .is_some_and(|n| contains(n, modifier))
}

fn fields(owner: &Node) -> BTreeMap<String, lignin_sem::ssa::Field> {
    use lignin_sem::ssa::Field;
    let mut fields = BTreeMap::new();
    let Some(body) = child(owner, K::TypeBody) else {
        return fields;
    };
    for member in children(&body)
        .into_iter()
        .filter(|n| kind(n) == K::MemberDecl)
    {
        let global = has_modifier(&member, K::KwStatic);
        if let Some(field) = child(&member, K::FieldDecl).and_then(ast::FieldDecl::cast)
            && let Ok(vars) = field.variables()
        {
            let ty = field
                .field_type()
                .map(|t| spelling(t.syntax()))
                .unwrap_or_default();
            for var in children(vars.syntax())
                .into_iter()
                .filter_map(ast::Variable::cast)
            {
                if let Ok(name) = var.name() {
                    fields.insert(
                        spelling(name.syntax()),
                        Field {
                            ty: ty.clone(),
                            global,
                        },
                    );
                }
            }
        }
        if let Some(property) = child(&member, K::PropertyDecl).and_then(ast::PropertyDecl::cast)
            && let Ok(name) = property.name()
        {
            let ty = property
                .field_type()
                .map(|t| spelling(t.syntax()))
                .unwrap_or_default();
            fields.insert(name.text(text).to_owned(), Field { ty, global });
        }
    }
    fields
}

type Fields = std::sync::Arc<BTreeMap<String, lignin_sem::ssa::Field>>;

#[derive(Default)]
struct Owners {
    fields: BTreeMap<lignin_base::TextSize, Fields>,
    file_namespace: std::sync::OnceLock<Option<String>>,
}

pub(super) fn signatures(
    file: lignin_base::FileId,
    tree: &lignin_syntax::LigninFileTree,
    symbols: Option<&std::collections::BTreeSet<String>>,
) -> BTreeMap<lignin_base::BoundaryId, lignin_sem::BodyInfo> {
    let mut owners = Owners::default();
    crate::executable_bodies(file, tree)
        .into_iter()
        .map(|body| {
            let signature = describe(&body.syntax, &mut owners);
            let context = match symbols {
                Some(symbols) => configured_context(&body, &signature, symbols),
                None => context(&body, &signature),
            };
            (
                body.id.boundary,
                lignin_sem::BodyInfo { signature, context },
            )
        })
        .collect()
}

pub(super) fn configured_context(
    body: &crate::CsharpBody<'_>,
    sig: &lignin_sem::ssa::FunctionSignature,
    symbols: &std::collections::BTreeSet<String>,
) -> lignin_sem::CfgContext {
    let mut context = context(body, sig);
    conditional::framework_calls(body, sig, symbols, &mut context);
    context
}

pub(super) fn context(
    body: &crate::CsharpBody<'_>,
    sig: &lignin_sem::ssa::FunctionSignature,
) -> lignin_sem::CfgContext {
    let mut context = lignin_sem::CfgContext::default();
    if body.closures.is_empty() && body.enclosing_functions.is_empty() {
        return context;
    }
    let functions: Vec<_> = body
        .closures
        .iter()
        .map(|(_, _, decl)| decl)
        .chain(body.enclosing_functions.values().map(|(_, decl)| decl))
        .filter_map(|decl| {
            let (name, scope) = local_function_scope(decl)?;
            Some((name, scope, decl.clone()))
        })
        .collect();
    let closure = |id, decl: &Node| lignin_sem::Closure {
        body: id,
        captures: capture::captures(decl, Some(sig), &functions),
    };
    for (site, id, declaration) in &body.closures {
        context.closures.insert(*site, closure(*id, declaration));
    }
    for (site, node) in body.nodes() {
        match kind(&node) {
            K::CallExpr
                if let Some(callee) = node.child_at_slot(0, text)
                    && kind(&callee) == K::NameExpr =>
            {
                let name = spelling(&callee);
                if sig.fields.contains_key(&name) || sig.parameters.iter().any(|p| p.name == name) {
                    context.value_calls.insert(site);
                }
            }
            K::NameExpr if !body.enclosing_functions.is_empty() => {
                let name = spelling(&node);
                if let Some((id, decl)) = body.enclosing_functions.get(&name)
                    && !sig.parameters.iter().any(|p| p.name == name)
                {
                    context
                        .enclosing_functions
                        .entry(name)
                        .or_insert_with(|| closure(*id, decl));
                }
            }
            _ => {}
        }
    }
    context
}

pub(super) fn local_function_scope(decl: &Node) -> Option<(String, Node)> {
    let name = local_function_name(decl)?;
    let mut scope = decl.parent()?;
    while !matches!(kind(&scope), K::Block | K::CompilationUnit) {
        scope = scope.parent()?;
    }
    Some((name, scope))
}

fn local_function_name(decl: &Node) -> Option<String> {
    if kind(decl) != K::LocalFunction {
        return None;
    }
    let method = ast::MethodDecl::cast(child(decl, K::MethodDecl)?)?;
    Some(method.name().ok()?.text(text).to_owned())
}

pub(super) fn signature(body: &Node) -> lignin_sem::ssa::FunctionSignature {
    describe(body, &mut Owners::default())
}

fn describe(body: &Node, owners: &mut Owners) -> lignin_sem::ssa::FunctionSignature {
    use lignin_sem::ssa::{FunctionSignature, Parameter};
    let mut sig = FunctionSignature::default();
    if kind(body) == K::CompilationUnit {
        sig.name = "<Main>$".into();
        sig.owner = "Program".into();
        sig.is_static = true;
        sig.parameters.push(Parameter {
            name: "args".into(),
            ty: "string[]".into(),
            ..Default::default()
        });
        return sig;
    }
    let Some(decl) = body.parent() else {
        return sig;
    };
    let member = decl.parent();
    let modifier = |k| member.as_ref().is_some_and(|p| has_modifier(p, k));
    sig.is_static = modifier(K::KwStatic);
    let mut owner = Vec::new();
    let mut parent = member.clone();
    while let Some(p) = parent {
        parent = p.parent();
        if owner.is_empty()
            && matches!(
                kind(&p),
                K::ClassDecl | K::InterfaceDecl | K::StructDecl | K::RecordDecl
            )
        {
            let sealed = kind(&p) == K::StructDecl
                || parent
                    .as_ref()
                    .is_some_and(|d| has_modifier(d, K::KwSealed));
            sig.overridable = kind(&decl) == K::MethodDecl
                && !sig.is_static
                && !sealed
                && !modifier(K::KwSealed)
                && (modifier(K::KwVirtual)
                    || modifier(K::KwOverride)
                    || (kind(&p) == K::InterfaceDecl && !modifier(K::KwPrivate)));
            sig.fields = owners
                .fields
                .entry(p.text_range().start())
                .or_insert_with(|| fields(&p).into())
                .clone();
        }
        let name = match kind(&p) {
            K::ClassDecl | K::InterfaceDecl | K::StructDecl => token(&p, 1),
            K::RecordDecl => token(&p, 2),
            K::NamespaceDecl => ast::NamespaceDecl::cast(p)
                .and_then(|d| d.name().ok())
                .map(|n| spelling(n.syntax())),
            K::CompilationUnit if !owner.is_empty() => owners
                .file_namespace
                .get_or_init(|| {
                    children(&p)
                        .into_iter()
                        .filter_map(ast::NamespaceDecl::cast)
                        .find(|decl| {
                            decl.body().is_ok_and(|body| {
                                body.syntax()
                                    .token_at_slot(0, text)
                                    .is_some_and(|t| t.text(text) == ";")
                            })
                        })
                        .and_then(|d| d.name().ok())
                        .map(|n| spelling(n.syntax()))
                })
                .clone(),
            _ => None,
        };
        owner.extend(name);
    }
    owner.reverse();
    sig.owner = owner.join(".");
    if let Some(method) = ast::MethodDecl::cast(decl.clone()) {
        if let Some(member) = &member {
            sig.conditional_symbols = conditional::attributes(member);
        }
        if decl.parent().is_none_or(|p| kind(&p) != K::LocalFunction) {
            sig.name = method
                .name()
                .map(|t| t.text(text).to_owned())
                .unwrap_or_default();
        }
        sig.return_type = method
            .result()
            .map(|t| spelling(t.syntax()))
            .unwrap_or_default();
    } else if kind(&decl) == K::ConstructorDecl {
        sig.constructor = true;
        sig.name = token(&decl, 0).unwrap_or_default();
        sig.return_type = sig.owner.clone();
    }
    if let Some(params) = child(&decl, K::ParamList) {
        for p in children(&params)
            .into_iter()
            .filter_map(ast::Parameter::cast)
        {
            let Ok(name) = p.name() else {
                continue;
            };
            let modifiers = p
                .syntax()
                .child_at_slot(1, text)
                .map(|m| spelling(&m))
                .unwrap_or_default();
            let mode = if modifiers.ends_with("out") {
                ArgumentMode::Out
            } else if modifiers.ends_with("ref") {
                ArgumentMode::Ref
            } else if modifiers.ends_with("in") {
                ArgumentMode::In
            } else {
                ArgumentMode::Value
            };
            sig.parameters.push(Parameter {
                name: name.text(text).to_owned(),
                mode,
                default: p.default().map(|value| expr::literal(value.syntax())),
                ty: p
                    .field_type()
                    .map(|t| spelling(t.syntax()))
                    .unwrap_or_default(),
            });
        }
    }
    sig
}
