//! Restart a generated repetition at a clean item boundary. Parser positions
//! precede trivia. The extra item at each end lets the sink assign comments,
//! newlines and virtual tokens on both sides of the splice as in a full parse.
mod splice;

use std::sync::Arc;

use lignin_base::NodeId;
use smallvec::SmallVec;

use crate::abi::RecoveryBitmap;
use crate::{BoundaryReuseCtx, HostRuntime, LigninFileTree, TreeSink, TreeSinkConfig};

#[derive(Clone, Copy, Debug)]
struct Point {
    pos: u32,
    // Furthest byte inspected by the prefix, including lookahead, failed
    // alternatives and DFA transitions beyond the last accepting state.
    read_through: u32,
    prev_kind: u16,
}

#[derive(Clone, Debug)]
pub struct ListIndex {
    node: NodeId,
    kind: u16,
    width: usize,
    depth: u32,
    recovery: Option<RecoveryBitmap>,
    points: Box<[Point]>,
    /// Number of iterations actually parsed, including the two guards.
    /// None on a file-level parse.
    pub reparsed_items: Option<usize>,
}

impl ListIndex {
    /// An isolated leaf reparse consumes exactly the new boundary and keeps
    /// its exit state. Checkpoints never occur inside an external subtree.
    pub(super) fn replace_leaf(index: &mut Arc<Self>, start: u32, end: u32, delta: isize) {
        if delta == 0 && index.reparsed_items.is_none() {
            return;
        }
        let index = Arc::make_mut(index);
        index.reparsed_items = None;
        if delta == 0 {
            return;
        }
        let shift = |n: u32| (n as isize + delta) as u32;
        let first = index.points.partition_point(|p| p.read_through < start);
        for p in &mut index.points[first..] {
            p.read_through = shift(p.read_through.max(end));
            if p.pos >= end {
                p.pos = shift(p.pos);
            }
        }
    }

    /// The first checkpoint following a skipped body also covers any
    /// lookahead that would have been performed while parsing that body.
    pub(super) fn read_through(&self, end: u32) -> Option<u32> {
        let i = self.points.partition_point(|p| p.pos < end);
        Some(self.points.get(i)?.read_through)
    }
}

/// A parser only retains the largest eligible list in the file. Most lists
/// are short and do not allocate an index or change the green tree format.
pub struct ListTrace {
    kind: u16,
    width: usize,
    depth: u32,
    recovery: Option<RecoveryBitmap>,
    points: SmallVec<[Point; 8]>,
    event_start: usize,
    valid: bool,
}

impl ListTrace {
    pub fn new(kind: u16, width: usize, rt: &HostRuntime, top_level: bool) -> Self {
        Self {
            kind,
            width,
            depth: rt.call_depth,
            recovery: rt.recovery_stack.last().copied(),
            points: SmallVec::new(),
            event_start: rt.events.len(),
            valid: top_level,
        }
    }

    #[inline]
    pub fn record(&mut self, pos: usize, read_through: usize, rt: &HostRuntime) {
        if !self.valid {
            return;
        }
        if rt.has_local_state()
            || !rt.layout_stack.is_empty()
            || rt.lex_mode != 0
            || rt.ctx_mask != 0
            || self.points.last().is_some_and(|p| p.pos as usize >= pos)
        {
            self.valid = false;
            return;
        }
        self.points.push(Point {
            pos: pos as u32,
            read_through: read_through.max(pos) as u32,
            prev_kind: rt.prev_kind,
        });
    }

    /// A failed speculative branch can discard an entire list.
    pub fn rolled_back(&self, rt: &HostRuntime) -> bool {
        self.event_start >= rt.events.len()
    }

    pub fn consider(self, best: &mut Option<Self>) {
        if self.valid
            && self.points.len() > 8
            && best
                .as_ref()
                .is_none_or(|b| self.points.len() > b.points.len())
        {
            *best = Some(self);
        }
    }

    pub fn install(self, tree: &mut LigninFileTree) {
        let arena = &tree.live_root.arena;
        if !tree.diagnostics.is_empty()
            || tree.live_root.header().has_error()
            || tree.live_root.header().is_incomplete()
            || !flat(&tree.live_root, &tree.erased_skeleton, &tree.boundaries)
        {
            return;
        }
        let count = (self.points.len() - 1) * self.width;
        let mut candidates = arena.nodes.iter().enumerate().filter_map(|(i, h)| {
            let node = NodeId(i as u32);
            (h.kind == self.kind && h.is_list() && arena.node_slots(node).len() == count)
                .then_some(node)
        });
        let Some(node) = candidates.next() else {
            return;
        };
        if candidates.next().is_some() {
            return;
        }
        Arc::make_mut(&mut tree.boundaries).list = Some(Arc::new(ListIndex {
            node,
            kind: self.kind,
            width: self.width,
            depth: self.depth,
            recovery: self.recovery,
            points: self.points.into_vec().into_boxed_slice(),
            reparsed_items: None,
        }));
    }
}

