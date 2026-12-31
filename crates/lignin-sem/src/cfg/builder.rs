//! Primitives shared by table-driven syntax traversal and instruction-based frontends.

use super::{
    BodyCfg, CallArgument, CfgBranchEdge, CfgBranchKind as Branch, CfgEdge, CfgEdgeKind as Edge,
    CfgInstruction as Inst, CfgNodeId as Id, CfgPlace, Destination, Opcode as Op, Operand, Unary,
};
use lignin_base::{BoundaryId, LocalNodeIndex};
use lignin_syntax::{GreenSubtree, LocalAstIdMap, SyntaxNode as Node};
use std::collections::BTreeMap;
use std::sync::Arc;

const ENTRY: Id = Id(0);
const EXIT: Id = Id(1);

pub(super) struct Graph {
    incoming: Vec<bool>,
    edges: Vec<CfgEdge>,
    branches: Vec<CfgBranchEdge>,
    origins: BTreeMap<Id, LocalNodeIndex>,
    instructions: BTreeMap<Id, Inst>,
}

impl Graph {
    pub(super) fn new() -> Self {
        Self {
            incoming: vec![true, false],
            edges: Vec::new(),
            branches: Vec::new(),
            origins: BTreeMap::new(),
            instructions: BTreeMap::new(),
        }
    }

    pub(super) fn node(&mut self, origin: Option<LocalNodeIndex>) -> Id {
        let id = Id(self.incoming.len() as u32);
        self.incoming.push(false);
        if let Some(local) = origin {
            self.origins.insert(id, local);
        }
        id
    }

    pub(super) fn has_input(&self, id: Id) -> bool {
        self.incoming[id.0 as usize]
    }

    pub(super) fn edge(&mut self, from: Id, to: Id, kind: Edge) {
        self.edges.push(CfgEdge { from, to, kind });
        self.incoming[to.0 as usize] = true;
    }

    pub(super) fn branch(&mut self, from: Id, to: Id, kind: Branch) {
        self.edge(from, to, Edge::Normal);
        self.branches.push(CfgBranchEdge { from, to, kind });
    }

    pub(super) fn finish(self, boundary: BoundaryId) -> BodyCfg {
        let mut cfg = BodyCfg::build_with_meta(
            boundary,
            self.incoming.len(),
            ENTRY,
            EXIT,
            self.edges,
            self.branches,
            self.origins,
        );
        cfg.instructions = self.instructions;
        cfg
    }

    /// A backward goto can make a previously skipped label reachable. Only after
    /// all labels have been wired can dead labeled blocks be dropped.
    fn prune_unreachable(&mut self) {
        let mut successors = vec![vec![]; self.incoming.len()];
        for edge in &self.edges {
            successors[edge.from.0 as usize].push(edge.to);
        }
        let mut live = vec![false; self.incoming.len()];
        let mut stack = vec![ENTRY];
        while let Some(id) = stack.pop() {
            if !std::mem::replace(&mut live[id.0 as usize], true) {
                stack.extend_from_slice(&successors[id.0 as usize]);
            }
        }
        self.edges
            .retain(|e| live[e.from.0 as usize] || e.to == EXIT);
        self.branches.retain(|e| live[e.from.0 as usize]);
        self.instructions.retain(|id, _| live[id.0 as usize]);
        self.origins.retain(|id, _| live[id.0 as usize]);
    }
}

/// A jump leaves only the protected regions entered since the destination was bound.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct CfgTarget {
    pub node: Id,
    pub depth: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct CfgRoutes {
    pub thrown: CfgTarget,
    pub on_break: Option<CfgTarget>,
    pub on_continue: Option<CfgTarget>,
}

#[derive(Clone, Copy)]
pub struct CfgScope {
    locals: usize,
    labels: usize,
    depth: usize,
}

enum Cleanup<'a> {
    Block(Box<dyn Fn(&mut CfgBuilder<'a>) + 'a>),
    Resource {
        site: Node,
        target: CfgPlace,
        asynchronous: bool,
    },
}

