//! Green nodes are stored in postorder. A run of complete list iterations
//! occupies one contiguous range in each arena array, plus a second range
//! for the list's own child slots. Keep that layout identical to a fresh sink.
use super::{ListTrace, ListWindow, Point};
use crate::{
    BoundaryEntry, BoundaryStubData, BoundaryTable, DecodedSlot, DualViewOutput, GreenArena,
    GreenSubtree, LigninFileTree, LocalAstIdMap, NodeHeader, TaggedSlot, TokenData, TreeSinkConfig,
    TriviaData, compute_structural_digest,
};
use lignin_base::{BoundaryId, LocalNodeIndex, NodeId, TextRange, TextSize};
use std::sync::Arc;

// All offsets refer to the first element on the right of a seam.
// Slot offsets for descendants and for the list itself are distinct.
#[derive(Clone, Copy)]
struct Cut {
    node: usize,
    slot: usize,
    child: usize,
    token: usize,
    trivia: usize,
    text: usize,
    spaces: usize,
    external: usize,
}

fn first_token(arena: &GreenArena, slot: TaggedSlot) -> Option<usize> {
    match slot.decode() {
        DecodedSlot::LocalNode(n) => arena
            .node_slots(NodeId(n))
            .iter()
            .find_map(|s| first_token(arena, *s)),
        DecodedSlot::LocalToken(t) => Some(t as usize),
        _ => None,
    }
}

impl Cut {
    fn at(
        arena: &GreenArena,
        list: NodeId,
        table: &BoundaryTable,
        point: Point,
        offset: usize,
    ) -> Option<Self> {
        let children = arena.node_slots_range(list);
        if offset == 0 || offset >= children.len() {
            return None;
        }
        let child = children.start + offset;
        let DecodedSlot::LocalNode(last) = arena.slots[child - 1].decode() else {
            return None;
        };
        let node = last as usize + 1;
        let slot = arena.nodes[last as usize].slots_end as usize;
        let token = first_token(arena, *arena.slots.get(child)?)?;
        let text = arena.token_text_range(token as u32).start;
        let trivia = arena.token_trivia_range(token as u32).start;
        let spaces = trivia
            .checked_sub(1)
            .map_or(0, |i| arena.trivia[i].trivia_text_end() as usize);
        let external = table
            .entries
            .partition_point(|e| e.lex_range.start().0 < point.pos);
        Some(Self {
            node,
            slot,
            child,
            token,
            trivia,
            text,
            spaces,
            external,
        })
    }

    fn relocate(self, target: Self, slot: TaggedSlot) -> TaggedSlot {
        let offset = match slot.tag() {
            TaggedSlot::TAG_LOCAL_NODE => target.node.wrapping_sub(self.node),
            TaggedSlot::TAG_LOCAL_TOKEN => target.token.wrapping_sub(self.token),
            TaggedSlot::TAG_EXTERNAL => target.external.wrapping_sub(self.external),
            _ => return slot,
        };
        TaggedSlot(slot.0.wrapping_add(offset as u32))
    }
}

fn splice_text(old: &str, a: usize, b: usize, new: &str, x: usize, y: usize) -> Box<str> {
    let mut s = String::with_capacity(old.len() - (b - a) + y - x);
    s.push_str(&old[..a]);
    s.push_str(&new[x..y]);
    s.push_str(&old[b..]);
    s.into_boxed_str()
}

pub(super) fn splice(
    window: &ListWindow<'_>,
    part: &DualViewOutput,
    trace: &ListTrace,
    cfg: TreeSinkConfig<'_>,
) -> Option<(LigninFileTree, NodeId)> {
    let reuse = window.reuse;
    let index = window.index;
    let old = &reuse.previous.live_root.arena;
    let new = &part.live_root.arena;
    let (patch, erased_delta) = Patch::plan(window, part, trace, cfg)?;
    let entries = patch.boundaries(window, part)?;
    let old_erased = &reuse.previous.erased_skeleton.arena;
    let new_erased = &part.erased_skeleton.arena;
    let list = index.node;
    let root = reuse.previous.live_root.node;
    let next_root = NodeId((root.0 as usize - patch.b.node + patch.join.node) as u32);
    let next_list = NodeId((list.0 as usize - patch.b.node + patch.join.node) as u32);
    let nodes = patch.nodes(old, new, list, root, i32::try_from(reuse.delta).ok()?)?;
    let slots = patch.slots(old, new, list);
    let live_root = GreenSubtree {
        node: next_root,
        arena: Arc::new(patch.live_arena(old, new, nodes, slots, &entries)),
    };
    let erased_skeleton = if entries.is_empty() {
        live_root.clone()
    } else {
        // Erasing bodies can change both lengths and context flags, but
        // does not change the order of local nodes, slots or tokens.
        let nodes = patch.nodes(old_erased, new_erased, list, root, erased_delta)?;
        let a = &live_root.arena;
        let slots = a
            .slots
            .iter()
            .map(|&s| {
                if s.tag() == TaggedSlot::TAG_EXTERNAL {
                    TaggedSlot::boundary_stub(s.index())
                } else {
                    s
                }
            })
            .collect::<Box<[_]>>();
        let stubs = entries
            .iter()
            .map(|e| BoundaryStubData {
                boundary_id: e.id,
                rule_id: e.rule_id,
            })
            .collect::<Box<[_]>>();
        live_root.with_erased_bodies(nodes, slots, stubs)
    };
    let ids = patch.ids(
        &reuse.previous.skeleton_ast_ids,
        &part.skeleton_ast_ids,
        old,
        new,
        index.width,
    )?;
    Some((
        LigninFileTree {
            live_root,
            erased_skeleton,
            skeleton_ast_ids: Arc::new(ids),
            boundaries: Arc::new(BoundaryTable {
                entries,
                list: None,
            }),
            diagnostics: Arc::from([]),
        },
        next_list,
    ))
}