// One external per erased block, in source order. Nested boundaries and
// overflow arenas use the normal parser which also handles shared anchors.
fn flat(
    root: &crate::GreenSubtree,
    skeleton: &crate::GreenSubtree,
    table: &crate::BoundaryTable,
) -> bool {
    let arena = &root.arena;
    arena.boundary_stubs.is_empty()
        && arena.externals.len() == table.entries.len()
        && arena
            .externals
            .iter()
            .zip(&table.entries)
            .all(|(ext, e)| Arc::ptr_eq(&ext.arena, &e.subtree.arena) && ext.node == e.subtree.node)
        && arena.nodes.len() == skeleton.arena.nodes.len()
        && arena.slots.len() == skeleton.arena.slots.len()
        && table.entries.len() == skeleton.arena.boundary_stubs.len()
}

pub struct ListWindow<'a> {
    reuse: &'a BoundaryReuseCtx,
    index: &'a ListIndex,
    // Half-open range of old iterations being replaced, guards excluded.
    from: usize,
    to: usize,
}

impl BoundaryReuseCtx {
    pub fn list_window(&self, source: &str) -> Option<ListWindow<'_>> {
        let index = self.previous.boundaries.list.as_deref()?;
        let points = &index.points;
        // Include an unchanged neighbor on each side inside the replacement
        // too. Changing leading trivia can modify the previous token.
        let from = points
            .partition_point(|p| p.read_through < self.range.start().0)
            .checked_sub(2)?;
        let to = points.partition_point(|p| p.pos <= self.range.end().0) + 1;
        if from == 0
            || to + 1 >= points.len()
            || from >= to
            || self
                .previous
                .live_root
                .text_len()
                .0
                .checked_add_signed(i32::try_from(self.delta).ok()?)? as usize
                != source.len()
            || !source.is_char_boundary(points[from - 1].pos as usize)
        {
            return None;
        }
        Some(ListWindow {
            reuse: self,
            index,
            from,
            to,
        })
    }
}

impl<'a> ListWindow<'a> {
    pub fn kind(&self) -> u16 {
        self.index.kind
    }

    pub fn begin(&self, rt: &mut HostRuntime) -> usize {
        let point = self.index.points[self.from - 1];
        rt.prev_kind = point.prev_kind;
        rt.call_depth = self.index.depth;
        rt.recovery_stack.extend(self.index.recovery);
        point.pos as usize
    }

    /// Unchanged guards can contain expensive function bodies. Let the
    /// existing boundary parser verify their anchors and entry states.
    pub fn reuse_index(&self) -> crate::Tier2ReuseIndex<&'a crate::BoundaryTable> {
        let table = self.reuse.previous.boundaries.as_ref();
        let start = self.index.points[self.from - 1].pos;
        let mut index =
            crate::Tier2ReuseIndex::new(table, self.reuse.range.end().0, self.reuse.delta);
        index.cursor = table
            .entries
            .partition_point(|e| e.lex_range.start().0 < start);
        index.prefix_end = self.index.points[self.from + 1].pos;
        index
    }

    pub fn stop(&self) -> usize {
        (self.index.points[self.to + 1].pos as isize + self.reuse.delta) as usize
    }

    pub fn finish(
        &self,
        source: &str,
        trace: ListTrace,
        rt: &HostRuntime,
        cfg: TreeSinkConfig<'_>,
    ) -> Option<LigninFileTree> {
        if !trace.valid
            || trace.points.len() < 5
            || rt.trap.is_some()
            || trace.width != self.index.width
            || trace.kind != self.index.kind
            || rt.call_depth != self.index.depth
            || rt.recovery_stack.last().copied() != self.index.recovery
        {
            return None;
        }
        let old = &self.index.points;
        let local = &trace.points;
        let end = local.len() - 2;
        let delta = self.reuse.delta;
        // Require convergence before the right guard and again after it.
        for (prev, next, shift) in [
            (self.from, 1, 0),
            (self.to - 1, end - 1, delta),
            (self.to, end, delta),
            (self.to + 1, end + 1, delta),
        ] {
            if old[prev].pos as isize + shift != local[next].pos as isize
                || old[prev].prev_kind != local[next].prev_kind
            {
                return None;
            }
        }
        let part = TreeSink::build_dual_view(
            source,
            &rt.events,
            &rt.boundary_metas,
            &rt.reused_boundaries,
            cfg,
        );
        if !part.diagnostics.is_empty()
            || part.live_root.header().has_error()
            || part.live_root.header().is_incomplete()
            || !flat(&part.live_root, &part.erased_skeleton, &part.boundaries)
            || part.live_root.arena.node_slots(part.live_root.node).len()
                != (local.len() - 1) * trace.width
        {
            return None;
        }
        let (mut tree, node) = splice::splice(self, &part, &trace, cfg)?;
        let mut points = Vec::with_capacity(old.len() - (self.to - self.from) + end - 1);
        points.extend_from_slice(&old[..=self.from]);
        let mut frontier = old[self.from].read_through;
        for &p in &local[2..=end] {
            frontier = frontier.max(p.read_through);
            points.push(Point {
                read_through: frontier,
                ..p
            });
        }
        for p in &old[self.to + 1..] {
            frontier = frontier.max((p.read_through as isize + delta) as u32);
            points.push(Point {
                pos: (p.pos as isize + delta) as u32,
                read_through: frontier,
                prev_kind: p.prev_kind,
            });
        }
        Arc::make_mut(&mut tree.boundaries).list = Some(Arc::new(ListIndex {
            node,
            kind: trace.kind,
            width: trace.width,
            depth: trace.depth,
            recovery: trace.recovery,
            points: points.into_boxed_slice(),
            reparsed_items: Some(local.len() - 1),
        }));
        Some(tree)
    }
}
