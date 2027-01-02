//! C-family lowering. Both parsers compile this module against their own
//! generated syntax kinds. The dialect modules handle grammar-specific forms.
mod call;
mod control;
mod expr;
pub(crate) mod source;
mod types;

use crate::Language;
pub(crate) use crate::ast::{self, SyntaxKind as K, static_token_text as text};
pub(crate) use lignin_base::{BoundaryId, CanonicalAstId, FileId};
pub(crate) use lignin_sem::{
    ArgumentMode, Binary, CallArgument, CfgArgument, CfgBranchKind as Branch, CfgBuilder,
    CfgContext, CfgEdgeKind as Edge, CfgInstruction as Inst, CfgNodeId as Id, CfgPlace, Constant,
    Destination, Opcode as Op, Operand as V, Unary,
    flow::{FunctionSummary, Target},
    ssa::{Field, FunctionSignature, Parameter},
};
pub(crate) use lignin_std::{AstNode, RawSyntaxKind};
pub(crate) use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
pub(crate) use source::{Project, signatures, source_index, ssa, standalone};
pub(crate) use std::collections::{BTreeMap, BTreeSet};
pub(crate) use types::*;

pub(crate) fn kind(n: &Node) -> K {
    K::from_raw(n.kind())
}
pub(crate) fn slot(n: &Node, i: usize) -> Option<Node> {
    n.child_at_slot(i, text)
}
pub(crate) fn token(n: &Node, i: usize) -> Option<String> {
    n.token_at_slot(i, text).map(|t| t.text(text).to_owned())
}

/// Flatten parser lists and anonymous optional groups only.
pub(crate) fn children(n: &Node) -> Vec<Node> {
    let mut out = vec![];
    for c in n.children(text) {
        if c.header().is_list() || kind(&c) == K::Unknown || Language::wrapper(kind(&c)) {
            out.extend(children(&c));
        } else {
            out.push(c);
        }
    }
    out
}
pub(crate) fn child(n: &Node, k: K) -> Option<Node> {
    children(n).into_iter().find(|c| kind(c) == k)
}
pub(crate) fn tokens(n: &Node) -> Vec<String> {
    let mut items = vec![SyntaxElement::Node(n.clone())];
    let mut out = vec![];
    while let Some(el) = items.pop() {
        match el {
            SyntaxElement::Node(c) => items.extend(c.children_with_tokens(text).into_iter().rev()),
            SyntaxElement::Token(t) if !t.text(text).is_empty() => {
                out.push(t.text(text).to_owned())
            }
            _ => {}
        }
    }
    out
}
pub(crate) fn spelling(n: &Node) -> String {
    tokens(n).concat()
}
pub(crate) fn unwrap(mut n: Node) -> Node {
    while matches!(kind(&n), K::ParenExpr | K::ExprList) {
        let cs = children(&n);
        if cs.len() != 1 {
            break;
        }
        n = cs.into_iter().next().unwrap();
    }
    n
}
pub(crate) fn member(n: &Node) -> Option<(Node, String, String)> {
    let tail = child(n, K::MemberTail)?;
    let op = token(&tail, 0)?;
    let parts = tokens(&tail);
    let name = parts[1 + usize::from(parts.get(1).is_some_and(|s| s == "template"))..].concat();
    Some((slot(n, 0)?, op, name))
}
pub(crate) fn typed(cfg: &mut CfgBuilder<'_>, n: &Node, mut inst: Inst, ty: &str) -> V {
    if !matches!(ty, "" | "auto") {
        inst.ty = Some(ty.into())
    }
    cfg.emit(n, inst).map_or(V::Unknown, V::Result)
}

/// C null faults terminate that execution path. They cannot be caught by
/// a C++ handler. Only operations with language-level throws use fallible.
pub(crate) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    let mut lower = Lower::new(cfg);
    lower.enter(cfg, root);
    if kind(root) == K::IndirectFuncDeclBody || (!Language::CPP && kind(root) != K::Block) {
        if let Some(block) = child(root, K::Block) {
            lower.statement(cfg, &block);
        }
    } else {
        lower.statement(cfg, root);
    }
}

/// C rules are shared up to the points where C++ extends the grammar or
/// changes the semantics of a construct.
pub(crate) trait Dialect {
    const CPP: bool = false;
    fn wrapper(_: K) -> bool {
        false
    }
    fn range_loop(_: &Lower, _: &mut CfgBuilder<'_>, _: &Node, _: &Node) -> bool {
        false
    }
    fn condition(_: &Lower, _: &mut CfgBuilder<'_>, _: &Node) -> Option<Node> {
        None
    }
    fn statement(_: &Lower, _: &mut CfgBuilder<'_>, _: &Node) {}
    fn expression(_: &Lower, _: &mut CfgBuilder<'_>, _: &Node) -> V {
        V::Unknown
    }
    fn special_call(_: &Lower, _: &mut CfgBuilder<'_>, _: &Node, _: &Node, _: &Node) -> Option<V> {
        None
    }
    fn call_type(_: &Lower, _: &CfgBuilder<'_>, _: &Node) -> String {
        String::new()
    }
    fn expression_type(_: &Node) -> String {
        String::new()
    }
    fn pointer_test(_: &Node) -> bool {
        false
    }
    fn payload(_: &str) -> Option<&str> {
        None
    }
    fn initialize(
        lower: &Lower,
        cfg: &mut CfgBuilder<'_>,
        item: &Node,
        ty: &str,
        init: Option<&Node>,
    ) -> V {
        if !scalar(ty) && !pointer(ty) && init.is_none_or(|v| kind(v) == K::InitList) {
            lower.aggregate(cfg, item, ty, init)
        } else {
            init.map_or(V::Uninitialized, |v| lower.expected(cfg, v, pointer(ty)))
        }
    }
    fn protect(_: &mut CfgBuilder<'_>, _: &Node, _: CfgPlace, _: &str) {}
    fn collect(_: &mut Project, _: FileId, _: &Node, _: &str) -> Option<String> {
        None
    }
    fn qualifier(_: &Node) -> String {
        String::new()
    }
    fn local_import(_: &Node) -> Option<String> {
        None
    }
    fn is_function(_: &Node) -> bool {
        false
    }
    fn signature(_: &Node, _: &mut FunctionSignature) {}
    fn context(_: &crate::bodies::Body<'_>, _: &FunctionSignature, _: &mut CfgContext) {}
}
