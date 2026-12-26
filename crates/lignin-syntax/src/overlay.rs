//! Copy-on-Write Overlay 重写与线性压实（规格 03 §1.4）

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

/// 轻量 Overlay 构建器：仅对修改路径分配新节点，未修改兄弟通过 External 零拷贝复用
pub struct OverlayBuilder {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub replacements: BTreeMap<LocalNodeIndex, (GreenSubtree, bool)>,
    pub renamed_boundaries: Vec<(BoundaryId, BoundaryId)>,
}

impl OverlayBuilder {
    pub fn new(file_id: FileId, boundary_id: BoundaryId) -> Self {
        Self {
            file_id,
            boundary_id,
            replacements: BTreeMap::new(),
            renamed_boundaries: Vec::new(),
        }
    }

    pub fn replace(&mut self, target: LocalNodeIndex, replacement: GreenSubtree, allow_rebind: bool) {
        self.replacements.insert(target, (replacement, allow_rebind));
    }

    pub fn record_boundary_rename(&mut self, old_id: BoundaryId, new_id: BoundaryId) {
        self.renamed_boundaries.push((old_id, new_id));
    }
}

/// 线性压实 Overlay 为单一紧凑 GreenArena 并产出严格按前序 LocalNodeIndex 对齐的 RewriteOriginMap
pub fn compact_with_origin_map(
    root: &GreenSubtree,
    old_ast_ids: &LocalAstIdMap,
    overlay: &OverlayBuilder,
    static_text: fn(u16) -> Option<&'static str>,
) -> (GreenSubtree, LocalAstIdMap, RewriteOriginMap) {
    let mut c = Compactor {
        file_id: overlay.file_id,
        boundary_id: overlay.boundary_id,
        static_text,
        nodes: Vec::new(),
        slots: Vec::new(),
        tokens: Vec::new(),
        trivia: Vec::new(),
        token_text: String::new(),
        trivia_text: String::new(),
        boundary_stubs: Vec::new(),
        node_origins: Vec::new(),
    };

    let root_id = c.copy_node(root, Some(old_ast_ids), Some(&overlay.replacements), None);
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
    // Remap post-order node_origins into strict pre-order LocalNodeIndex order (Spec 03 §1.4)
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

struct Compactor {
    file_id: FileId,
    boundary_id: BoundaryId,
    static_text: fn(u16) -> Option<&'static str>,
    nodes: Vec<NodeHeader>,
    slots: Vec<TaggedSlot>,
    tokens: Vec<TokenData>,
    trivia: Vec<TriviaData>,
    token_text: String,
    trivia_text: String,
    boundary_stubs: Vec<BoundaryStubData>,
    node_origins: Vec<NodeOrigin>,
}

impl Compactor {
    fn copy_node(
        &mut self,
        subtree: &GreenSubtree,
        old_ast_ids: Option<&LocalAstIdMap>,
        replacements: Option<&BTreeMap<LocalNodeIndex, (GreenSubtree, bool)>>,
        override_origin: Option<NodeOrigin>,
    ) -> NodeId {
        let local_idx = old_ast_ids.and_then(|m| m.local_of(subtree.node));
        if let (Some(reps), Some(local)) = (replacements, local_idx)
            && let Some((rep_tree, allow_rebind)) = reps.get(&local)
        {
            let old_id = CanonicalAstId::new(self.file_id, self.boundary_id, local);
            return self.copy_node(
                rep_tree,
                None,
                None,
                Some(NodeOrigin::ReplacedFrom {
                    old_id,
                    allow_rebind: *allow_rebind,
                }),
            );
        }

        let origin = override_origin.unwrap_or_else(|| match local_idx {
            Some(local) => {
                NodeOrigin::Preserved(CanonicalAstId::new(self.file_id, self.boundary_id, local))
            }
            None => NodeOrigin::Synthesized,
        });

        let arena = &subtree.arena;
        let hdr = arena.nodes[subtree.node.0 as usize];
        let mut child_slots = Vec::new();
        let mut text_len = 0u32;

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
                    text_len += self.nodes[new_child.0 as usize].text_len;
                    child_slots.push(TaggedSlot::local_node(new_child.0));
                }
                DecodedSlot::External(ext_idx) => {
                    let ext = &arena.externals[ext_idx as usize];
                    let new_child = self.copy_node(ext, None, None, None);
                    text_len += self.nodes[new_child.0 as usize].text_len;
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

        let new_node_id = NodeId(self.nodes.len() as u32);
        self.slots.extend_from_slice(&child_slots);
        self.nodes.push(NodeHeader::new(
            hdr.kind,
            (hdr.flags & 0x00FF) as u8,
            hdr.ctx_hazard_mask(),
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
        let mut rt = HostRuntime::new(0, 0);
        rt.start_node(1, false, 0);
        rt.start_node(2, false, 0);
        rt.push_token(10, 0, 3, true);
        rt.finish_node();
        rt.finish_node();
        let orig = TreeSink::build("foo", &rt.events, TreeSinkConfig::simple(static_tok));

        let mut rt_rep = HostRuntime::new(0, 0);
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
            NodeOrigin::Preserved(CanonicalAstId::new(FileId(1), BoundaryId::ROOT, LocalNodeIndex(0)))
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