// Replace old [a, b) with local [x, y). The old suffix begins at join
// in the result. Node arrays are postorder, AST identities are preorder.
#[derive(Clone, Copy)]
struct Patch {
    a: Cut,
    b: Cut,
    x: Cut,
    y: Cut,
    join: Cut,
}

impl Patch {
    fn plan(
        window: &ListWindow<'_>,
        part: &DualViewOutput,
        trace: &ListTrace,
        cfg: TreeSinkConfig<'_>,
    ) -> Option<(Self, i32)> {
        let reuse = window.reuse;
        let index = window.index;
        let old = &reuse.previous.live_root.arena;
        let new = &part.live_root.arena;
        let old_cut = |i: usize| {
            Cut::at(
                old,
                index.node,
                &reuse.previous.boundaries,
                index.points[i],
                i * index.width,
            )
        };
        let new_cut = |i: usize| {
            Cut::at(
                new,
                part.live_root.node,
                &part.boundaries,
                trace.points[i],
                i * trace.width,
            )
        };
        let a = old_cut(window.from)?;
        let b = old_cut(window.to)?;
        let x = new_cut(1)?;
        let y = new_cut(trace.points.len() - 2)?;
        // A changed context mask would need propagation through context-reset
        // ancestors. The ordinary parser handles that case.
        let measure = |arena: &GreenArena, left: Cut, right: Cut| {
            let mut len = 0isize;
            let mut mask = 0;
            for slot in &arena.slots[left.child..right.child] {
                match slot.decode() {
                    DecodedSlot::LocalNode(i) => {
                        let h = arena.nodes[i as usize];
                        len += h.text_len as isize;
                        mask |= h.ctx_hazard_mask();
                    }
                    DecodedSlot::LocalToken(i) => {
                        len += arena.token_byte_len(i, cfg.static_token_text).0 as isize
                    }
                    _ => return None,
                }
            }
            Some((len, mask))
        };
        let (old_len, old_mask) = measure(old, a, b)?;
        let (new_len, new_mask) = measure(new, x, y)?;
        if new_len - old_len != reuse.delta || new_mask != old_mask {
            return None;
        }

        let old_erased = &reuse.previous.erased_skeleton.arena;
        let new_erased = &part.erased_skeleton.arena;
        let (old_erased_len, old_erased_mask) = measure(old_erased, a, b)?;
        let (new_erased_len, new_erased_mask) = measure(new_erased, x, y)?;
        if new_erased_mask != old_erased_mask {
            return None;
        }
        let join = Cut {
            node: a.node + (y.node - x.node),
            slot: a.slot + (y.slot - x.slot),
            child: a.child + (y.child - x.child),
            token: a.token + (y.token - x.token),
            trivia: a.trivia + (y.trivia - x.trivia),
            text: a.text + (y.text - x.text),
            spaces: a.spaces + (y.spaces - x.spaces),
            external: a.external + (y.external - x.external),
        };
        if old.token_text.len() - b.text + join.text >= cfg.max_token_text_bytes
            || old.trivia.len() - b.trivia + join.trivia >= cfg.max_trivia_count
            || old.trivia_text.len() - b.spaces + join.spaces > TriviaData::MAX_ARENA_TRIVIA_TEXT
        {
            return None;
        }

        let delta = i32::try_from(new_erased_len - old_erased_len).ok()?;
        Some((Self { a, b, x, y, join }, delta))
    }

