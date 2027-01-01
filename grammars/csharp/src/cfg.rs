//! C# syntax and operand evaluation for the structured control-flow builder.

mod capture;
mod cleanup;
mod conditional;
mod control;
mod expr;
mod iteration;
mod operators;
mod source;
mod tuple;
mod types;

pub(super) use source::signatures;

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
    } else if ast::Expr::can_cast(kind(root)) || kind(root) == K::InitList {
        // A member initializer is an expression body. Only its completed
        // result is delivered to the owner, including a bare array initializer.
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
    let mut out = String::new();
    let mut pending = vec![SyntaxElement::Node(node.clone())];
    while let Some(element) = pending.pop() {
        match element {
            SyntaxElement::Node(n) => {
                pending.extend(n.children_with_tokens(text).into_iter().rev())
            }
            SyntaxElement::Token(t) => out.push_str(t.text(text)),
        }
    }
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
    matches!(
        kind(declaration),
        K::MemberDecl | K::TypeDecl | K::Parameter | K::Accessor
    ) && declaration
        .child_at_slot(1, text)
        .as_ref()
        .is_some_and(|n| contains(n, modifier))
}

fn fields_of(member: &Node, mut emit: impl FnMut(String, lignin_sem::ssa::Field)) {
    use lignin_sem::ssa::Field;
    let global = has_modifier(member, K::KwStatic) || has_modifier(member, K::KwConst);
    if let Some(event) = child(member, K::EventDecl).and_then(ast::EventDecl::cast)
        && child(event.syntax(), K::Accessors).is_none()
        && let (Ok(name), Ok(ty)) = (event.name(), event.field_type())
    {
        let field = Field {
            ty: spelling(ty.syntax()),
            global,
        };
        emit(name.text(text).to_owned(), field.clone());
        for var in children(event.syntax())
            .into_iter()
            .filter_map(ast::FieldVariable::cast)
        {
            if let Ok(name) = var.name() {
                emit(name.text(text).to_owned(), field.clone());
            }
        }
    }
    if let Some(field) = child(member, K::FieldDecl).and_then(ast::FieldDecl::cast)
        && let Ok(vars) = field.variables()
    {
        let ty = field
            .field_type()
            .map(|t| spelling(t.syntax()))
            .unwrap_or_default();
        for var in children(vars.syntax())
            .into_iter()
            .filter_map(ast::FieldVariable::cast)
        {
            if let Ok(name) = var.name() {
                emit(
                    name.text(text).to_owned(),
                    Field {
                        ty: ty.clone(),
                        global,
                    },
                );
            }
        }
    }
    if let Some(property) = child(member, K::PropertyDecl).and_then(ast::PropertyDecl::cast)
        && let Ok(name) = property.name()
    {
        let ty = property
            .field_type()
            .map(|t| spelling(t.syntax()))
            .unwrap_or_default();
        emit(name.text(text).to_owned(), Field { ty, global });
    }
}

type Fields = std::sync::Arc<BTreeMap<String, lignin_sem::ssa::Field>>;

pub(super) fn source_index() -> Box<dyn lignin_sem::cfg::SourceIndex> {
    Box::<source::Project>::default()
}

pub(super) fn context(
    body: &crate::CsharpBody<'_>,
    sig: &lignin_sem::ssa::FunctionSignature,
    symbols: Option<&std::collections::BTreeSet<String>>,
) -> lignin_sem::CfgContext {
    let mut context = body_context(body, sig, symbols, None);
    let receivers = body.nodes().any(|(_, n)| {
        matches!(
            kind(&n),
            K::ForeachStmt
                | K::MemberExpr
                | K::IndexExpr
                | K::ConditionalAccessExpr
                | K::NewExpr
                | K::DefaultExpr
        )
    });
    if receivers || body.nodes().any(|(_, n)| operators::candidate(kind(&n))) {
        let (project, scope) = source::Project::enclosing(&body.syntax);
        if receivers || project.has_operators() {
            let preliminary = lignin_sem::ssa::SsaBody::build(
                std::sync::Arc::new(body.cfg_with_context(context.clone())),
                sig.clone(),
                Default::default(),
            );
            let mut bindings = lignin_sem::ssa::Bindings::default();
            let types = types::Types {
                project: &project,
                provider: None,
            };
            for &node in preliminary.instructions.keys() {
                types.bind(&scope, &preliminary, node, &mut bindings);
            }
            context.operations = bindings.context.operations;
        }
    }
    context
}

