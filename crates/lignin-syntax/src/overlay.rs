//! Copy-on-write tree rewrites and linear-time overlay compaction.

use std::collections::BTreeMap;
use std::sync::Arc;

use lignin_base::{BoundaryId, CanonicalAstId, FileId, LocalNodeIndex, NodeId};

use crate::ast_id::LocalAstIdMap;
use crate::green::{
    BoundaryStubData, DecodedSlot, GreenArena, GreenSubtree, NodeHeader, TaggedSlot, TokenData,
    TriviaData, compute_structural_digest,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeOrigin {
    Preserved(CanonicalAstId),
    ReplacedFrom {
        old_id: CanonicalAstId,
        allow_rebind: bool,
    },
    Synthesized,
}

#[derive(Clone, Debug)]
pub struct RewriteOriginMap {
    pub boundary_id: BoundaryId,
    pub origins: Box<[NodeOrigin]>,
    pub renamed_boundaries: Box<[(BoundaryId, BoundaryId)]>,
}

/// Overlay depth at which automatic compaction runs.
pub const OVERLAY_COMPACT_THRESHOLD: usize = 4;

/// Copies only the paths affected by edits and shares unchanged siblings through external slots.
pub struct OverlayBuilder {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub replacements: BTreeMap<LocalNodeIndex, (GreenSubtree, bool)>,
    pub renamed_boundaries: Vec<(BoundaryId, BoundaryId)>,
    /// Identifies nodes that reset `ctx_hazard_mask` during bottom-up compaction.
    pub is_ctx_reset_kind: fn(u16) -> bool,
    /// ID maps for external subtrees, so moved nodes retain their `Preserved` origins.
    pub external_ast_ids:
        BTreeMap<lignin_base::StructuralDigest128, (BoundaryId, Arc<LocalAstIdMap>)>,
    /// Current overlay depth. Reaching the threshold triggers compaction.
    pub overlay_depth: usize,
}

impl OverlayBuilder {
    pub fn new(file_id: FileId, boundary_id: BoundaryId) -> Self {
        Self {
            file_id,
            boundary_id,
            replacements: BTreeMap::new(),
            renamed_boundaries: Vec::new(),
            is_ctx_reset_kind: |_| false,
            external_ast_ids: BTreeMap::new(),
            overlay_depth: 0,
        }
    }

    pub fn replace(
        &mut self,
        target: LocalNodeIndex,
        replacement: GreenSubtree,
        allow_rebind: bool,
    ) {
        self.replacements
            .insert(target, (replacement, allow_rebind));
    }

    pub fn record_boundary_rename(&mut self, old_id: BoundaryId, new_id: BoundaryId) {
        self.renamed_boundaries.push((old_id, new_id));
    }

    pub fn register_external_ast_ids(
        &mut self,
        digest: lignin_base::StructuralDigest128,
        boundary_id: BoundaryId,
        ast_ids: Arc<LocalAstIdMap>,
    ) {
        self.external_ast_ids.insert(digest, (boundary_id, ast_ids));
    }

    /// Builds a copy-on-write `GreenArena` that shares unchanged siblings through
    /// `TaggedSlot::External`.
    pub fn build_cow_overlay(
        &mut self,
        root: &GreenSubtree,
        old_ast_ids: &LocalAstIdMap,
        static_text: fn(u16) -> Option<&'static str>,
    ) -> GreenSubtree {
        if self.replacements.is_empty() {
            return root.clone();
        }
        self.overlay_depth += 1;
        if self.overlay_depth >= OVERLAY_COMPACT_THRESHOLD {
            let (compacted, _, _) = compact_with_origin_map(root, old_ast_ids, self, static_text);
            self.overlay_depth = 0;
            return compacted;
        }
        let mut nodes = Vec::new();
        let mut slots = Vec::new();
        let mut externals = Vec::new();
        let mut tokens = Vec::new();
        let mut trivia = Vec::new();
        let mut token_text = String::new();
        let mut trivia_text = String::new();
        let mut boundary_stubs = Vec::new();

        #[allow(clippy::too_many_arguments)]
        fn copy_path(
            sub: &GreenSubtree,
            old_ast_ids: &LocalAstIdMap,
            reps: &BTreeMap<LocalNodeIndex, (GreenSubtree, bool)>,
            is_ctx_reset_kind: fn(u16) -> bool,
            static_text: fn(u16) -> Option<&'static str>,
            nodes: &mut Vec<NodeHeader>,
            slots: &mut Vec<TaggedSlot>,
            externals: &mut Vec<GreenSubtree>,
            tokens: &mut Vec<TokenData>,
            trivia: &mut Vec<TriviaData>,
            token_text: &mut String,
            trivia_text: &mut String,
            boundary_stubs: &mut Vec<BoundaryStubData>,
        ) -> (TaggedSlot, u32, u8) {
            if let Some(local) = old_ast_ids.local_of(sub.node)
                && let Some((rep, _)) = reps.get(&local)
            {
                let ext_idx = externals.len() as u32;
                let len = rep.text_len().0;
                let haz = rep.header().ctx_hazard_mask();
                externals.push(rep.clone());
                return (TaggedSlot::external(ext_idx), len, haz);
            }
            // Check if any descendant has a replacement
            let mut has_dirty_desc = false;
            let mut stack = vec![sub.node];
            while let Some(nid) = stack.pop() {
                if let Some(l) = old_ast_ids.local_of(nid)
                    && reps.contains_key(&l)
                {
                    has_dirty_desc = true;
                    break;
                }
                for s in sub.arena.node_slots(nid) {
                    if let DecodedSlot::LocalNode(c) = s.decode() {
                        stack.push(NodeId(c));
                    }
                }
            }
            if !has_dirty_desc {
                let ext_idx = externals.len() as u32;
                let len = sub.text_len().0;
                let haz = sub.header().ctx_hazard_mask();
                externals.push(sub.clone());
                return (TaggedSlot::external(ext_idx), len, haz);
            }
            let arena = &sub.arena;
            let hdr = arena.nodes[sub.node.0 as usize];
            let mut child_slots = Vec::new();
            let mut text_len = 0u32;
            let mut child_haz = 0u8;
            for s in arena.node_slots(sub.node) {
                match s.decode() {
                    DecodedSlot::Empty => child_slots.push(TaggedSlot::empty()),
                    DecodedSlot::MissingRequired => {
                        child_slots.push(TaggedSlot::missing_required())
                    }
                    DecodedSlot::LocalNode(c) => {
                        let csub = GreenSubtree {
                            arena: Arc::clone(arena),
                            node: NodeId(c),
                        };
                        let (cs, clen, chaz) = copy_path(
                            &csub,
                            old_ast_ids,
                            reps,
                            is_ctx_reset_kind,
                            static_text,
                            nodes,
                            slots,
                            externals,
                            tokens,
                            trivia,
                            token_text,
                            trivia_text,
                            boundary_stubs,
                        );
                        child_slots.push(cs);
                        text_len += clen;
                        child_haz |= chaz;
                    }
                    DecodedSlot::External(e) => {
                        let ext = &arena.externals[e as usize];
                        let ext_idx = externals.len() as u32;
                        text_len += ext.text_len().0;
                        child_haz |= ext.header().ctx_hazard_mask();
                        externals.push(ext.clone());
                        child_slots.push(TaggedSlot::external(ext_idx));
                    }
                    DecodedSlot::LocalToken(tok_idx) => {
                        let tok = arena.tokens[tok_idx as usize];
                        let (lead, trail) = arena.split_token_trivia(tok_idx);
                        for i in lead {
                            let td = arena.trivia[i];
                            let s_txt = arena.trivia_str(i);
                            trivia_text.push_str(s_txt);
                            text_len += s_txt.len() as u32;
                            trivia.push(TriviaData::new(
                                crate::green::TriviaKind::from_u8(td.kind()),
                                false,
                                trivia_text.len() as u32,
                            ));
                        }
                        let tok_txt = arena.token_str(tok_idx, static_text);
                        if tok.has_dynamic_text() {
                            token_text.push_str(tok_txt);
                        }
                        text_len += tok_txt.len() as u32;
                        for i in trail {
                            let td = arena.trivia[i];
                            let s_txt = arena.trivia_str(i);
                            trivia_text.push_str(s_txt);
                            text_len += s_txt.len() as u32;
                            trivia.push(TriviaData::new(
                                crate::green::TriviaKind::from_u8(td.kind()),
                                true,
                                trivia_text.len() as u32,
                            ));
                        }
                        let new_tok_idx = tokens.len() as u32;
                        tokens.push(TokenData::new(
                            tok.kind(),
                            tok.flags(),
                            token_text.len() as u32,
                            trivia.len() as u32,
                        ));
                        child_slots.push(TaggedSlot::local_token(new_tok_idx));
                    }
                    DecodedSlot::BoundaryStub(st) => {
                        let idx = boundary_stubs.len() as u32;
                        boundary_stubs.push(arena.boundary_stubs[st as usize]);
                        child_slots.push(TaggedSlot::boundary_stub(idx));
                    }
                }
            }
            let ctx_haz = if is_ctx_reset_kind(hdr.kind) {
                0
            } else {
                child_haz
            };
            let nid = NodeId(nodes.len() as u32);
            slots.extend_from_slice(&child_slots);
            nodes.push(NodeHeader::new(
                hdr.kind,
                (hdr.flags & 0x00FF) as u8,
                ctx_haz,
                text_len,
                slots.len() as u32,
            ));
            (TaggedSlot::local_node(nid.0), text_len, ctx_haz)
        }

        let (root_slot, _, _) = copy_path(
            root,
            old_ast_ids,
            &self.replacements,
            self.is_ctx_reset_kind,
            static_text,
            &mut nodes,
            &mut slots,
            &mut externals,
            &mut tokens,
            &mut trivia,
            &mut token_text,
            &mut trivia_text,
            &mut boundary_stubs,
        );
        if let DecodedSlot::External(ext_idx) = root_slot.decode() {
            return externals[ext_idx as usize].clone();
        }
        let root_node = match root_slot.decode() {
            DecodedSlot::LocalNode(n) => NodeId(n),
            _ => NodeId(0),
        };
        let digest = compute_structural_digest(
            &nodes,
            &slots,
            &tokens,
            &trivia,
            &token_text,
            &trivia_text,
            &externals,
            &boundary_stubs,
        );
        GreenSubtree {
            arena: Arc::new(GreenArena {
                structural_digest: digest,
                nodes: nodes.into_boxed_slice(),
                slots: slots.into_boxed_slice(),
                tokens: tokens.into_boxed_slice(),
                trivia: trivia.into_boxed_slice(),
                token_text: token_text.into_boxed_str(),
                trivia_text: trivia_text.into_boxed_str(),
                externals: externals.into_boxed_slice(),
                boundary_stubs: boundary_stubs.into_boxed_slice(),
            }),
            node: root_node,
        }
    }
}

/// Compacts the overlay into one `GreenArena` in linear time and returns a `RewriteOriginMap`
/// indexed by preorder `LocalNodeIndex`.
pub fn compact_with_origin_map<'s>(
    root: &GreenSubtree,
    old_ast_ids: &LocalAstIdMap,
    overlay: &OverlayBuilder,
    static_text: impl Fn(u16) -> Option<&'s str>,
) -> (GreenSubtree, LocalAstIdMap, RewriteOriginMap) {
    let mut c = Compactor {
        file_id: overlay.file_id,
        boundary_id: overlay.boundary_id,
        static_text: &static_text,
        is_ctx_reset_kind: overlay.is_ctx_reset_kind,
        external_ast_ids: &overlay.external_ast_ids,
        nodes: Vec::new(),
        slots: Vec::new(),
        tokens: Vec::new(),
        trivia: Vec::new(),
        token_text: String::new(),
        trivia_text: String::new(),
        boundary_stubs: Vec::new(),
        node_origins: Vec::new(),
        active: Default::default(),
    };

    let root_id = c.copy_node(
        root,
        Some((overlay.boundary_id, old_ast_ids)),
        Some(&overlay.replacements),
        None,
    );
    let digest = compute_structural_digest(
        &c.nodes,
        &c.slots,
        &c.tokens,
        &c.trivia,
        &c.token_text,
        &c.trivia_text,
        &[],
        &c.boundary_stubs,
    );
    let arena = Arc::new(GreenArena {
        structural_digest: digest,
        nodes: c.nodes.into_boxed_slice(),
        slots: c.slots.into_boxed_slice(),
        tokens: c.tokens.into_boxed_slice(),
        trivia: c.trivia.into_boxed_slice(),
        token_text: c.token_text.into_boxed_str(),
        trivia_text: c.trivia_text.into_boxed_str(),
        externals: Box::new([]),
        boundary_stubs: c.boundary_stubs.into_boxed_slice(),
    });
    let subtree = GreenSubtree {
        arena,
        node: root_id,
    };
    let ast_ids = LocalAstIdMap::build(overlay.boundary_id, &subtree);
    // Reorder node origins from postorder to match the preorder used by `LocalNodeIndex`.
    let mut origins = Vec::with_capacity(ast_ids.local_to_node.len());
    for &nid in ast_ids.local_to_node.iter() {
        origins.push(c.node_origins[nid.0 as usize].clone());
    }
    let origin_map = RewriteOriginMap {
        boundary_id: overlay.boundary_id,
        origins: origins.into_boxed_slice(),
        renamed_boundaries: overlay.renamed_boundaries.clone().into_boxed_slice(),
    };
    (subtree, ast_ids, origin_map)
}