struct Frame<'a> {
    origin: Option<LocalNodeIndex>,
    action: Cleanup<'a>,
    routes: CfgRoutes,
    scope: CfgScope,
    entries: BTreeMap<CfgTarget, Id>,
}

/// Structured control flow with ordered instructions, exceptional continuations and
/// lexical cleanup. A frontend supplies operand order and the code for each cleanup.
pub struct CfgBuilder<'a> {
    pub context: Arc<super::CfgContext>,
    closures: BTreeMap<Id, BoundaryId>,
    writers: BTreeMap<CfgPlace, Vec<Id>>,
    tree: &'a GreenSubtree,
    ids: &'a LocalAstIdMap,
    graph: Graph,
    normal: Id,
    exception: Id,
    pub current: Option<Id>,
    pub routes: CfgRoutes,
    cleanups: Vec<Frame<'a>>,
    locals: Vec<CfgPlace>,
    next_temporary: u32,
    labels: Vec<(String, CfgTarget)>,
    pending_labels: bool,
    jump_tables: Vec<BTreeMap<String, CfgTarget>>,
}

impl<'a> CfgBuilder<'a> {
    pub fn new(tree: &'a GreenSubtree, ids: &'a LocalAstIdMap) -> Self {
        let mut graph = Graph::new();
        let normal = graph.node(None);
        let exception = graph.node(None);
        Self {
            context: Arc::default(),
            closures: BTreeMap::new(),
            writers: BTreeMap::new(),
            tree,
            ids,
            graph,
            normal,
            exception,
            current: Some(ENTRY),
            routes: CfgRoutes {
                thrown: CfgTarget {
                    node: exception,
                    depth: 0,
                },
                on_break: None,
                on_continue: None,
            },
            cleanups: Vec::new(),
            locals: Vec::new(),
            next_temporary: 0,
            labels: Vec::new(),
            pending_labels: false,
            jump_tables: Vec::new(),
        }
    }

    pub fn finish(mut self, boundary: BoundaryId) -> BodyCfg {
        self.unwind_to(0);
        self.jump(self.normal);
        self.edge(self.normal, EXIT, Edge::Normal);
        self.edge(self.exception, EXIT, Edge::Exceptional);
        if self.pending_labels {
            self.graph.prune_unreachable();
        }
        let mut cfg = self.graph.finish(boundary);
        self.closures
            .retain(|site, _| cfg.instructions.contains_key(site));
        cfg.closures = self.closures;
        cfg.normal_exit = self.normal;
        cfg.exception_exit = Some(self.exception);
        cfg
    }

    pub fn local(&self, n: &Node) -> Option<LocalNodeIndex> {
        Arc::ptr_eq(&self.tree.arena, &n.green().arena)
            .then(|| self.ids.local_of(n.green().node))?
    }

    pub fn place(&self, name: String) -> CfgPlace {
        self.locals
            .iter()
            .rev()
            .find(|p| p.name == name)
            .cloned()
            .unwrap_or(CfgPlace {
                name,
                ..CfgPlace::default()
            })
    }

    pub fn declare(&mut self, n: &Node, name: String) -> CfgPlace {
        let place = CfgPlace {
            name,
            declaration: self.local(n),
            temporary: None,
        };
        self.locals.push(place.clone());
        place
    }

    pub fn node(&mut self, origin: Option<&Node>) -> Id {
        self.graph.node(origin.and_then(|n| self.local(n)))
    }

    pub fn target(&self, node: Id) -> CfgTarget {
        CfgTarget {
            node,
            depth: self.depth(),
        }
    }

    pub fn edge(&mut self, from: Id, to: Id, kind: Edge) {
        self.graph.edge(from, to, kind);
    }

    pub fn branch(&mut self, from: Id, to: Id, kind: Branch) {
        self.graph.branch(from, to, kind);
    }

    pub fn jump(&mut self, dest: Id) {
        if let Some(from) = self.current.take() {
            self.edge(from, dest, Edge::Normal);
        }
    }

    pub fn resume(&mut self, node: Id) {
        self.current = self.graph.has_input(node).then_some(node);
    }

