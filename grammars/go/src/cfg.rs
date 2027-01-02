//! Control-flow roles that supplement the grammar's universal traits.
use crate::ast::SyntaxKind;
use lignin_sem::CfgSyntaxKinds;

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        lower_body: Some(lower),
        signatures: Some(signatures),
        source_index: Some(source_index),
        case_kinds: vec![SyntaxKind::CaseClause as u16, SyntaxKind::CommClause as u16],
        else_token_kinds: vec![SyntaxKind::KwElse as u16],
        default_token_kinds: vec![SyntaxKind::KwDefault as u16],
        fallthrough_token_kinds: vec![SyntaxKind::KwFallthrough as u16],
        break_token_kinds: vec![SyntaxKind::KwBreak as u16],
        continue_token_kinds: vec![SyntaxKind::KwContinue as u16],
        stmt_kinds: vec![
            SyntaxKind::SimpleStmt as u16,
            SyntaxKind::VarDecl as u16,
            SyntaxKind::CallExpr as u16,
        ],
        ..CfgSyntaxKinds::from_sem_tables(&crate::sem_tables::SEM_FACT_TABLES)
    }
}

mod capture;
mod control;
mod expr;
mod source;

use crate::ast::{SyntaxKind as K, static_token_text as text};
use lignin_sem::{
    Binary, CfgBranchKind as Branch, CfgBuilder, CfgEdgeKind as Edge, CfgInstruction as Inst,
    CfgNodeId as Id, CfgPlace, Constant, Opcode as Op, Operand as V, Unary,
};
use lignin_std::RawSyntaxKind;
use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
use std::collections::{BTreeMap, BTreeSet};

pub(super) use control::lower;
pub(super) use source::standalone;
use source::{signatures, source_index};

fn kind(n: &Node) -> K {
    K::from_raw(n.kind())
}
fn slot(n: &Node, i: usize) -> Option<Node> {
    n.child_at_slot(i, text)
}
fn token(n: &Node, i: usize) -> Option<String> {
    n.token_at_slot(i, text).map(|t| t.text(text).to_owned())
}

/// Flatten anonymous sequences, keeping each expression and declaration intact.
fn children(n: &Node) -> Vec<Node> {
    let mut out = vec![];
    for c in n.children(text) {
        if c.header().is_list() || kind(&c) == K::Unknown {
            out.extend(children(&c))
        } else {
            out.push(c)
        }
    }
    out
}
fn child(n: &Node, k: K) -> Option<Node> {
    children(n).into_iter().find(|c| kind(c) == k)
}

fn tokens(n: &Node) -> Vec<String> {
    let mut todo = vec![SyntaxElement::Node(n.clone())];
    let mut out = vec![];
    while let Some(el) = todo.pop() {
        match el {
            SyntaxElement::Node(c) => todo.extend(c.children_with_tokens(text).into_iter().rev()),
            SyntaxElement::Token(t) => out.push(t.text(text).to_owned()),
        }
    }
    out
}
fn spelling(n: &Node) -> String {
    tokens(n).concat()
}
fn names(spec: &Node) -> Vec<String> {
    slot(spec, 0)
        .map(|n| {
            tokens(&n)
                .into_iter()
                .filter(|s| s != "," && !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}
fn unwrap_expr(mut n: Node) -> Node {
    while matches!(
        kind(&n),
        K::ParenExpr
            | K::NormalExpr
            | K::HeaderCondExpr
            | K::HeaderExprList
            | K::ExprList
            | K::CallArg
    ) {
        let Some(inner) = children(&n).into_iter().next() else {
            break;
        };
        n = inner;
    }
    n
}

struct Assignment {
    lhs: Vec<Node>,
    op: String,
    rhs: Vec<Node>,
    range: bool,
}
fn assignment(n: &Node) -> Assignment {
    let tail = child(n, K::SimpleOrExprTail);
    let op = token(tail.as_ref().unwrap_or(n), usize::from(tail.is_none())).unwrap_or_default();
    let parts = children(tail.as_ref().unwrap_or(n));
    let rhs = parts.get(usize::from(tail.is_none()));
    let range = tail
        .as_ref()
        .unwrap_or(n)
        .children_with_tokens(text)
        .iter()
        .any(|e| matches!(e,SyntaxElement::Token(t) if K::from_raw(t.kind())==K::KwRange));
    Assignment {
        lhs: slot(n, 0).as_ref().map(children).unwrap_or_default(),
        op,
        rhs: match rhs {
            Some(list) if matches!(kind(list), K::ExprList | K::HeaderExprList) => children(list),
            Some(v) => vec![v.clone()],
            None => vec![],
        },
        range,
    }
}

fn typed(cfg: &mut CfgBuilder<'_>, n: &Node, mut inst: Inst, ty: Option<String>) -> V {
    inst.ty = ty;
    cfg.emit(n, inst).map_or(V::Unknown, V::Result)
}
fn fallible(cfg: &mut CfgBuilder<'_>, n: &Node, op: Op, inputs: impl Into<Vec<V>>) -> V {
    cfg.fallible(n, Inst::new(op, inputs))
        .map_or(V::Unknown, V::Result)
}
fn tuple(cfg: &mut CfgBuilder<'_>, n: &Node, mut values: Vec<V>) -> Option<V> {
    if values.len() < 2 {
        return values.pop();
    }
    let fields = (0..values.len()).map(|i| (i.to_string(), None)).collect();
    Some(cfg.value(n, Op::Tuple(fields), values))
}
