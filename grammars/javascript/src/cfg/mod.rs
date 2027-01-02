//! ECMAScript flow lowering shared by the JavaScript, TypeScript and TSX parsers.
//! This module is compiled against each frontend's own generated AST and token table.
mod capture;
mod control;
mod expr;
mod source;

use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use crate::bodies::{Body, Declaration, has_token, kind, modifier};
use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex};
use lignin_sem::{
    ArgumentMode, Binary, CallArgument, CfgArgument, CfgBranchKind as Branch, CfgBuilder,
    CfgEdgeKind as Edge, CfgInstruction as Inst, CfgNodeId as Id, CfgPlace, CfgTarget, Constant,
    Destination, Opcode as Op, Operand as V, Unary,
};
use lignin_std::AstNode;
use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
use std::collections::{BTreeMap, BTreeSet};

use expr::{condition, expression, null};
pub(super) use source::{prepare, signatures, source_index};

pub(super) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    match kind(root) {
        K::Block | K::Program => {
            control::hoist(cfg, root);
            control::Control::default().statement(cfg, root);
            if kind(root) == K::Block && cfg.current.is_some() {
                // Both falling off a function and a bare return yield undefined.
                let undefined = null(cfg, root);
                cfg.return_value(root, Some(undefined));
            }
        }
        _ => {
            let value = expression(cfg, root);
            cfg.return_value(root, Some(value));
        }
    }
}

// The inherited grammar has different raw numbers and a few dialect-only
// kinds. Look up only those extensions by the generator's stable node names.
fn tag(n: &Node) -> &'static str {
    static NAMES: std::sync::OnceLock<Vec<&str>> = std::sync::OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let mut names = vec![
            "";
            ast::NODE_FIELDS
                .iter()
                .map(|f| f.0 as usize)
                .max()
                .unwrap_or(0)
                + 1
        ];
        for &(k, name, _) in ast::NODE_FIELDS {
            names[k as usize] = name;
        }
        names
    });
    names.get(n.kind() as usize).copied().unwrap_or_default()
}

fn children(n: &Node) -> Vec<Node> {
    let mut out = Vec::new();
    for c in n.children(text) {
        if c.header().is_list() || kind(&c) == K::Unknown {
            out.extend(children(&c));
        } else {
            out.push(c);
        }
    }
    out
}
fn child(n: &Node, k: K) -> Option<Node> {
    children(n).into_iter().find(|c| kind(c) == k)
}
fn first(n: &Node) -> Option<Node> {
    children(n).into_iter().next()
}
fn slot(n: &Node, i: usize) -> Option<Node> {
    n.child_at_slot(i, text)
}
fn token(n: &Node, i: usize) -> Option<String> {
    n.token_at_slot(i, text).map(|t| t.text(text).to_string())
}
fn tokens(n: &Node) -> Vec<String> {
    let mut stack = vec![SyntaxElement::Node(n.clone())];
    let mut out = Vec::new();
    while let Some(item) = stack.pop() {
        match item {
            SyntaxElement::Node(node) => {
                stack.extend(node.children_with_tokens(text).into_iter().rev())
            }
            SyntaxElement::Token(t) if !t.text(text).is_empty() => out.push(t.text(text).into()),
            _ => {}
        }
    }
    out
}
fn spelling(n: &Node) -> String {
    tokens(n).concat()
}
fn unquote(s: &str) -> &str {
    s.trim_matches(['\'', '"'])
}
fn annotation(n: &Node) -> String {
    let mut ty = children(n)
        .iter()
        .find(|c| tag(c) == "TypeAnnotation")
        .map(|c| spelling(c).trim_start_matches(':').to_owned())
        .unwrap_or_default();
    if has_token(n, "?") && !ty.is_empty() && !ty.split('|').any(|t| t == "undefined") {
        ty.push_str("|undefined");
    }
    ty
}
fn binding_value(n: &Node) -> Option<Node> {
    children(n)
        .into_iter()
        .skip(1)
        .find(|c| ast::Expr::can_cast(kind(c)))
}
fn bound_name(n: &Node) -> Option<String> {
    child(n, K::BindingName).as_ref().map(spelling)
}
fn enclosing(n: &Node, k: K) -> Option<Node> {
    std::iter::successors(n.parent(), Node::parent).find(|p| kind(p) == k)
}
fn property(n: &Node) -> String {
    child(n, K::PropertyKey)
        .map(|k| unquote(&spelling(&k)).to_owned())
        .unwrap_or_default()
}
fn fallible(cfg: &mut CfgBuilder<'_>, n: &Node, op: Op, inputs: impl Into<Vec<V>>) -> V {
    cfg.fallible(n, Inst::new(op, inputs))
        .map_or(V::Unknown, V::Result)
}