    pub fn join(&mut self, dest: Id) {
        self.jump(dest);
        self.resume(dest);
    }

    pub fn emit(&mut self, n: &Node, op: Inst) -> Option<Id> {
        let from = self.current?;
        let id = self.node(Some(n));
        self.edge(from, id, Edge::Normal);
        self.graph.instructions.insert(id, op);
        self.current = Some(id);
        Some(id)
    }

    pub fn fallible(&mut self, n: &Node, op: Inst) -> Option<Id> {
        let id = self.emit(n, op)?;
        self.transfer(id, self.routes.thrown, Edge::Exceptional);
        Some(id)
    }

    pub fn temporary(&mut self, name: String) -> CfgPlace {
        let id = self.next_temporary;
        self.next_temporary += 1;
        CfgPlace {
            name,
            temporary: Some(id),
            declaration: None,
        }
    }

    pub fn value(&mut self, n: &Node, op: Op, inputs: impl Into<Vec<Operand>>) -> Operand {
        self.emit(n, Inst::new(op, inputs))
            .map_or(Operand::Unknown, Operand::Result)
    }

    pub fn assign(&mut self, n: &Node, target: CfgPlace, value: Operand) -> Operand {
        self.emit(n, Inst::new(Op::Copy, [value]).bind(target))
            .map_or(Operand::Unknown, Operand::Result)
    }

    pub fn branch_on(&mut self, n: &Node, condition: Operand, yes: Id, no: Id) {
        if let Some(id) = self.emit(n, Inst::new(Op::Branch, [condition])) {
            self.branch(id, yes, Branch::True);
            self.branch(id, no, Branch::False);
            self.current = None;
        }
    }

    pub fn return_value(&mut self, n: &Node, value: Option<Operand>) {
        let has_result = value.is_some();
        let Some(pending) = self.emit(n, Inst::new(Op::Return, Vec::from_iter(value))) else {
            return;
        };
        let dest = if has_result {
            self.node(Some(n))
        } else {
            self.normal
        };
        self.transfer(
            pending,
            CfgTarget {
                node: dest,
                depth: 0,
            },
            Edge::Normal,
        );
        self.current = None;
        if has_result && self.graph.has_input(dest) {
            self.graph.instructions.insert(
                dest,
                Inst::new(Op::ReturnCompleted, [Operand::Result(pending)]),
            );
            self.edge(dest, self.normal, Edge::Normal);
        }
    }

    pub fn throw_value(&mut self, n: &Node, value: Option<Operand>) {
        if let Some(id) = self.emit(n, Inst::new(Op::Throw, Vec::from_iter(value))) {
            self.transfer(id, self.routes.thrown, Edge::Exceptional);
            self.current = None;
        }
    }

    pub fn invoke(
        &mut self,
        n: &Node,
        receiver: Option<Operand>,
        name: String,
        arguments: Vec<CallArgument>,
    ) -> Operand {
        let has_receiver = receiver.is_some();
        self.call(n, receiver, arguments, |arguments| Op::Call {
            receiver: has_receiver,
            name,
            arguments,
        })
    }

    /// Capture storage by reference. Creation only reads the current values.
    pub fn capture(
        &mut self,
        n: &Node,
        body: Option<BoundaryId>,
        captures: &[super::Capture],
    ) -> Operand {
        let mut inputs = Vec::new();
        let mut written = Vec::new();
        for capture in captures {
            let place = self.place(capture.name.clone());
            if capture.local_only && place.declaration.is_none() {
                continue;
            }
            if capture.written {
                written.push(place.clone());
            }
            inputs.push(Operand::Local(place));
        }
        let value = self.value(n, Op::Capture, inputs);
        if let Operand::Result(site) = value {
            if let Some(id) = body {
                self.closures.insert(site, id);
            }
            for place in written {
                self.writers.entry(place).or_default().push(site);
            }
        }
        value
    }

    pub fn construct(&mut self, n: &Node, ty: String, arguments: Vec<CallArgument>) -> Operand {
        self.call(n, None, arguments, |arguments| Op::Alloc { ty, arguments })
    }

