//! Python evaluation order and control flow over the shared semantic IR.
mod capture;
mod control;
mod expr;
mod source;

use crate::ast::{self, SyntaxKind, SyntaxKind as K, static_token_text as text};
use lignin_sem::{
    ArgumentMode, Binary, CallArgument, CfgArgument, CfgBuilder, CfgEdgeKind as Edge,
    CfgInstruction as Inst, CfgNodeId as Id, CfgSyntaxKinds, Constant, Destination, Opcode as Op,
    Operand as V, Unary,
};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
pub(super) use source::{prepare, signatures, source_index};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    capture::declare_locals(cfg, root);
    match kind(root) {
        K::Module => control::statement(cfg, root),
        K::SingleLineSuite | K::BlockSuite => {
            control::statement(cfg, root);
            // Falling off the end of a function returns None.
            if cfg.current.is_some() {
                let value = cfg.value(root, Op::Const(Constant::Null), []);
                cfg.return_value(root, Some(value));
            }
        }
        _ => {
            let value = expr::expression(cfg, root);
            cfg.return_value(root, Some(value));
        }
    }
}

fn kind(node: &Node) -> K {
    K::from_raw(node.kind())
}

/// Flatten anonymous list and optional groups, stopping at named grammar nodes.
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

fn tokens(node: &Node) -> Vec<String> {
    let mut out = Vec::new();
    let mut pending = vec![SyntaxElement::Node(node.clone())];
    while let Some(element) = pending.pop() {
        match element {
            SyntaxElement::Node(n) => {
                pending.extend(n.children_with_tokens(text).into_iter().rev())
            }
            SyntaxElement::Token(t) => out.push(t.text(text).to_owned()),
        }
    }
    out
}

fn spelling(node: &Node) -> String {
    tokens(node).concat()
}

fn fallible(cfg: &mut CfgBuilder<'_>, node: &Node, op: Op, args: impl Into<Vec<V>>) -> V {
    cfg.fallible(node, Inst::new(op, args))
        .map_or(V::Unknown, V::Result)
}

pub(super) fn cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        block_kinds: vec![
            SyntaxKind::BlockSuite as u16,
            SyntaxKind::SingleLineSuite as u16,
        ],
        else_kinds: vec![SyntaxKind::ElifClause as u16, SyntaxKind::ElseClause as u16],
        except_kinds: vec![SyntaxKind::ExceptClause as u16],
        finally_kinds: vec![SyntaxKind::FinallyClause as u16],
        case_kinds: vec![SyntaxKind::CaseBlock as u16],
        break_kinds: vec![SyntaxKind::BreakStmt as u16],
        continue_kinds: vec![SyntaxKind::ContinueStmt as u16],
        stmt_kinds: vec![
            SyntaxKind::AssignStmt as u16,
            SyntaxKind::ExprStmt as u16,
            SyntaxKind::CallExpr as u16,
        ],
        ..CfgSyntaxKinds::from_sem_tables(&crate::sem_tables::SEM_FACT_TABLES)
    }
}
