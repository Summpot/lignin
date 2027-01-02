//! Rust evaluation order and lexical control transfers.
mod capture;
mod control;
mod expr;
mod source;

use crate::{
    RustBody, RustDeclaration,
    ast::{self, SyntaxKind as K, static_token_text as text},
};
use lignin_base::{BoundaryId, CanonicalAstId, FileId};
use lignin_sem::{
    Binary, CallArgument, CfgArgument, CfgBranchKind, CfgBuilder, CfgContext, CfgEdgeKind,
    CfgInstruction as Inst, CfgNodeId as Id, CfgNodeRole, CfgPlace, CfgTarget, Closure, Constant,
    Destination, Opcode as Op, Operand as V, Unary,
    cfg::ValueReceiver,
    ssa::{Bindings, FunctionSignature, Parameter, SsaBody},
};
use lignin_std::{AstNode, RawSyntaxKind};
use lignin_syntax::{SyntaxElement, SyntaxNode as Node};
use std::collections::{BTreeMap, BTreeSet};

pub(super) use capture::context;
pub(super) use source::{signatures, source_index, ssa};

fn kind(n: &Node) -> K {
    K::from_raw(n.kind())
}
fn slot(n: &Node, i: usize) -> Option<Node> {
    n.child_at_slot(i, text)
}
fn token(n: &Node, i: usize) -> Option<String> {
    n.token_at_slot(i, text).map(|t| t.text(text).to_owned())
}

// Optional sequences and lists have no evaluation semantics of their own.
fn children(n: &Node) -> Vec<Node> {
    let mut out = Vec::new();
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
    let mut stack = vec![SyntaxElement::Node(n.clone())];
    let mut out = Vec::new();
    while let Some(el) = stack.pop() {
        match el {
            SyntaxElement::Node(n) => stack.extend(n.children_with_tokens(text).into_iter().rev()),
            SyntaxElement::Token(t) if !t.text(text).is_empty() => {
                out.push(t.text(text).to_owned())
            }
            SyntaxElement::Token(_) => {}
        }
    }
    out
}
fn spelling(n: &Node) -> String {
    tokens(n).concat()
}

fn path(n: &Node) -> String {
    let mut parts = Vec::new();
    let mut current = n.clone();
    while kind(&current) == K::PathExpr {
        if let Some(name) = slot(&current, 1).and_then(|tail| token(&tail, 1)) {
            parts.push(name)
        }
        let Some(left) = slot(&current, 0) else { break };
        current = left;
    }
    parts.push(spelling(&current));
    parts.reverse();
    parts.join("::")
}

fn field(n: &Node) -> Option<String> {
    slot(n, 1).and_then(|tail| token(&tail, 1))
}

struct Jump {
    label: Option<String>,
    exit: CfgTarget,
    advance: Option<CfgTarget>,
    result: CfgPlace,
}

struct Lower<'a, 'b> {
    cfg: &'a mut CfgBuilder<'b>,
    jumps: Vec<Jump>,
    closures: BTreeMap<CfgPlace, V>,
    // Drop flags are SSA slots, so a move or explicit drop on just one arm
    // does not suppress cleanup on another arm.
    drops: BTreeMap<CfgPlace, CfgPlace>,
}

pub(super) fn lower(cfg: &mut CfgBuilder<'_>, root: &Node) {
    let mut lower = Lower {
        cfg,
        jumps: Vec::new(),
        closures: BTreeMap::new(),
        drops: BTreeMap::new(),
    };
    let value = lower.moved(root);
    lower.cfg.return_value(root, Some(value));
}

impl Lower<'_, '_> {
    fn eval(&mut self, n: Option<Node>) -> V {
        n.map_or(V::Unknown, |n| self.expr(&n))
    }

    fn unit(&mut self, n: &Node) -> V {
        self.cfg
            .value(n, Op::Const(Constant::Other("()".into())), [])
    }

    fn fallible(&mut self, n: &Node, op: Op, inputs: impl Into<Vec<V>>) -> V {
        self.cfg
            .fallible(n, Inst::new(op, inputs))
            .map_or(V::Unknown, V::Result)
    }

    fn moved(&mut self, n: &Node) -> V {
        let v = self.expr(n);
        if kind(n) == K::NameExpr {
            self.drop_flag(n, &self.cfg.place(spelling(n)), false);
        }
        v
    }

    fn drop_flag(&mut self, n: &Node, p: &CfgPlace, live: bool) {
        if let Some(flag) = self.drops.get(p) {
            let test = self.cfg.value(n, Op::Const(Constant::Bool(live)), []);
            self.cfg.assign(n, flag.clone(), test);
        }
    }

    fn protect(&mut self, n: &Node, p: CfgPlace) {
        let flag = self.cfg.temporary("initialized".into());
        self.drops.insert(p.clone(), flag.clone());
        self.drop_flag(n, &p, true);
        let site = n.clone();
        self.cfg
            .protect(Some(n), move |cfg| cleanup(cfg, &site, &p, &flag));
    }
}

fn cleanup(cfg: &mut CfgBuilder<'_>, site: &Node, p: &CfgPlace, flag: &CfgPlace) {
    cfg.if_else(
        |c, y, no| c.branch_on(site, V::Local(flag.clone()), y, no),
        |c| {
            c.value(
                site,
                Op::Cleanup {
                    asynchronous: false,
                },
                [V::Local(p.clone())],
            );
        },
        |_| {},
    );
}