    fn call(
        &mut self,
        n: &Node,
        receiver: Option<Operand>,
        arguments: Vec<CallArgument>,
        op: impl FnOnce(Vec<super::CfgArgument>) -> Op,
    ) -> Operand {
        let mut writes = Vec::new();
        let mut inputs = Vec::from_iter(receiver);
        let info = arguments
            .into_iter()
            .enumerate()
            .map(|(i, a)| {
                inputs.push(a.value);
                if let Some(dest) = a.write {
                    writes.push((i, dest));
                }
                a.info
            })
            .collect();
        // A callback may run before the callee returns or throws. All actual
        // arguments have already been evaluated at this point.
        if !self.writers.is_empty() && !inputs.is_empty() {
            let writers = std::mem::take(&mut self.writers);
            for (place, sites) in &writers {
                if self.place(place.name.clone()) != *place {
                    continue;
                }
                let mut operands = vec![Operand::Local(place.clone())];
                operands.extend_from_slice(&inputs);
                self.emit(
                    n,
                    Inst::new(Op::CallbackWrite(sites.clone()), operands).bind(place.clone()),
                );
            }
            self.writers = writers;
        }
        let Some(id) = self.fallible(n, Inst::new(op(info), inputs)) else {
            return Operand::Unknown;
        };
        let result = self.value(n, Op::CallResult, [Operand::Result(id)]);
        for (i, dest) in writes {
            let write = Inst::new(Op::WriteBack(i), [Operand::Result(id)]);
            match dest {
                Destination::Local(place) => {
                    self.emit(n, write.bind(place));
                }
                Destination::Address(addr) => {
                    if let Some(v) = self.emit(n, write) {
                        self.emit(n, Inst::new(Op::Store, [addr, Operand::Result(v)]));
                    }
                }
            }
        }
        result
    }

    pub fn depth(&self) -> usize {
        self.cleanups.len()
    }

    /// Split on a possibly short-circuiting test. Only completing arms rejoin.
    pub fn if_else(
        &mut self,
        test: impl FnOnce(&mut Self, Id, Id),
        when_true: impl FnOnce(&mut Self),
        when_false: impl FnOnce(&mut Self),
    ) {
        let yes = self.node(None);
        let no = self.node(None);
        let done = self.node(None);
        test(self, yes, no);
        self.resume(yes);
        if self.current.is_some() {
            when_true(self);
        }
        self.jump(done);
        self.resume(no);
        if self.current.is_some() {
            when_false(self);
        }
        self.join(done);
    }

    /// A continue always reaches the update, followed by the next test. In a
    /// post-test loop only the first iteration bypasses the test.
    pub fn loop_body(
        &mut self,
        origin: &Node,
        post_test: bool,
        test: impl FnOnce(&mut Self, Id, Id),
        body: impl FnOnce(&mut Self),
        update: impl FnOnce(&mut Self),
    ) {
        let header = self.node(Some(origin));
        let body_start = self.node(None);
        let advance = self.node(None);
        let after = self.node(None);
        let routes = self.routes;
        self.routes.on_break = Some(self.target(after));
        self.routes.on_continue = Some(self.target(advance));
        if post_test {
            self.jump(body_start);
            self.resume(body_start);
            body(self);
            self.join(advance);
            update(self);
            test(self, header, after);
            self.resume(header);
        } else {
            self.join(header);
            test(self, body_start, after);
            self.resume(body_start);
            if self.current.is_some() {
                body(self);
            }
            self.join(advance);
            update(self);
        }
        if let Some(back) = self.current.take() {
            self.branch(
                back,
                if post_test { body_start } else { header },
                Branch::LoopBack,
            );
        }
        self.routes = routes;
        self.resume(after);
    }

    pub fn scope(&self) -> CfgScope {
        CfgScope {
            depth: self.depth(),
            locals: self.locals.len(),
            labels: self.labels.len(),
        }
    }

    pub fn leave_scope(&mut self, scope: CfgScope) {
        self.unwind_to(scope.depth);
        self.locals.truncate(scope.locals);
        self.labels.truncate(scope.labels);
    }