fn body_context(
    body: &crate::CsharpBody<'_>,
    sig: &lignin_sem::ssa::FunctionSignature,
    symbols: Option<&std::collections::BTreeSet<String>>,
    source: Option<(&source::Project, &source::Scope)>,
) -> lignin_sem::CfgContext {
    let mut context = lignin_sem::CfgContext::default();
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
    let closure = |id, decl: &Node| {
        let (captures, may_invoke) = capture::captures(decl, Some(sig), &functions);
        lignin_sem::Closure {
            body: id,
            captures,
            may_invoke,
        }
    };
    for (site, id, declaration) in &body.closures {
        context.closures.insert(*site, closure(*id, declaration));
    }
    if symbols.is_none()
        && body.enclosing_functions.is_empty()
        && sig.fields.is_empty()
        && sig.parameters.is_empty()
    {
        return context;
    }
    let mut calls = Vec::new();
    for (site, node) in body.nodes() {
        match kind(&node) {
            K::CallExpr if let Some(callee) = node.child_at_slot(0, text) => {
                if kind(&callee) == K::NameExpr {
                    let name = spelling(&callee);
                    if sig.fields.contains_key(&name)
                        || sig.parameters.iter().any(|p| p.name == name)
                    {
                        context.value_calls.insert(site);
                        continue;
                    }
                }
                if symbols.is_some()
                    && let Some(call) = conditional::candidate(site, &callee)
                {
                    calls.push(call);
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
    if !calls.is_empty()
        && let Some(symbols) = symbols
    {
        let enclosing;
        let (project, scope) = match source {
            Some(scope) => scope,
            None => {
                enclosing = source::Project::enclosing(&body.syntax);
                (&enclosing.0, enclosing.1.as_ref())
            }
        };
        conditional::framework_calls(project, scope, body, sig, symbols, calls, &mut context);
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
    let mut signature = describe(body, None);
    if let Some(member) = conditional::attributed_method(body) {
        let (project, scope) = source::Project::enclosing(body);
        signature.conditional_symbols = conditional::attributes(&project, &scope, &member);
    }
    signature
}

fn describe(body: &Node, known_owner: Option<&str>) -> lignin_sem::ssa::FunctionSignature {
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
    let member = if kind(&decl) == K::MemberInitializer {
        std::iter::successors(decl.parent(), Node::parent).find(|p| kind(p) == K::MemberDecl)
    } else {
        decl.parent()
    };
    let modifier = |k| member.as_ref().is_some_and(|p| has_modifier(p, k));
    sig.is_static = modifier(K::KwStatic) || modifier(K::KwConst);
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
            if let Some(name) = known_owner {
                sig.owner = name.to_owned();
                break;
            }
            if let Some(body) = child(&p, K::TypeBody) {
                let fields = std::sync::Arc::make_mut(&mut sig.fields);
                for member in children(&body)
                    .into_iter()
                    .filter(|n| kind(n) == K::MemberDecl)
                {
                    fields_of(&member, |name, field| {
                        fields.insert(name, field);
                    });
                }
            }
        }
        let name = match kind(&p) {
            K::ClassDecl | K::InterfaceDecl | K::StructDecl => token(&p, 1),
            K::RecordDecl => token(&p, 2),
            K::NamespaceDecl => ast::NamespaceDecl::cast(p)
                .and_then(|d| d.name().ok())
                .map(|n| spelling(n.syntax())),
            K::CompilationUnit if !owner.is_empty() => children(&p)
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
                .map(|n| spelling(n.syntax())),
            _ => None,
        };
        owner.extend(name);
    }
    if sig.owner.is_empty() {
        owner.reverse();
        sig.owner = owner.join(".");
    }
    if let Some(method) = ast::MethodDecl::cast(decl.clone()) {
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
    } else if let Some(operator) = ast::OperatorDecl::cast(decl.clone()) {
        sig.is_static = true;
        sig.name = operators::name(&operator).unwrap_or_default().into();
        sig.return_type = operator
            .result()
            .map(|t| spelling(t.syntax()))
            .unwrap_or_default();
    } else if kind(&decl) == K::MemberInitializer {
        if let Some(member) = member {
            sig.return_type = children(&member)
                .into_iter()
                .flat_map(|part| children(&part))
                .find(|ty| matches!(kind(ty), K::ReturnType | K::Type))
                .map(|ty| spelling(&ty))
                .unwrap_or_default();
        }
    } else if kind(&decl) == K::ConstructorDecl {
        sig.constructor = true;
        sig.name = token(&decl, 0).unwrap_or_default();
        sig.return_type = sig.owner.clone();
    }
    let params = child(&decl, K::ParamList).or_else(|| {
        let params = child(&decl, K::LambdaExprParams)?;
        if let Some(name) = expr::declared_name(&params) {
            sig.parameters.push(Parameter {
                name,
                ..Default::default()
            });
        }
        child(&params, K::LambdaParams)
    });
    if let Some(params) = params {
        for p in children(&params) {
            let (name, ty, default) = if let Some(arg) = ast::Parameter::cast(p.clone()) {
                (arg.name(), arg.field_type().ok(), arg.default())
            } else if let Some(arg) = ast::LambdaParam::cast(p.clone()) {
                (arg.name(), arg.field_type(), arg.default())
            } else {
                continue;
            };
            let Ok(name) = name else { continue };
            let modifiers = p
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
                default: default.map(|value| expr::literal(value.syntax())),
                ty: ty.map(|t| spelling(t.syntax())).unwrap_or_default(),
            });
        }
    }
    sig
}
