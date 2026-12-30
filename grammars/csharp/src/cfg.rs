//! C# syntax and operand evaluation for the structured control-flow builder.

mod cleanup;
mod control;
mod expr;

use crate::ast::{self, SyntaxKind as K, static_token_text as text};
use lignin_sem::{
    ArgumentMode, CfgArgument, CfgBranchKind as Branch, CfgBuilder, CfgCondition,
    CfgEdgeKind as Edge, CfgInstruction as Op, CfgNodeId as Id, CfgPlace,
};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
use std::collections::BTreeMap;

use cleanup::{assignment, declaration, try_stmt, using_stmt};
use control::statement;
use expr::{arguments, condition, copied_place, expression};

pub(super) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    if ast::Expr::can_cast(kind(root)) {
        return_value(cfg, root, Some(root));
    } else {
        statement(cfg, root);
    }
}

fn return_value(cfg: &mut CfgBuilder<'_>, n: &Node, value: Option<&Node>) {
    if let Some(v) = value {
        expression(cfg, v);
    }
    let source = value.and_then(|v| copied_place(cfg, v));
    cfg.return_value(n, value.and_then(|v| cfg.local(v)), source);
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