    /// Join mutually exclusive source alternatives without introducing a lexical block.
    /// Resources from completing arms retain their own storage and presence guards.
    /// The common suffix is emitted once, independent of the number of choices.
    pub fn alternatives<T>(
        &mut self,
        arms: impl IntoIterator<Item = T>,
        mut lower: impl FnMut(&mut Self, T),
    ) {
        let Some(source) = self.current.take() else {
            return;
        };
        let done = self.node(None);
        let scope = self.scope();
        let mut resources = Vec::new();
        for arm in arms {
            self.current = Some(source);
            lower(self, arm);
            // A protected block has its own continuation. Only presence-guarded
            // registrations in the enclosing lexical scope can span the join.
            let count = self.cleanups[scope.depth..]
                .iter()
                .take_while(|frame| matches!(frame.action, Cleanup::Resource { .. }))
                .count();
            self.unwind_to(scope.depth + count);
            if self.current.is_some() {
                resources.extend(self.cleanups.drain(scope.depth..).map(|f| f.action));
                self.jump(done);
            }
            self.leave_scope(scope);
        }
        self.resume(done);
        for resource in resources {
            self.register(None, resource);
        }
    }

    /// Record a lexical cleanup, lazily emitted only for transfers leaving its scope.
    pub fn protect(&mut self, origin: Option<&Node>, action: impl Fn(&mut Self) + 'a) {
        self.register(origin, Cleanup::Block(Box::new(action)));
    }

    fn register(&mut self, origin: Option<&Node>, action: Cleanup<'a>) {
        self.cleanups.push(Frame {
            origin: origin.and_then(|site| self.local(site)),
            action,
            routes: self.routes,
            scope: self.scope(),
            entries: BTreeMap::new(),
        });
    }

    /// Cache one continuation per destination. Sharing a single exit for different
    /// destinations would let returns resume fallthrough or exceptions resume returns.
    pub fn transfer(&mut self, from: Id, to: CfgTarget, edge: Edge) {
        if self.depth() <= to.depth {
            self.edge(from, to.node, edge);
            return;
        }
        let edge = if edge == Edge::Exceptional {
            edge
        } else {
            Edge::UnconditionalCleanup
        };
        let mut frame = self.cleanups.pop().unwrap();
        if let Some(&entry) = frame.entries.get(&to) {
            self.edge(from, entry, edge);
        } else {
            let entry = self.graph.node(frame.origin);
            self.edge(from, entry, edge);
            frame.entries.insert(to, entry);
            // A cleanup executes in its registration scope. Exceptions from the
            // cleanup supersede the pending transfer and use the enclosing handler.
            let routes = std::mem::replace(&mut self.routes, frame.routes);
            let current = self.current.replace(entry);
            let locals = self.locals.split_off(frame.scope.locals);
            let labels = self.labels.split_off(frame.scope.labels);
            match &frame.action {
                Cleanup::Block(action) => action(self),
                Cleanup::Resource {
                    site,
                    target,
                    asynchronous,
                } => self.dispose_resource(site, target, *asynchronous),
            }
            self.leave_scope(frame.scope);
            if let Some(end) = self.current {
                self.transfer(end, to, Edge::Normal);
            }
            self.locals.extend(locals);
            self.labels.extend(labels);
            self.current = current;
            self.routes = routes;
        }
        self.cleanups.push(frame);
    }

    fn unwind_to(&mut self, depth: usize) {
        if self.depth() > depth {
            if let Some(end) = self.current {
                let after = self.node(None);
                self.transfer(end, CfgTarget { node: after, depth }, Edge::Normal);
                self.resume(after);
            }
            self.cleanups.truncate(depth);
        }
    }

    /// Snapshot the value on successful entry. A skipped registration has an
    /// uninitialized slot, even when another arm declares the same name.
    pub fn scoped_cleanup(
        &mut self,
        site: &Node,
        name: String,
        value: Operand,
        asynchronous: bool,
    ) {
        let target = self.temporary(name);
        if self
            .emit(
                site,
                Inst::new(Op::ScopeEnter, [value]).bind(target.clone()),
            )
            .is_some()
        {
            self.register(
                None,
                Cleanup::Resource {
                    site: site.clone(),
                    target,
                    asynchronous,
                },
            );
        }
    }

