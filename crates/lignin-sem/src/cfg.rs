//! On-demand control-flow graphs for individual bodies. The Cooper-Harvey-Kennedy algorithm
//! builds dominator trees in linear space. Euler tour intervals support dominance queries.

mod builder;
use builder::Graph;
pub use builder::{CfgBuilder, CfgRoutes, CfgScope, CfgTarget};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{BoundaryId, LocalNodeIndex, NodeId};
use lignin_std::StaticSemFactTables;
use lignin_syntax::{DecodedSlot, GreenArena, GreenSubtree, LocalAstIdMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct CfgNodeId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CfgEdgeKind {
    Normal,
    Exceptional,
    UnconditionalCleanup,
    ConditionalCleanup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CfgEdge {
    pub from: CfgNodeId,
    pub to: CfgNodeId,
    pub kind: CfgEdgeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CfgBranchKind {
    True,
    False,
    Default,
    LoopBack,
    Fallthrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CfgBranchEdge {
    pub from: CfgNodeId,
    pub kind: CfgBranchKind,
    pub to: CfgNodeId,
}

mod instruction;
pub use instruction::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EulerInterval {
    pub tin: u32,
    pub tout: u32,
}

impl EulerInterval {
    #[inline]
    pub const fn contains(self, other: EulerInterval) -> bool {
        self.tin <= other.tin && other.tout <= self.tout
    }
}

/// Operations whose lowering depends on the static types of their operands.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct BoundOperations {
    pub operators: BTreeMap<LocalNodeIndex, OperatorCall>,
    /// Bound type of an iteration variable or an indexed element.
    pub elements: BTreeMap<LocalNodeIndex, ElementType>,
    /// Loops lowered to non-throwing indexed access after the source null check.
    pub indexed_iterations: BTreeSet<LocalNodeIndex>,
    /// Calls whose apparent callable receiver resolves to an ordinary member.
    pub member_calls: BTreeSet<LocalNodeIndex>,
    /// Direct value accesses have storage even when the value has no payload.
    pub value_receivers: BTreeMap<LocalNodeIndex, ValueReceiver>,
    /// Optional construction either wraps its input or creates an absent
    /// value. Neither operation allocates a new reference.
    pub optional_constructions: BTreeSet<LocalNodeIndex>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueReceiver {
    Direct,
    /// Test whether the optional payload is present.
    Presence,
    /// Read the payload, throwing on absence.
    Unwrap,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ElementType {
    pub name: String,
    pub non_null: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OperatorCall {
    pub name: String,
    /// Candidate declaring types. Overload resolution selects the method
    /// after the operands have become ordinary call arguments.
    pub owners: BTreeSet<String>,
}

/// Lexical facts outside a detached body that can affect its instructions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct CfgContext {
    pub operations: BoundOperations,
    pub closures: BTreeMap<LocalNodeIndex, Closure>,
    /// Lexical inputs of this body, indexed by name in the enclosing scope.
    pub captures: BTreeMap<String, CapturedSlot>,
    /// Binding nested bodies enables forwarding their invocations to callers
    /// even when the current body has no captured writes of its own.
    pub summarize_callbacks: bool,
    /// Local functions visible across a body boundary, including recursion.
    pub enclosing_functions: BTreeMap<String, Closure>,
    /// Unqualified calls that read a callable field or parameter.
    pub value_calls: BTreeSet<LocalNodeIndex>,
    /// False suppresses the complete invocation, including receiver and arguments.
    pub conditional_calls: BTreeMap<LocalNodeIndex, bool>,
    pub static_calls: BTreeSet<LocalNodeIndex>,
    /// Qualified access to storage shared by a declaring type.
    pub static_members: BTreeMap<LocalNodeIndex, String>,
    /// Bound method group conversions. Static methods have no runtime receiver.
    pub method_groups: BTreeMap<LocalNodeIndex, bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CapturedSlot {
    pub index: usize,
    pub ty: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Closure {
    pub body: BoundaryId,
    pub captures: Vec<Capture>,
    /// Calls in this body can forward callbacks even without free variables.
    pub may_invoke: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CaptureRoot {
    /// An unconfirmed binding must resolve to a local in the enclosing body.
    Variable {
        name: String,
        local_only: bool,
    },
    Receiver,
    Global,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Capture {
    pub root: CaptureRoot,
    /// An empty path denotes a write to the captured variable itself.
    pub writes: BTreeSet<Vec<crate::flow::Member>>,
    /// Calls through this cell read its value at invocation, not at creation.
    pub invokes: BTreeSet<Vec<crate::flow::Member>>,
}

#[derive(Clone, Debug, Default)]
pub struct BodyInfo {
    pub signature: crate::ssa::FunctionSignature,
    pub context: CfgContext,
}

pub type BodySignatures = fn(
    lignin_base::FileId,
    &lignin_syntax::LigninFileTree,
    Option<&BTreeSet<String>>,
) -> BTreeMap<BoundaryId, BodyInfo>;
pub type BodyLowering = fn(&mut CfgBuilder<'_>, &lignin_syntax::SyntaxNode);

/// A null literal can participate in overload selection even though it has
/// no static type. An unavailable argument type is represented by `None`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArgumentType<'a> {
    Named(&'a str),
    Null,
}

/// Applicability of one operand when selecting a source overload.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArgumentConversion {
    Identity,
    Implicit,
}

/// A signature is written in the declaring body. When it belongs to a
/// constructed type, the receiver is written at the call site.
#[derive(Clone, Copy, Debug)]
pub struct SignatureScope<'a> {
    pub body: lignin_base::CanonicalAstId,
    pub receiver: Option<(lignin_base::CanonicalAstId, &'a str)>,
}

/// Candidate declaring types in one scope. An implicit receiver can
/// dispatch to a base class, but cannot supply an instance to an import.
#[derive(Default)]
pub struct MemberLookup {
    pub owners: Vec<String>,
    pub static_only: bool,
}

/// One language's declaration index, built for a pinned workspace snapshot.
/// Files with no bodies can still provide imports, constants or type names.
pub trait SourceIndex: Send + Sync {
    /// Collect all files before requesting any signatures. A declaration
    /// in a different file can change the meaning of a captured name.
    fn collect(&mut self, file: lignin_base::FileId, tree: &lignin_syntax::LigninFileTree);

    fn signatures(
        &mut self,
        file: lignin_base::FileId,
        tree: &lignin_syntax::LigninFileTree,
        symbols: Option<&BTreeSet<String>>,
    ) -> BTreeMap<BoundaryId, BodyInfo>;

    /// Bind operations in operand order. A member read can provide the
    /// receiver type of the very next call, and conversely.
    fn bind_operation(
        &self,
        caller: lignin_base::CanonicalAstId,
        ssa: &crate::ssa::SsaBody,
        node: CfgNodeId,
        bindings: &mut crate::ssa::Bindings,
        provider: Option<&dyn crate::flow::ExternalSummaryProvider>,
    );

    /// Return the owners visible at the first matching lexical scope. An
    /// unqualified call has no receiver type. Overload selection follows.
    fn owners(
        &self,
        caller: lignin_base::CanonicalAstId,
        ty: Option<&str>,
        name: &str,
        provider: Option<&dyn crate::flow::ExternalSummaryProvider>,
    ) -> MemberLookup;

    /// Resolve a type qualifier without treating a namespace or type name
    /// as a chain of receiver loads. Local values take precedence.
    fn static_member(
        &self,
        caller: lignin_base::CanonicalAstId,
        qualifier: &str,
        name: &str,
        provider: Option<&dyn crate::flow::ExternalSummaryProvider>,
    ) -> Option<String>;

    /// Resolve a type spelling in the file that declares it. The resulting
    /// name must refer to the same type when used in another file.
    fn qualified_type(
        &self,
        scope: SignatureScope<'_>,
        ty: &str,
        provider: Option<&dyn crate::flow::ExternalSummaryProvider>,
    ) -> Option<String>;

    /// Resolve actual and formal in their own lexical scopes. An absent
    /// conversion makes the candidate inapplicable.
    fn conversion(
        &self,
        caller: SignatureScope<'_>,
        actual: ArgumentType<'_>,
        callee: SignatureScope<'_>,
        formal: &str,
        provider: Option<&dyn crate::flow::ExternalSummaryProvider>,
    ) -> Option<ArgumentConversion>;
}

/// Maps language-specific syntax kinds to Layer 3 control flow and cleanup operations.
#[derive(Clone, Debug, Default)]
pub struct CfgSyntaxKinds {
    pub context: Arc<CfgContext>,
    /// Lower typed expressions and statements into the shared instruction builder.
    pub lower_body: Option<BodyLowering>,
    /// Called with the body in its enclosing file, before detaching the subtree.
    pub signatures: Option<BodySignatures>,
    /// Project-wide lookup rules for source calls and declaration attributes.
    pub source_index: Option<fn() -> Box<dyn SourceIndex>>,
    pub block_kinds: Vec<u16>,
    pub branch_kinds: Vec<u16>,
    pub loop_kinds: Vec<u16>,
    pub return_kinds: Vec<u16>,
    pub jump_kinds: Vec<u16>,
    pub unconditional_cleanup_kinds: Vec<u16>,
    pub conditional_cleanup_kinds: Vec<u16>,
    pub exception_kinds: Vec<u16>,
    /// Scoped cleanup such as Python's `with`. Both normal and exceptional exits run
    /// `UnconditionalCleanup`.
    pub scoped_cleanup_kinds: Vec<u16>,
    /// Statements and calls with their own CFG node and `LocalNodeIndex`.
    pub stmt_kinds: Vec<u16>,
    /// Go `fallthrough` statements.
    pub fallthrough_kinds: Vec<u16>,
    /// `else` and `elif` clauses.
    pub else_kinds: Vec<u16>,
    pub else_token_kinds: Vec<u16>,
    pub default_token_kinds: Vec<u16>,
    /// Exception handlers such as `except` and `catch`.
    pub except_kinds: Vec<u16>,
    /// Unconditional cleanup in a `finally` clause.
    pub finally_kinds: Vec<u16>,
    /// Case clauses in `switch` or `match`.
    pub case_kinds: Vec<u16>,
    /// `break` statements.
    pub break_kinds: Vec<u16>,
    /// `continue` statements.
    pub continue_kinds: Vec<u16>,
    /// Leading tokens distinguish jumps that share a node kind, such as Go's `BranchStmt`.
    pub fallthrough_token_kinds: Vec<u16>,
    pub break_token_kinds: Vec<u16>,
    pub continue_token_kinds: Vec<u16>,
}

impl CfgSyntaxKinds {
    /// Infers CFG node kinds from the language's Layer 3 universal trait implementations.
    pub fn from_sem_tables(tables: &StaticSemFactTables) -> Self {
        Self::from_traits(tables.trait_impls.iter().map(|ti| {
            let cleanup = ti
                .methods
                .iter()
                .find(|m| m.name == "cleanup-kind")
                .map(|m| m.expr);
            (ti.trait_name, ti.node_kind, cleanup)
        }))
    }
    pub fn from_owned(tables: &lignin_std::OwnedSemFactTables) -> Self {
        Self::from_traits(tables.trait_impls.iter().map(|ti| {
            let cleanup = ti
                .methods
                .iter()
                .find(|m| m.name == "cleanup-kind")
                .map(|m| m.expr.as_str());
            (ti.trait_name.as_str(), ti.node_kind, cleanup)
        }))
    }
    fn from_traits<'a>(traits: impl Iterator<Item = (&'a str, u16, Option<&'a str>)>) -> Self {
        let mut kinds = Self::default();
        for (name, kind, cleanup) in traits {
            match name {
                "Block" => kinds.block_kinds.push(kind),
                "Branch" => kinds.branch_kinds.push(kind),
                "Loop" => kinds.loop_kinds.push(kind),
                "ReturnLike" => kinds.return_kinds.push(kind),
                "Jump" => kinds.jump_kinds.push(kind),
                "CleanupScope" => match cleanup {
                    Some("ContextManagerExit") => kinds.scoped_cleanup_kinds.push(kind),
                    Some("DeferLifo") => kinds.unconditional_cleanup_kinds.push(kind),
                    Some("FinallyBlock") => kinds.finally_kinds.push(kind),
                    _ => {}
                },
                "ExceptionEdge" => kinds.exception_kinds.push(kind),
                "CallExpr" | "VarDecl" | "AssignExpr" => kinds.stmt_kinds.push(kind),
                _ => {}
            }
        }
        kinds
    }
}

/// Structural targets recorded while lowering. Their identifiers have no
/// prescribed ordering and may be separated by arbitrary evaluation steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfgNodeRole {
    LoopHeader,
    LoopBody,
    LoopUpdate,
    LoopExit,
    SwitchJoin,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyCfg {
    pub boundary_id: BoundaryId,
    pub entry: CfgNodeId,
    pub virtual_exit: CfgNodeId,
    /// The common postdominator root remains `virtual_exit` when exits are split.
    pub normal_exit: CfgNodeId,
    pub exception_exit: Option<CfgNodeId>,
    pub node_count: usize,
    pub edges: Vec<CfgEdge>,
    pub branch_edges: Vec<CfgBranchEdge>,
    pub roles: BTreeMap<CfgNodeId, CfgNodeRole>,
    pub node_to_local: BTreeMap<CfgNodeId, LocalNodeIndex>,
    /// The first execution site for each syntax node. Unwinding may create additional sites.
    pub local_to_node: BTreeMap<LocalNodeIndex, CfgNodeId>,
    pub instructions: BTreeMap<CfgNodeId, CfgInstruction>,
    /// Body identity for each closure creation site.
    pub closures: BTreeMap<CfgNodeId, BoundaryId>,
    /// Direct calls to lexically scoped declarations in this file.
    pub local_calls: BTreeMap<CfgNodeId, BoundaryId>,
    /// Language-defined contracts for invocations with an intrinsic target.
    pub intrinsic_calls: BTreeMap<LocalNodeIndex, crate::flow::FunctionSummary>,
    /// Subtrees known not to execute (e.g. control already left the block,
    /// or a source-language conditional invocation was removed).
    pub unevaluated: BTreeSet<LocalNodeIndex>,
    /// Statically known lengths for each dimension of an array creation.
    pub array_shapes: BTreeMap<LocalNodeIndex, Vec<usize>>,
    /// Forward reverse-postorder rank, indexed by node. Unreachable nodes rank last.
    pub(crate) rpo: Vec<usize>,
    pub dom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
    /// Postdominators over normal, exceptional and unconditional cleanup edges. Conditional
    /// cleanup edges and nodes with no path to the exit are excluded.
    pub pdom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
    /// Postdominators over normal and unconditional cleanup edges only.
    pub normal_pdom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
}

struct LoopCtx {
    header: CfgNodeId,
    exit: CfgNodeId,
    saw_exit_jump: bool,
}

struct SyntaxCfgBuilder<'a> {
    arena: &'a GreenArena,
    ast_ids: &'a LocalAstIdMap,
    kinds: &'a CfgSyntaxKinds,
    virtual_exit: CfgNodeId,
    graph: Graph,
    /// Unconditional function cleanups, such as top-level `defer` calls, in registration order.
    uncond_cleanups: Vec<CfgNodeId>,
    /// Active `finally` and `with` cleanups to run along a `return` path.
    enclosing_cleanups: Vec<CfgNodeId>,
    /// Enclosing loops for resolving `break` and `continue`.
    loop_stack: Vec<LoopCtx>,
}

impl SyntaxCfgBuilder<'_> {
    fn alloc_node(&mut self, nid: Option<NodeId>) -> CfgNodeId {
        self.graph.node(nid.and_then(|n| self.ast_ids.local_of(n)))
    }

    fn child_nodes(&self, nid: NodeId) -> Vec<NodeId> {
        self.arena
            .node_slots(nid)
            .iter()
            .filter_map(|s| match s.decode() {
                DecodedSlot::LocalNode(c) => Some(NodeId(c)),
                _ => None,
            })
            .collect()
    }

    /// Connects a node to `virtual_exit` through enclosing cleanups and then function cleanups in
    /// reverse registration order.
    fn wire_to_exit(&mut self, from: CfgNodeId) {
        let mut cur = from;
        for i in (0..self.enclosing_cleanups.len()).rev() {
            let cl = self.enclosing_cleanups[i];
            self.graph.edge(cur, cl, CfgEdgeKind::UnconditionalCleanup);
            cur = cl;
        }
        for i in (0..self.uncond_cleanups.len()).rev() {
            let cl = self.uncond_cleanups[i];
            self.graph.edge(cur, cl, CfgEdgeKind::UnconditionalCleanup);
            cur = cl;
        }
        self.graph.edge(cur, self.virtual_exit, CfgEdgeKind::Normal);
    }

    /// Returns the kind of the first token in a direct child slot.
    fn first_token_kind(&self, nid: NodeId) -> Option<u16> {
        let mut stack = vec![DecodedSlot::LocalNode(nid.0)];
        while let Some(slot) = stack.pop() {
            match slot {
                DecodedSlot::LocalToken(tidx) => {
                    return Some(self.arena.tokens[tidx as usize].kind());
                }
                DecodedSlot::LocalNode(child) => stack.extend(
                    self.arena
                        .node_slots(NodeId(child))
                        .iter()
                        .rev()
                        .map(|s| s.decode()),
                ),
                _ => {}
            }
        }
        None
    }

    /// Looks for a matching node or a `BranchStmt` whose first token is `fallthrough`.
    fn subtree_has_kind(&self, root: NodeId, targets: &[u16]) -> bool {
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            let nk = self.arena.nodes[n.0 as usize].kind;
            if targets.contains(&nk) {
                return true;
            }
            if !self.kinds.fallthrough_token_kinds.is_empty()
                && self.kinds.jump_kinds.contains(&nk)
                && self
                    .first_token_kind(n)
                    .is_some_and(|tk| self.kinds.fallthrough_token_kinds.contains(&tk))
            {
                return true;
            }
            for c in self.child_nodes(n) {
                stack.push(c);
            }
        }
        false
    }

    /// Flattens generated list nodes so `switch`, `if` and `try` can find their clauses directly.
    fn flat_clause_children(&self, nid: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        for ch in self.child_nodes(nid) {
            let hdr = self.arena.nodes[ch.0 as usize];
            if hdr.is_list() {
                for grand in self.child_nodes(ch) {
                    out.push(grand);
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// Builds structured control flow recursively. `None` ends the current path after a return,
    /// jump or loop with no exit.
    fn build_node(
        &mut self,
        nid: NodeId,
        cur: CfgNodeId,
        in_conditional: bool,
    ) -> Option<CfgNodeId> {
        let k = self.arena.nodes[nid.0 as usize].kind;

        // 1. Route returns through all unconditional cleanups and end sequential flow.
        if self.kinds.return_kinds.contains(&k) {
            let cid = self.alloc_node(Some(nid));
            self.graph.edge(cur, cid, CfgEdgeKind::Normal);
            if let Some(lp) = self.loop_stack.last_mut() {
                lp.saw_exit_jump = true;
            }
            self.wire_to_exit(cid);
            return None;
        }

        // 2. Handle `break`, `continue` and `fallthrough` as separate nodes or a shared Go
        //    `BranchStmt`.
        let is_break = self.kinds.break_kinds.contains(&k)
            || (self.kinds.jump_kinds.contains(&k)
                && self
                    .first_token_kind(nid)
                    .is_some_and(|tk| self.kinds.break_token_kinds.contains(&tk)));
        let is_continue = self.kinds.continue_kinds.contains(&k)
            || (self.kinds.jump_kinds.contains(&k)
                && self
                    .first_token_kind(nid)
                    .is_some_and(|tk| self.kinds.continue_token_kinds.contains(&tk)));
        let is_fallthrough = self.kinds.fallthrough_kinds.contains(&k)
            || (self.kinds.jump_kinds.contains(&k)
                && self
                    .first_token_kind(nid)
                    .is_some_and(|tk| self.kinds.fallthrough_token_kinds.contains(&tk)));
        if is_break {
            let cid = self.alloc_node(Some(nid));
            self.graph.edge(cur, cid, CfgEdgeKind::Normal);
            if let Some(lp) = self.loop_stack.last_mut() {
                lp.saw_exit_jump = true;
                let exit = lp.exit;
                self.graph.edge(cid, exit, CfgEdgeKind::Normal);
            }
            return None;
        }
        if is_continue {
            let cid = self.alloc_node(Some(nid));
            self.graph.edge(cur, cid, CfgEdgeKind::Normal);
            if let Some(lp) = self.loop_stack.last() {
                let hdr = lp.header;
                self.graph.branch(cid, hdr, CfgBranchKind::LoopBack);
            }
            return None;
        }
        if is_fallthrough {
            let cid = self.alloc_node(Some(nid));
            self.graph.edge(cur, cid, CfgEdgeKind::Normal);
            return Some(cid);
        }

        // 3. Classify deferred cleanup by whether registration is conditional.
        if self.kinds.unconditional_cleanup_kinds.contains(&k)
            || self.kinds.conditional_cleanup_kinds.contains(&k)
        {
            let cid = self.alloc_node(Some(nid));
            let is_cond = self.kinds.conditional_cleanup_kinds.contains(&k) || in_conditional;
            if is_cond {
                self.graph.edge(cur, cid, CfgEdgeKind::ConditionalCleanup);
                // Keep the continuation separate. A conditional cleanup cannot be required on
                // every exit path.
                return Some(cur);
            } else {
                // Run top-level defers in LIFO order on both explicit returns and implicit exits.
                let registration = self.alloc_node(None);
                self.graph.edge(cur, registration, CfgEdgeKind::Normal);
                self.uncond_cleanups.push(cid);
                return Some(registration);
            }
        }

        // 4. Python `with` runs `__exit__` on both normal exit and exception unwinding.
        if self.kinds.scoped_cleanup_kinds.contains(&k) {
            let enter_id = self.alloc_node(None);
            let exit_cleanup = self.alloc_node(Some(nid));
            self.graph.edge(cur, enter_id, CfgEdgeKind::Normal);
            self.enclosing_cleanups.push(exit_cleanup);
            let mut body_cur = Some(enter_id);
            for child in self.child_nodes(nid) {
                if let Some(c) = body_cur {
                    body_cur = self.build_node(child, c, in_conditional);
                }
            }
            self.enclosing_cleanups.pop();
            // Unwinding goes directly to the `__exit__` node.
            self.graph
                .edge(enter_id, exit_cleanup, CfgEdgeKind::Exceptional);
            if let Some(end) = body_cur {
                self.graph
                    .edge(end, exit_cleanup, CfgEdgeKind::UnconditionalCleanup);
                return Some(exit_cleanup);
            }
            // If every path returns, `wire_to_exit` has already connected cleanup to the exit.
            return None;
        }

        // 5. Model Python `try`, `except`, `else` and `finally` clauses.
        if self.kinds.exception_kinds.contains(&k) {
            let try_entry = self.alloc_node(Some(nid));
            self.graph.edge(cur, try_entry, CfgEdgeKind::Normal);

            let children = self.flat_clause_children(nid);
            let mut try_children = Vec::new();
            let mut except_children = Vec::new();
            let mut else_children = Vec::new();
            let mut finally_children = Vec::new();
            for ch in children {
                let ck = self.arena.nodes[ch.0 as usize].kind;
                if self.kinds.finally_kinds.contains(&ck) {
                    finally_children.push(ch);
                } else if self.kinds.except_kinds.contains(&ck) {
                    except_children.push(ch);
                } else if self.kinds.else_kinds.contains(&ck) {
                    else_children.push(ch);
                } else {
                    try_children.push(ch);
                }
            }

            let finally_node = if !finally_children.is_empty() {
                let fn_id = self.alloc_node(Some(finally_children[0]));
                self.enclosing_cleanups.push(fn_id);
                Some(fn_id)
            } else {
                None
            };

            let mut try_end = Some(try_entry);
            for tc in try_children {
                if let Some(c) = try_end {
                    try_end = self.build_node(tc, c, true);
                }
            }

            // Run `else` only if the try body completed normally.
            let mut normal_end = try_end;
            for ec in else_children {
                if let Some(c) = normal_end {
                    normal_end = self.build_node(ec, c, true);
                }
            }

            // Exceptional edges from `try_entry` lead to the handlers.
            let mut handler_ends = Vec::new();
            for hc in except_children {
                let h_entry = self.alloc_node(Some(hc));
                self.graph
                    .edge(try_entry, h_entry, CfgEdgeKind::Exceptional);
                if let Some(he) = self.build_children(hc, h_entry, true) {
                    handler_ends.push(he);
                }
            }

            if let Some(fn_id) = finally_node {
                self.enclosing_cleanups.pop();
                if let Some(ne) = normal_end {
                    self.graph
                        .edge(ne, fn_id, CfgEdgeKind::UnconditionalCleanup);
                }
                for he in handler_ends {
                    self.graph
                        .edge(he, fn_id, CfgEdgeKind::UnconditionalCleanup);
                }
                // Uncaught exceptions also enter `finally` on an exceptional edge.
                self.graph.edge(try_entry, fn_id, CfgEdgeKind::Exceptional);
                let mut f_cur = Some(fn_id);
                for fc in finally_children {
                    if let Some(c) = f_cur {
                        f_cur = self.build_children(fc, c, in_conditional);
                    }
                }
                return f_cur;
            }

            let merge = self.alloc_node(None);
            let mut any_reach = false;
            if let Some(ne) = normal_end {
                self.graph.edge(ne, merge, CfgEdgeKind::Normal);
                any_reach = true;
            }
            for he in handler_ends {
                self.graph.edge(he, merge, CfgEdgeKind::Normal);
                any_reach = true;
            }
            return if any_reach { Some(merge) } else { None };
        }

        // 6. Handle conditional branches and multi-way selection, including Go fallthrough.
        if self.kinds.branch_kinds.contains(&k) {
            let cond_id = self.alloc_node(Some(nid));
            self.graph.edge(cur, cond_id, CfgEdgeKind::Normal);
            let children = self.flat_clause_children(nid);

            // Look for the case clauses of a `switch` or `match`.
            let case_nodes: Vec<NodeId> = children
                .iter()
                .copied()
                .filter(|&ch| {
                    self.kinds
                        .case_kinds
                        .contains(&self.arena.nodes[ch.0 as usize].kind)
                })
                .collect();
            if !case_nodes.is_empty() {
                let merge = self.alloc_node(None);
                let mut any_reach = false;
                let mut case_entries = Vec::with_capacity(case_nodes.len());
                for &cn in &case_nodes {
                    let ce = self.alloc_node(Some(cn));
                    self.graph.branch(cond_id, ce, CfgBranchKind::True);
                    case_entries.push(ce);
                }
                for (idx, &cn) in case_nodes.iter().enumerate() {
                    let ce = case_entries[idx];
                    let has_ft = self.subtree_has_kind(cn, &self.kinds.fallthrough_kinds);
                    if let Some(end) = self.build_children(cn, ce, true) {
                        if has_ft && idx + 1 < case_entries.len() {
                            let next_case = case_entries[idx + 1];
                            self.graph
                                .branch(end, next_case, CfgBranchKind::Fallthrough);
                        } else {
                            self.graph.edge(end, merge, CfgEdgeKind::Normal);
                            any_reach = true;
                        }
                    }
                }
                if !case_nodes.iter().any(|&n| {
                    self.first_token_kind(n)
                        .is_some_and(|t| self.kinds.default_token_kinds.contains(&t))
                }) {
                    self.graph.branch(cond_id, merge, CfgBranchKind::Default);
                    any_reach = true;
                }
                return any_reach.then_some(merge);
            }

            // Split an `if` statement into its true and false paths.
            let mut then_nodes = Vec::new();
            let mut else_nodes = Vec::new();
            for ch in children {
                let ck = self.arena.nodes[ch.0 as usize].kind;
                if self.kinds.else_kinds.contains(&ck)
                    || self
                        .first_token_kind(ch)
                        .is_some_and(|t| self.kinds.else_token_kinds.contains(&t))
                {
                    else_nodes.push(ch);
                } else {
                    then_nodes.push(ch);
                }
            }

            let merge = self.alloc_node(None);
            let mut any_reach = false;

            // Follow the true branch.
            let true_entry = self.alloc_node(None);
            self.graph.branch(cond_id, true_entry, CfgBranchKind::True);
            let mut t_cur = Some(true_entry);
            for tn in then_nodes {
                if let Some(c) = t_cur {
                    t_cur = self.build_node(tn, c, true);
                }
            }
            if let Some(te) = t_cur {
                self.graph.edge(te, merge, CfgEdgeKind::Normal);
                any_reach = true;
            }

            // Follow `else` or `elif` when present. Otherwise go directly to the merge.
            if else_nodes.is_empty() {
                self.graph.branch(cond_id, merge, CfgBranchKind::False);
                any_reach = true;
            } else {
                let false_entry = self.alloc_node(None);
                self.graph
                    .branch(cond_id, false_entry, CfgBranchKind::False);
                let mut f_cur = Some(false_entry);
                for en in else_nodes {
                    if let Some(c) = f_cur {
                        f_cur = self.build_node(en, c, true);
                    }
                }
                if let Some(fe) = f_cur {
                    self.graph.edge(fe, merge, CfgEdgeKind::Normal);
                    any_reach = true;
                }
            }

            return if any_reach { Some(merge) } else { None };
        }

        // 7. Exclude loops with no exit from postdominance analysis.
        if self.kinds.loop_kinds.contains(&k) {
            let header = self.alloc_node(Some(nid));
            let loop_exit = self.alloc_node(None);
            self.graph.edge(cur, header, CfgEdgeKind::Normal);

            let children = self.child_nodes(nid);
            // A loop with only a block child, such as Go's `for { ... }`, has no condition.
            let is_unconditional_loop = children.len() == 1
                && self
                    .kinds
                    .block_kinds
                    .contains(&self.arena.nodes[children[0].0 as usize].kind);

            self.loop_stack.push(LoopCtx {
                header,
                exit: loop_exit,
                saw_exit_jump: false,
            });

            let mut body_cur = Some(header);
            for ch in children {
                if let Some(c) = body_cur {
                    body_cur = self.build_node(ch, c, true);
                }
            }
            if let Some(be) = body_cur {
                self.graph.branch(be, header, CfgBranchKind::LoopBack);
            }

            let lp = self.loop_stack.pop().unwrap();
            if !is_unconditional_loop {
                self.graph.branch(header, loop_exit, CfgBranchKind::False);
                return Some(loop_exit);
            }
            // An unconditional loop can reach `loop_exit` only through an explicit jump.
            return if lp.saw_exit_jump && self.graph.has_input(loop_exit) {
                Some(loop_exit)
            } else {
                None
            };
        }

        // 8. Give ordinary statements and calls their own CFG nodes before visiting children.
        if self.kinds.stmt_kinds.contains(&k) {
            let cid = self.alloc_node(Some(nid));
            self.graph.edge(cur, cid, CfgEdgeKind::Normal);
            return self.build_children(nid, cid, in_conditional);
        }

        // 9. Visit block and list children in order until control leaves the current path.
        self.build_children(nid, cur, in_conditional)
    }

    fn build_children(
        &mut self,
        nid: NodeId,
        mut cur: CfgNodeId,
        in_conditional: bool,
    ) -> Option<CfgNodeId> {
        for ch in self.child_nodes(nid) {
            cur = self.build_node(ch, cur, in_conditional)?;
        }
        Some(cur)
    }
}

impl BodyCfg {
    pub fn build(
        boundary_id: BoundaryId,
        node_count: usize,
        entry: CfgNodeId,
        virtual_exit: CfgNodeId,
        edges: Vec<CfgEdge>,
    ) -> Self {
        Self::build_with_meta(
            boundary_id,
            node_count,
            entry,
            virtual_exit,
            edges,
            Vec::new(),
            BTreeMap::new(),
        )
    }

    pub fn build_with_meta(
        boundary_id: BoundaryId,
        node_count: usize,
        entry: CfgNodeId,
        virtual_exit: CfgNodeId,
        edges: Vec<CfgEdge>,
        branch_edges: Vec<CfgBranchEdge>,
        node_to_local: BTreeMap<CfgNodeId, LocalNodeIndex>,
    ) -> Self {
        let mut fwd_all: Vec<Vec<usize>> = vec![Vec::new(); node_count];
        let mut rev_pdom: Vec<Vec<usize>> = vec![Vec::new(); node_count];
        let mut rev_normal_pdom: Vec<Vec<usize>> = vec![Vec::new(); node_count];

        for e in &edges {
            let f = e.from.0 as usize;
            let t = e.to.0 as usize;
            if f >= node_count || t >= node_count {
                continue;
            }
            fwd_all[f].push(t);
            if e.kind != CfgEdgeKind::ConditionalCleanup {
                rev_pdom[t].push(f);
            }
            if matches!(
                e.kind,
                CfgEdgeKind::Normal | CfgEdgeKind::UnconditionalCleanup
            ) {
                rev_normal_pdom[t].push(f);
            }
        }

        let (dom_intervals, rpo) = compute_dom_euler_chk(entry.0 as usize, &fwd_all);
        let (pdom_intervals, _) = compute_dom_euler_chk(virtual_exit.0 as usize, &rev_pdom);
        let (normal_pdom_intervals, _) =
            compute_dom_euler_chk(virtual_exit.0 as usize, &rev_normal_pdom);

        let mut local_to_node = BTreeMap::new();
        for (&node, &local) in &node_to_local {
            local_to_node.entry(local).or_insert(node);
        }
        Self {
            boundary_id,
            entry,
            virtual_exit,
            normal_exit: virtual_exit,
            exception_exit: None,
            node_count,
            edges,
            branch_edges,
            node_to_local,
            local_to_node,
            roles: BTreeMap::new(),
            instructions: BTreeMap::new(),
            closures: BTreeMap::new(),
            local_calls: BTreeMap::new(),
            intrinsic_calls: BTreeMap::new(),
            unevaluated: BTreeSet::new(),
            array_shapes: BTreeMap::new(),
            rpo,
            dom_intervals,
            pdom_intervals,
            normal_pdom_intervals,
        }
    }

    /// Builds a CFG from a lossless green subtree using Layer 3 control flow and cleanup rules.
    pub fn build_from_green(
        boundary_id: BoundaryId,
        subtree: &GreenSubtree,
        ast_ids: &LocalAstIdMap,
        kinds: &CfgSyntaxKinds,
    ) -> Self {
        if let Some(lower) = kinds.lower_body {
            let root = lignin_syntax::SyntaxNode::new_root(subtree.clone());
            let mut builder = CfgBuilder::new(subtree, ast_ids);
            builder.context = kinds.context.clone();
            lower(&mut builder, &root);
            return builder.finish(boundary_id);
        }
        let entry = CfgNodeId(0);
        let virtual_exit = CfgNodeId(1);
        let mut builder = SyntaxCfgBuilder {
            arena: &subtree.arena,
            ast_ids,
            kinds,
            virtual_exit,
            graph: Graph::new(),
            uncond_cleanups: Vec::new(),
            enclosing_cleanups: Vec::new(),
            loop_stack: Vec::new(),
        };

        if let Some(fallthrough_end) = builder.build_node(subtree.node, entry, false) {
            // An implicit exit must also run all registered top-level defers in LIFO order.
            builder.wire_to_exit(fallthrough_end);
        }

        builder.graph.finish(boundary_id)
    }

    #[inline]
    pub fn dominates(&self, a: CfgNodeId, b: CfgNodeId) -> bool {
        match (self.dom_intervals.get(&a), self.dom_intervals.get(&b)) {
            (Some(&ia), Some(&ib)) => ia.contains(ib),
            _ => false,
        }
    }

    #[inline]
    pub fn post_dominates(&self, a: CfgNodeId, b: CfgNodeId) -> bool {
        match (self.pdom_intervals.get(&a), self.pdom_intervals.get(&b)) {
            (Some(&ia), Some(&ib)) => ia.contains(ib),
            _ => false,
        }
    }

    #[inline]
    pub fn normal_post_dominates(&self, a: CfgNodeId, b: CfgNodeId) -> bool {
        match (
            self.normal_pdom_intervals.get(&a),
            self.normal_pdom_intervals.get(&b),
        ) {
            (Some(&ia), Some(&ib)) => ia.contains(ib),
            _ => false,
        }
    }
}

/// Computes immediate dominators in linear space with Cooper-Harvey-Kennedy, then assigns Euler
/// tour intervals in one depth-first traversal.
fn compute_dom_euler_chk(
    root: usize,
    adj: &[Vec<usize>],
) -> (BTreeMap<CfgNodeId, EulerInterval>, Vec<usize>) {
    let n = adj.len();
    if root >= n {
        return (BTreeMap::new(), vec![usize::MAX; n]);
    }

    // 1. Reverse the postorder from an iterative DFS. Unreachable nodes stay out of the result.
    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
    visited[root] = true;

    while let Some((u, next_i)) = stack.pop() {
        if next_i < adj[u].len() {
            stack.push((u, next_i + 1));
            let v = adj[u][next_i];
            if v < n {
                preds[v].push(u);
                if !visited[v] {
                    visited[v] = true;
                    stack.push((v, 0));
                }
            }
        } else {
            postorder.push(u);
        }
    }

    let mut rpo = postorder;
    rpo.reverse();
    let mut rpo_idx = vec![usize::MAX; n];
    for (pos, &u) in rpo.iter().enumerate() {
        rpo_idx[u] = pos;
    }

    // 2. Iterate over the immediate dominator array using linear auxiliary space.
    let mut idom = vec![usize::MAX; n];
    idom[root] = root;

    let intersect = |mut b1: usize, mut b2: usize, idom: &[usize], rpo_idx: &[usize]| -> usize {
        while b1 != b2 {
            while rpo_idx[b1] > rpo_idx[b2] {
                b1 = idom[b1];
            }
            while rpo_idx[b2] > rpo_idx[b1] {
                b2 = idom[b2];
            }
        }
        b1
    };

    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    if new_idom == usize::MAX {
                        new_idom = p;
                    } else {
                        new_idom = intersect(p, new_idom, &idom, &rpo_idx);
                    }
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }

    // 3. Build the dominator tree and record entry and exit times in one traversal.
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    for &u in rpo.iter().skip(1) {
        let p = idom[u];
        if p != usize::MAX && p != u {
            children[p].push(u);
        }
    }

    let mut intervals = BTreeMap::new();
    let mut timer = 0u32;
    let mut tins = vec![0u32; n];
    let mut dfs: Vec<(usize, bool)> = vec![(root, false)];
    while let Some((u, exiting)) = dfs.pop() {
        if exiting {
            intervals.insert(
                CfgNodeId(u as u32),
                EulerInterval {
                    tin: tins[u],
                    tout: timer,
                },
            );
        } else {
            tins[u] = timer;
            timer += 1;
            dfs.push((u, true));
            for &c in children[u].iter().rev() {
                dfs.push((c, false));
            }
        }
    }
    (intervals, rpo_idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    #[test]
    fn structured_lowering_interns_cleanups_by_continuation() {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.finish_node();
        let syntax = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let kinds = CfgSyntaxKinds {
            lower_body: Some(|b, root| {
                let cleanup = root.clone();
                b.protect(Some(root), move |b| {
                    b.emit(
                        &cleanup,
                        CfgInstruction::new(Opcode::Await, [Operand::Unknown]),
                    );
                });
                let yes = b.node(None);
                let no = b.node(None);
                b.branch_on(root, Operand::Unknown, yes, no);
                b.resume(yes);
                b.fallible(root, CfgInstruction::new(Opcode::Unknown, []));
                b.return_value(root, None);
                b.resume(no);
                b.return_value(root, None);
            }),
            ..Default::default()
        };
        let cfg =
            BodyCfg::build_from_green(BoundaryId::ROOT, &syntax.subtree, &syntax.ast_ids, &kinds);
        let sites = |test: fn(&CfgInstruction) -> bool| {
            cfg.instructions
                .iter()
                .filter_map(|(&id, op)| test(op).then_some(id))
                .collect::<Vec<_>>()
        };
        let returns = sites(|op| op.op == Opcode::Return);
        let cleanups = sites(|op| op.op == Opcode::Await);
        assert_eq!(returns.len(), 2);
        assert_eq!(cleanups.len(), 2);
        assert!(
            cleanups
                .iter()
                .any(|&id| returns.iter().all(|&ret| cfg.post_dominates(id, ret)))
        );
        for exit in [cfg.normal_exit, cfg.exception_exit.unwrap()] {
            assert_eq!(
                cleanups
                    .iter()
                    .filter(|&&id| cfg.dominates(id, exit))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn throwing_cleanup_never_reenters_its_own_handler() {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.finish_node();
        let syntax = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let node = lignin_syntax::SyntaxNode::new_root(syntax.subtree.clone());
        let mut b = CfgBuilder::new(&syntax.subtree, &syntax.ast_ids);
        let cleanup = node.clone();
        b.protect(None, move |b| b.throw_value(&cleanup, None));
        b.try_catch(
            |b| b.return_value(&node, None),
            [()],
            |_, _, _| {},
            |_, _| panic!("unexpected catch"),
        );
        let cfg = b.finish(BoundaryId::ROOT);
        assert!(!cfg.dom_intervals.contains_key(&cfg.normal_exit));
        assert!(cfg.dom_intervals.contains_key(&cfg.exception_exit.unwrap()));
    }

    #[test]
    fn cfg_dominance_and_infinite_loop_excluded_from_pdom() {
        let cfg = BodyCfg::build(
            BoundaryId::ROOT,
            5,
            CfgNodeId(0),
            CfgNodeId(4),
            vec![
                CfgEdge {
                    from: CfgNodeId(0),
                    to: CfgNodeId(1),
                    kind: CfgEdgeKind::Normal,
                },
                CfgEdge {
                    from: CfgNodeId(1),
                    to: CfgNodeId(2),
                    kind: CfgEdgeKind::Normal,
                },
                CfgEdge {
                    from: CfgNodeId(2),
                    to: CfgNodeId(2),
                    kind: CfgEdgeKind::Normal,
                },
                CfgEdge {
                    from: CfgNodeId(1),
                    to: CfgNodeId(3),
                    kind: CfgEdgeKind::UnconditionalCleanup,
                },
                CfgEdge {
                    from: CfgNodeId(3),
                    to: CfgNodeId(4),
                    kind: CfgEdgeKind::Normal,
                },
            ],
        );
        assert!(cfg.dominates(CfgNodeId(0), CfgNodeId(3)));
        assert!(cfg.dominates(CfgNodeId(1), CfgNodeId(2)));
        assert!(cfg.post_dominates(CfgNodeId(3), CfgNodeId(1)));
        // Loop node 2 cannot reach `virtual_exit`, so it has no postdominator interval.
        assert!(!cfg.pdom_intervals.contains_key(&CfgNodeId(2)));
    }

    #[test]
    fn chk_dominator_handles_600_stmt_function_linearly() {
        let n = 602usize;
        let mut edges = Vec::with_capacity(n + 20);
        for i in 0..600u32 {
            edges.push(CfgEdge {
                from: CfgNodeId(i),
                to: CfgNodeId(i + 1),
                kind: CfgEdgeKind::Normal,
            });
            if i % 30 == 0 && i + 2 < 600 {
                edges.push(CfgEdge {
                    from: CfgNodeId(i),
                    to: CfgNodeId(i + 2),
                    kind: CfgEdgeKind::Normal,
                });
            }
        }
        edges.push(CfgEdge {
            from: CfgNodeId(600),
            to: CfgNodeId(601),
            kind: CfgEdgeKind::Normal,
        });
        let cfg = BodyCfg::build(BoundaryId::ROOT, n, CfgNodeId(0), CfgNodeId(601), edges);
        assert!(cfg.dominates(CfgNodeId(0), CfgNodeId(599)));
        assert!(cfg.post_dominates(CfgNodeId(601), CfgNodeId(0)));
        assert_eq!(cfg.dom_intervals.len(), n);
    }

    #[test]
    fn build_from_green_structural_defer_branch_fallthrough_and_infinite_loop() {
        // Block { alloc(30); if(10) { defer(20); return(15); } defer(20); }
        // Neither defer postdominates `alloc(30)`. The first is conditional, and an early return
        // in the branch bypasses the second.
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0); // Block
        rt.start_node(30, false, 0); // alloc stmt
        rt.finish_node();
        rt.start_node(10, false, 0); // Branch (if)
        rt.start_node(20, false, 0); // Conditional defer inside if
        rt.finish_node();
        rt.start_node(15, false, 0); // Early return inside if
        rt.finish_node();
        rt.finish_node();
        rt.start_node(20, false, 0); // Top-level unconditional defer after early return
        rt.finish_node();
        rt.finish_node();

        let out = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let kinds = CfgSyntaxKinds {
            block_kinds: vec![1],
            branch_kinds: vec![10],
            return_kinds: vec![15],
            unconditional_cleanup_kinds: vec![20],
            stmt_kinds: vec![30],
            ..Default::default()
        };
        let cfg = BodyCfg::build_from_green(BoundaryId::ROOT, &out.subtree, &out.ast_ids, &kinds);
        assert!(
            cfg.edges
                .iter()
                .any(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
        );
        assert!(
            cfg.edges
                .iter()
                .any(|e| e.kind == CfgEdgeKind::ConditionalCleanup)
        );
        // Locate the allocation and top-level defer on opposite sides of the early return.
        let alloc_cid = CfgNodeId(2);
        let top_defer_cid = cfg
            .edges
            .iter()
            .find(|e| e.kind == CfgEdgeKind::UnconditionalCleanup)
            .unwrap()
            .to;
        assert!(
            !cfg.post_dominates(top_defer_cid, alloc_cid),
            "defer after early-return branch must NOT post-dominate alloc"
        );
    }

    #[test]
    fn build_from_green_switch_fallthrough_and_infinite_loop() {
        // Block { switch(10) { case(40) { fallthrough(41); } case(40) { stmt(30); } }; for(12) { Block(1) { stmt(30); } } }
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0); // Block
        rt.start_node(10, false, 0); // switch
        rt.start_node(40, false, 0); // case 1
        rt.start_node(41, false, 0); // fallthrough
        rt.finish_node();
        rt.finish_node();
        rt.start_node(40, false, 0); // case 2
        rt.start_node(30, false, 0); // stmt
        rt.finish_node();
        rt.finish_node();
        rt.finish_node();
        rt.start_node(12, false, 0); // infinite loop: for { stmt }
        rt.start_node(1, false, 0); // Block
        rt.start_node(30, false, 0); // stmt
        rt.finish_node();
        rt.finish_node();
        rt.finish_node();
        rt.finish_node();

        let out = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let kinds = CfgSyntaxKinds {
            block_kinds: vec![1],
            branch_kinds: vec![10],
            loop_kinds: vec![12],
            stmt_kinds: vec![30],
            case_kinds: vec![40],
            fallthrough_kinds: vec![41],
            ..Default::default()
        };
        let cfg = BodyCfg::build_from_green(BoundaryId::ROOT, &out.subtree, &out.ast_ids, &kinds);
        assert!(
            cfg.branch_edges
                .iter()
                .any(|b| b.kind == CfgBranchKind::Fallthrough),
            "switch case with fallthrough must emit Fallthrough branch edge"
        );
        // An infinite loop header cannot reach `virtual_exit` and has no postdominator interval.
        let loop_hdr = cfg
            .branch_edges
            .iter()
            .find(|b| b.kind == CfgBranchKind::LoopBack)
            .unwrap()
            .to;
        assert!(
            !cfg.pdom_intervals.contains_key(&loop_hdr),
            "infinite loop without break must be excluded from post-dominator tree"
        );
    }
}