struct Compactor<'a, 's> {
    file_id: FileId,
    boundary_id: BoundaryId,
    static_text: &'a dyn Fn(u16) -> Option<&'s str>,
    is_ctx_reset_kind: fn(u16) -> bool,
    external_ast_ids:
        &'a BTreeMap<lignin_base::StructuralDigest128, (BoundaryId, Arc<LocalAstIdMap>)>,
    nodes: Vec<NodeHeader>,
    slots: Vec<TaggedSlot>,
    tokens: Vec<TokenData>,
    trivia: Vec<TriviaData>,
    token_text: String,
    trivia_text: String,
    boundary_stubs: Vec<BoundaryStubData>,
    node_origins: Vec<NodeOrigin>,
    active: std::collections::BTreeSet<LocalNodeIndex>,
}

impl Compactor<'_, '_> {
    fn copy_node(
        &mut self,
        subtree: &GreenSubtree,
        old_ast_ids: Option<(BoundaryId, &LocalAstIdMap)>,
        replacements: Option<&BTreeMap<LocalNodeIndex, (GreenSubtree, bool)>>,
        override_origin: Option<NodeOrigin>,
    ) -> NodeId {
        let local_idx = old_ast_ids.and_then(|(bid, m)| m.local_of(subtree.node).map(|l| (bid, l)));
        if let (Some(reps), Some((bid, local))) = (replacements, local_idx)
            && bid == self.boundary_id
            && let Some((rep_tree, allow_rebind)) = reps.get(&local)
            && self.active.insert(local)
        {
            let old_id = CanonicalAstId::new(self.file_id, self.boundary_id, local);
            // For a replacement in the same arena, pass on the IDs and all replacements except
            // `local` so nested edits compose from the bottom up.
            let same_arena = Arc::ptr_eq(&rep_tree.arena, &subtree.arena);
            let nested_old = if same_arena {
                old_ast_ids
            } else {
                self.external_ast_ids
                    .get(&rep_tree.arena.structural_digest)
                    .map(|(ebid, map)| (*ebid, map.as_ref()))
            };
            let replaced = self.copy_node(
                rep_tree,
                nested_old,
                replacements,
                Some(NodeOrigin::ReplacedFrom {
                    old_id,
                    allow_rebind: *allow_rebind,
                }),
            );
            self.active.remove(&local);
            return replaced;
        }

        let origin = override_origin.unwrap_or_else(|| match local_idx {
            Some((bid, local)) => {
                NodeOrigin::Preserved(CanonicalAstId::new(self.file_id, bid, local))
            }
            None => NodeOrigin::Synthesized,
        });

        let arena = &subtree.arena;
        let hdr = arena.nodes[subtree.node.0 as usize];
        let mut child_slots = Vec::new();
        let mut text_len = 0u32;
        let mut child_ctx_hazard = 0u8;

        for slot in arena.node_slots(subtree.node) {
            match slot.decode() {
                DecodedSlot::Empty => child_slots.push(TaggedSlot::empty()),
                DecodedSlot::MissingRequired => child_slots.push(TaggedSlot::missing_required()),
                DecodedSlot::LocalNode(child_id) => {
                    let child_sub = GreenSubtree {
                        arena: Arc::clone(arena),
                        node: NodeId(child_id),
                    };
                    let new_child = self.copy_node(&child_sub, old_ast_ids, replacements, None);
                    let chdr = self.nodes[new_child.0 as usize];
                    text_len += chdr.text_len;
                    child_ctx_hazard |= chdr.ctx_hazard_mask();
                    child_slots.push(TaggedSlot::local_node(new_child.0));
                }
                DecodedSlot::External(ext_idx) => {
                    let ext = &arena.externals[ext_idx as usize];
                    let ext_old = self
                        .external_ast_ids
                        .get(&ext.arena.structural_digest)
                        .map(|(ebid, map)| (*ebid, map.as_ref()))
                        .or_else(|| {
                            if let Some((bid, m)) = old_ast_ids
                                && ext.arena.structural_digest == arena.structural_digest
                            {
                                Some((bid, m))
                            } else {
                                None
                            }
                        });
                    let new_child = self.copy_node(ext, ext_old, replacements, None);
                    let chdr = self.nodes[new_child.0 as usize];
                    text_len += chdr.text_len;
                    child_ctx_hazard |= chdr.ctx_hazard_mask();
                    child_slots.push(TaggedSlot::local_node(new_child.0));
                }
                DecodedSlot::LocalToken(tok_idx) => {
                    let tok = arena.tokens[tok_idx as usize];
                    let (lead, trail) = arena.split_token_trivia(tok_idx);
                    for i in lead {
                        let td = arena.trivia[i];
                        let s = arena.trivia_str(i);
                        self.trivia_text.push_str(s);
                        text_len += s.len() as u32;
                        self.trivia.push(TriviaData::new(
                            crate::green::TriviaKind::from_u8(td.kind()),
                            false,
                            self.trivia_text.len() as u32,
                        ));
                    }
                    let tok_text = arena.token_str(tok_idx, self.static_text);
                    if tok.has_dynamic_text() {
                        self.token_text.push_str(tok_text);
                    }
                    text_len += tok_text.len() as u32;
                    for i in trail {
                        let td = arena.trivia[i];
                        let s = arena.trivia_str(i);
                        self.trivia_text.push_str(s);
                        text_len += s.len() as u32;
                        self.trivia.push(TriviaData::new(
                            crate::green::TriviaKind::from_u8(td.kind()),
                            true,
                            self.trivia_text.len() as u32,
                        ));
                    }
                    let new_tok_idx = self.tokens.len() as u32;
                    self.tokens.push(TokenData::new(
                        tok.kind(),
                        tok.flags(),
                        self.token_text.len() as u32,
                        self.trivia.len() as u32,
                    ));
                    child_slots.push(TaggedSlot::local_token(new_tok_idx));
                }
                DecodedSlot::BoundaryStub(stub_idx) => {
                    let stub = arena.boundary_stubs[stub_idx as usize];
                    let new_idx = self.boundary_stubs.len() as u32;
                    self.boundary_stubs.push(stub);
                    child_slots.push(TaggedSlot::boundary_stub(new_idx));
                }
            }
        }

        let recomputed_hazard = if (self.is_ctx_reset_kind)(hdr.kind) {
            0
        } else {
            hdr.ctx_hazard_mask() | child_ctx_hazard
        };
        let new_node_id = NodeId(self.nodes.len() as u32);
        self.slots.extend_from_slice(&child_slots);
        self.nodes.push(NodeHeader::new(
            hdr.kind,
            (hdr.flags & 0x00FF) as u8,
            recomputed_hazard,
            text_len,
            self.slots.len() as u32,
        ));
        self.node_origins.push(origin);
        new_node_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::HostRuntime;
    use crate::sink::{TreeSink, TreeSinkConfig};

    fn static_tok(_: u16) -> Option<&'static str> {
        None
    }