    fn boundaries(
        self,
        window: &ListWindow<'_>,
        part: &DualViewOutput,
    ) -> Option<Box<[BoundaryEntry]>> {
        let Self { a, b, x, y, join } = self;
        let reuse = window.reuse;
        let before = &reuse.previous.boundaries.entries;
        let changed = &part.boundaries.entries[x.external..y.external];
        // Anchors must have occurrence zero. A collision can change the identity
        // of a later declaration, so re-run the normal anchor counter in that case.
        let mut outside = before[..a.external].iter().chain(&before[b.external..]);
        let collision = if changed.len() <= 8 {
            changed
                .iter()
                .any(|e| outside.clone().any(|other| other.id == e.id))
        } else {
            // A pasted block may contain thousands of declarations.
            let ids = changed
                .iter()
                .map(|e| e.id)
                .collect::<std::collections::HashSet<_>>();
            outside.any(|e| ids.contains(&e.id))
        };
        if collision {
            return None;
        }
        let mut entries = Vec::with_capacity(join.external + before.len() - b.external);
        entries.extend_from_slice(&before[..a.external]);
        entries.extend_from_slice(changed);
        let shift = |v: u32| (v as isize + reuse.delta) as u32;
        let range =
            |r: TextRange| TextRange::new(TextSize(shift(r.start().0)), TextSize(shift(r.end().0)));
        entries.extend(before[b.external..].iter().cloned().map(|mut e| {
            e.lex_range = range(e.lex_range);
            e.tight_range = range(e.tight_range);
            e
        }));
        Some(entries.into_boxed_slice())
    }

    fn live_arena(
        self,
        old: &GreenArena,
        new: &GreenArena,
        nodes: Box<[NodeHeader]>,
        slots: Box<[TaggedSlot]>,
        entries: &[BoundaryEntry],
    ) -> GreenArena {
        let Self { a, b, x, y, join } = self;
        let externals = entries
            .iter()
            .map(|e| e.subtree.clone())
            .collect::<Box<[_]>>();

        let mut tokens = Vec::with_capacity(old.tokens.len() - b.token + join.token);
        tokens.extend_from_slice(&old.tokens[..a.token]);
        let mut trivia = Vec::with_capacity(old.trivia.len() - b.trivia + join.trivia);
        trivia.extend_from_slice(&old.trivia[..a.trivia]);
        for (arena, base, dest, token_end, trivia_end) in [
            (new, x, a, y.token, y.trivia),
            (old, b, join, old.tokens.len(), old.trivia.len()),
        ] {
            // Both packed offsets are monotone. Subtracting the start
            // cannot borrow across fields, and plan() checked that the
            // final offsets fit, so adding the destination cannot carry.
            let origin = TokenData::new(0, 0, base.text as u32, base.trivia as u32);
            let target = TokenData::new(0, 0, dest.text as u32, dest.trivia as u32);
            tokens.extend(
                arena.tokens[base.token..token_end]
                    .iter()
                    .map(|t| TokenData(t.0 - origin.0 + target.0)),
            );
            trivia.extend(
                arena.trivia[base.trivia..trivia_end]
                    .iter()
                    .map(|t| TriviaData(t.0 - base.spaces as u32 + dest.spaces as u32)),
            );
        }
        let token_text = splice_text(
            &old.token_text,
            a.text,
            b.text,
            &new.token_text,
            x.text,
            y.text,
        );
        let trivia_text = splice_text(
            &old.trivia_text,
            a.spaces,
            b.spaces,
            &new.trivia_text,
            x.spaces,
            y.spaces,
        );

        let structural_digest = compute_structural_digest(
            &nodes,
            &slots,
            &tokens,
            &trivia,
            &token_text,
            &trivia_text,
            &externals,
            &[],
        );
        GreenArena {
            structural_digest,
            nodes,
            slots,
            tokens: tokens.into_boxed_slice(),
            trivia: trivia.into_boxed_slice(),
            token_text,
            trivia_text,
            externals,
            boundary_stubs: Box::new([]),
        }
    }

