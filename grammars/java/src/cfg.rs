//! Java evaluation order and binding for the structured CFG builder.
mod capture;
mod cleanup;
mod control;
mod expr;
mod source;

use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_sem::{
    Binary, CallArgument, CfgArgument, CfgBuilder, CfgEdgeKind as Edge, CfgInstruction as Inst,
    CfgNodeId as Id, CfgPlace, CfgTarget, Constant, Opcode as Op, Operand as V, Unary,
};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
use std::collections::{BTreeMap, BTreeSet};

use control::Control;
use expr::{condition, expression};
pub(super) use source::{signatures, source_index, standalone};

pub(super) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    if kind(root) == K::Block {
        Control::default().statement(cfg, root);
    } else {
        // Expression-bodied lambdas have their own expression boundary.
        let result = expression(cfg, root);
        cfg.return_value(root, Some(result));
    }
}

fn kind(node: &Node) -> K {
    K::from_raw(node.kind())
}

fn token(node: &Node, slot: usize) -> Option<String> {
    node.token_at_slot(slot, text)
        .map(|t| t.text(text).to_owned())
}

// Flatten only anonymous optional sequences and lists. Named nodes are the
// evaluation units, even if they contain just a single token.
fn children(node: &Node) -> Vec<Node> {
    let mut out = Vec::new();
    for n in node.children(text) {
        if n.header().is_list() || kind(&n) == K::Unknown {
            out.extend(children(&n));
        } else {
            out.push(n)
        }
    }
    out
}
fn child(node: &Node, k: K) -> Option<Node> {
    children(node).into_iter().find(|c| kind(c) == k)
}
fn first(node: &Node) -> Option<Node> {
    children(node).into_iter().next()
}
fn spelling(node: &Node) -> String {
    let mut out = String::new();
    let mut work = vec![SyntaxElement::Node(node.clone())];
    while let Some(el) = work.pop() {
        match el {
            SyntaxElement::Node(n) => work.extend(n.children_with_tokens(text).into_iter().rev()),
            SyntaxElement::Token(t) => out.push_str(t.text(text)),
        }
    }
    out
}

fn dimensions(node: &Node) -> String {
    "[]".repeat(
        children(node)
            .iter()
            .filter(|n| kind(n) == K::Dimension)
            .count(),
    )
}

fn type_name(node: &Node) -> String {
    node.child_at_slot(1, text)
        .map(|base| spelling(&base) + &dimensions(node))
        .unwrap_or_default()
}

fn variables(decl: &Node) -> Vec<(Node, String, String)> {
    let Some(ty) = child(decl, K::Type)
        .or_else(|| child(decl, K::TypedDeclFieldType).and_then(|t| child(&t, K::Type)))
    else {
        return Vec::new();
    };
    let ty = type_name(&ty);
    let list = child(decl, K::Declarators)
        .or_else(|| child(decl, K::FieldDecl).and_then(|n| child(&n, K::Declarators)));
    list.iter()
        .flat_map(children)
        .filter_map(|var| {
            let name = token(&var, 0)?;
            let ty = ty.clone() + &dimensions(&var);
            Some((var, name, ty))
        })
        .collect()
}

fn declare(cfg: &mut CfgBuilder<'_>, n: &Node, name: String, ty: String, value: V) -> V {
    let place = cfg.declare(n, name);
    let mut copy = Inst::new(Op::Copy, [value]).bind(place);
    copy.ty = (!ty.is_empty() && ty != "var").then_some(ty);
    cfg.emit(n, copy).map_or(V::Unknown, V::Result)
}

fn declaration(cfg: &mut CfgBuilder<'_>, decl: &Node, resource: bool) {
    for (var, name, ty) in variables(decl) {
        let value = ast::Variable::cast(var.clone())
            .and_then(|v| v.value())
            .map_or(V::Uninitialized, |v| expression(cfg, v.syntax()));
        let value = declare(cfg, &var, name.clone(), ty, value);
        if resource {
            cleanup::resource(cfg, &var, name, value)
        }
    }
}