    #[test]
    fn overlay_compact_tracks_origins() {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.start_node(2, false, 0);
        rt.push_token(10, 0, 3, true);
        rt.finish_node();
        rt.finish_node();
        let orig = TreeSink::build("foo", &rt.events, TreeSinkConfig::simple(static_tok));

        let mut rt_rep = HostRuntime::new();
        rt_rep.start_node(2, false, 0);
        rt_rep.push_token(10, 0, 3, true);
        rt_rep.finish_node();
        let rep = TreeSink::build("bar", &rt_rep.events, TreeSinkConfig::simple(static_tok));

        let mut ov = OverlayBuilder::new(FileId(1), BoundaryId::ROOT);
        ov.replace(LocalNodeIndex(1), rep.subtree, false);

        let (compacted, _new_ids, origins) =
            compact_with_origin_map(&orig.subtree, &orig.ast_ids, &ov, static_tok);
        assert_eq!(compacted.text(static_tok), "bar");
        // Strict pre-order alignment: index 0 is root (Preserved), index 1 is child (ReplacedFrom)
        assert_eq!(
            origins.origins[0],
            NodeOrigin::Preserved(CanonicalAstId::new(
                FileId(1),
                BoundaryId::ROOT,
                LocalNodeIndex(0)
            ))
        );
        assert_eq!(
            origins.origins[1],
            NodeOrigin::ReplacedFrom {
                old_id: CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(1)),
                allow_rebind: false,
            }
        );
    }
}