    fn slots(self, old: &GreenArena, new: &GreenArena, list: NodeId) -> Box<[TaggedSlot]> {
        let Self { a, b, x, y, join } = self;
        let list_slots = old.node_slots_range(list);
        let mut slots = Vec::with_capacity(
            old.slots.len() - b.slot + join.slot - (b.child - a.child) + (y.child - x.child),
        );
        slots.extend_from_slice(&old.slots[..a.slot]);
        slots.extend(new.slots[x.slot..y.slot].iter().map(|s| x.relocate(a, *s)));
        slots.extend(
            old.slots[b.slot..list_slots.start]
                .iter()
                .map(|s| b.relocate(join, *s)),
        );
        slots.extend_from_slice(&old.slots[list_slots.start..a.child]);
        slots.extend(
            new.slots[x.child..y.child]
                .iter()
                .map(|s| x.relocate(a, *s)),
        );
        slots.extend(
            old.slots[b.child..list_slots.end]
                .iter()
                .map(|s| b.relocate(join, *s)),
        );
        // Ancestor slots can point to either side of the edit.
        slots.extend(old.slots[list_slots.end..].iter().map(|&s| {
            let i = s.index() as usize;
            match s.tag() {
                TaggedSlot::TAG_LOCAL_NODE if i >= b.node => b.relocate(join, s),
                TaggedSlot::TAG_LOCAL_TOKEN if i >= b.token => b.relocate(join, s),
                TaggedSlot::TAG_EXTERNAL if i >= b.external => b.relocate(join, s),
                _ => s,
            }
        }));

        slots.into_boxed_slice()
    }

    fn nodes(
        self,
        old: &GreenArena,
        new: &GreenArena,
        list: NodeId,
        root: NodeId,
        delta: i32,
    ) -> Option<Box<[NodeHeader]>> {
        let Self { a, b, x, y, join } = self;
        let mut nodes = Vec::with_capacity(old.nodes.len() - b.node + join.node);
        nodes.extend_from_slice(&old.nodes[..a.node]);
        nodes.extend(new.nodes[x.node..y.node].iter().copied().map(|mut h| {
            h.slots_end = h.slots_end - x.slot as u32 + a.slot as u32;
            h
        }));
        let list_id = list.0 as usize;
        let mut ancestor = list;
        for (i, &h) in old.nodes.iter().enumerate().skip(b.node) {
            let mut moved = h;
            moved.slots_end = h.slots_end - b.slot as u32 + join.slot as u32;
            if i >= list_id {
                moved.slots_end =
                    moved.slots_end - (b.child - a.child) as u32 + (y.child - x.child) as u32;
                if i == list_id
                    || old
                        .node_slots(NodeId(i as u32))
                        .contains(&TaggedSlot::local_node(ancestor.0))
                {
                    moved.text_len = h.text_len.checked_add_signed(delta)?;
                    ancestor = NodeId(i as u32);
                }
            }
            nodes.push(moved);
        }
        if ancestor != root {
            return None;
        }
        Some(nodes.into_boxed_slice())
    }

    fn ids(
        self,
        old: &LocalAstIdMap,
        new: &LocalAstIdMap,
        arena: &GreenArena,
        piece: &GreenArena,
        width: usize,
    ) -> Option<LocalAstIdMap> {
        let Self { a, b, x, y, join } = self;
        let local = |ids: &LocalAstIdMap, arena: &GreenArena, cut: Cut| {
            let DecodedSlot::LocalNode(node) = arena.slots[cut.child + width - 1].decode() else {
                return None;
            };
            Some(ids.local_of(NodeId(node))?.0 as usize)
        };
        let start = local(old, arena, a)?;
        let insert = local(new, piece, x)?;
        let stop = start + (b.node - a.node);
        let limit = insert + (y.node - x.node);
        if stop != local(old, arena, b)? || limit != local(new, piece, y)? {
            return None;
        }
        let count = old.node_to_local.len() - b.node + join.node;
        let delta = (join.node as u32).wrapping_sub(b.node as u32);
        let mut node_to_local = Vec::with_capacity(count);
        node_to_local.extend_from_slice(&old.node_to_local[..a.node]);
        node_to_local.extend(
            new.node_to_local[x.node..y.node]
                .iter()
                .map(|id| LocalNodeIndex(id.0 - insert as u32 + start as u32)),
        );
        // Ancestors follow the list in postorder but precede its items
        // in preorder, so only shift IDs that actually follow the edit.
        node_to_local.extend(old.node_to_local[b.node..].iter().map(|&id| {
            if id.0 >= stop as u32 {
                LocalNodeIndex(id.0.wrapping_add(delta))
            } else {
                id
            }
        }));
        let mut local_to_node = Vec::with_capacity(count);
        local_to_node.extend(old.local_to_node[..start].iter().map(|&id| {
            if id.0 >= b.node as u32 {
                NodeId(id.0.wrapping_add(delta))
            } else {
                id
            }
        }));
        local_to_node.extend(
            new.local_to_node[insert..limit]
                .iter()
                .map(|id| NodeId(id.0 - x.node as u32 + a.node as u32)),
        );
        local_to_node.extend(
            old.local_to_node[stop..]
                .iter()
                .map(|id| NodeId(id.0.wrapping_add(delta))),
        );
        Some(LocalAstIdMap {
            boundary: BoundaryId::ROOT,
            node_to_local: node_to_local.into_boxed_slice(),
            local_to_node: local_to_node.into_boxed_slice(),
        })
    }
}