    fn dispose_resource(&mut self, site: &Node, target: &CfgPlace, asynchronous: bool) {
        let dispose = self.node(None);
        let done = self.node(None);
        let saved = Operand::Local(target.clone());
        let present = self.value(site, Op::Unary(Unary::Present), [saved.clone()]);
        self.branch_on(site, present, dispose, done);
        self.resume(dispose);
        self.fallible(site, Inst::new(Op::Cleanup { asynchronous }, [saved]));
        self.join(done);
    }

    /// Resolve handlers in source order. The selector leaves the matching path
    /// active and jumps to `next` on a miss. Each binding is visible only to its
    /// selector and handler. Exceptions from the handler bypass its siblings.
    pub fn try_catch<T>(
        &mut self,
        body: impl FnOnce(&mut Self),
        handlers: impl IntoIterator<Item = T>,
        mut select: impl FnMut(&mut Self, &T, Id),
        mut handle: impl FnMut(&mut Self, T),
    ) {
        let scope = self.scope();
        let mut handlers = handlers.into_iter().peekable();
        if handlers.peek().is_none() {
            body(self);
            self.leave_scope(scope);
            return;
        }
        let outer = self.routes.thrown;
        let dispatch = self.node(None);
        self.routes.thrown = self.target(dispatch);
        body(self);
        self.leave_scope(scope);
        self.routes.thrown = outer;
        let done = self.node(None);
        self.jump(done);
        self.resume(dispatch);
        for handler in handlers {
            if self.current.is_none() {
                break;
            }
            let scope = self.scope();
            let next = self.node(None);
            select(self, &handler, next);
            self.routes.thrown = outer;
            if self.current.is_some() {
                handle(self, handler);
            }
            self.leave_scope(scope);
            self.jump(done);
            self.resume(next);
        }
        if let Some(unhandled) = self.current.take() {
            self.transfer(unhandled, outer, Edge::Exceptional);
        }
        self.resume(done);
    }

    /// Predeclare jumps within a lexical block. Forward labels stay in the
    /// regions active at each statement. Bound labels retain their original
    /// depth, so backward jumps unwind registrations made after the label.
    pub fn labeled_block<'n, T>(
        &mut self,
        items: &'n [T],
        label: impl Fn(&'n T) -> Option<(&'n Node, String)>,
        mut lower: impl FnMut(&mut Self, &'n T),
    ) {
        let scope = self.scope();
        let mut positions = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if let Some((n, name)) = label(item) {
                let node = self.node(Some(n));
                self.labels.push((name, self.target(node)));
                positions.push(index);
            }
        }
        let mut bound = 0;
        for (index, item) in items.iter().enumerate() {
            if positions.get(bound) == Some(&index) {
                let id = self.labels[scope.labels + bound].1.node;
                self.join(id);
                if self.current.is_none() {
                    self.pending_labels = true;
                    self.current = Some(id);
                }
                bound += 1;
            } else {
                let before = self.depth();
                lower(self, item);
                let after = self.depth();
                if before != after {
                    for (_, target) in &mut self.labels[scope.labels + bound..] {
                        target.depth = after;
                    }
                }
            }
        }
        self.leave_scope(scope);
    }

    /// Nested switches may use the same label keys.
    pub fn with_jump_table(
        &mut self,
        table: BTreeMap<String, CfgTarget>,
        body: impl FnOnce(&mut Self),
    ) {
        self.jump_tables.push(table);
        body(self);
        self.jump_tables.pop();
    }

    pub fn label(&self, name: &str) -> Option<CfgTarget> {
        self.jump_tables
            .last()
            .and_then(|table| table.get(name))
            .copied()
            .or_else(|| {
                self.labels
                    .iter()
                    .rev()
                    .find(|(s, _)| s == name)
                    .map(|p| p.1)
            })
    }
}
