use std::sync::Arc;

use lignin_base::{
    BoundaryId, Diagnostic, EncodedBoundaryState, LexModeId, LocalNodeIndex, NodeId, RuleId,
    TextRange,
};
use smallvec::SmallVec;

use crate::abi::LayoutFrame;
use crate::green::{DecodedSlot, GreenSubtree};

/// Maps node identities within a single boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAstIdMap {
    pub boundary: BoundaryId,
    pub node_to_local: Box<[LocalNodeIndex]>,
    pub local_to_node: Box<[NodeId]>,
}

impl LocalAstIdMap {
    /// Assigns `LocalNodeIndex` values from zero in deterministic depth-first preorder.
    pub fn build(boundary: BoundaryId, root: &GreenSubtree) -> Self {
        let arena = &root.arena;
        let node_count = arena.nodes.len();
        let mut node_to_local = vec![LocalNodeIndex(u32::MAX); node_count];
        let mut local_to_node = Vec::with_capacity(node_count);

        let mut stack = vec![root.node];
        while let Some(nid) = stack.pop() {
            let idx = nid.0 as usize;
            if node_to_local[idx].0 != u32::MAX {
                continue;
            }
            let local = LocalNodeIndex(local_to_node.len() as u32);
            node_to_local[idx] = local;
            local_to_node.push(nid);
            let slots = arena.node_slots(nid);
            for slot in slots.iter().rev() {
                if let DecodedSlot::LocalNode(child) = slot.decode() {
                    stack.push(NodeId(child));
                }
            }
        }

        Self {
            boundary,
            node_to_local: node_to_local.into_boxed_slice(),
            local_to_node: local_to_node.into_boxed_slice(),
        }
    }

    #[inline]
    pub fn local_of(&self, node: NodeId) -> Option<LocalNodeIndex> {
        let v = self.node_to_local.get(node.0 as usize).copied()?;
        if v.0 == u32::MAX { None } else { Some(v) }
    }

    #[inline]
    pub fn node_of(&self, local: LocalNodeIndex) -> Option<NodeId> {
        self.local_to_node.get(local.0 as usize).copied()
    }
}

/// Parser state required at boundary entry and exit. Languages without indentation rules leave
/// `layout_stack` empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ParseBoundaryState {
    pub lex_mode: LexModeId,
    pub ctx_mask: u8,
    pub prev_kind: u16,
    pub layout_stack: SmallVec<[LayoutFrame; 4]>,
}

impl ParseBoundaryState {
    pub fn encode(&self) -> EncodedBoundaryState {
        let mut out = SmallVec::new();
        out.push(((self.lex_mode.0 as u32) << 16) | (self.prev_kind as u32));
        out.push(((self.ctx_mask as u32) << 24) | (self.layout_stack.len() as u32));
        for f in &self.layout_stack {
            out.push(f.col_primary);
            out.push(f.col_secondary);
        }
        EncodedBoundaryState(out)
    }

    pub fn decode(raw: &EncodedBoundaryState) -> Self {
        let s = &raw.0;
        if s.len() < 2 {
            return Self::default();
        }
        let lex_mode = LexModeId((s[0] >> 16) as u16);
        let prev_kind = s[0] as u16;
        let ctx_mask = (s[1] >> 24) as u8;
        let count = (s[1] & 0x00FF_FFFF) as usize;
        let mut layout_stack = SmallVec::new();
        let mut i = 2;
        for _ in 0..count {
            if i + 1 >= s.len() {
                break;
            }
            layout_stack.push(LayoutFrame {
                col_primary: s[i],
                col_secondary: s[i + 1],
            });
            i += 2;
        }
        Self {
            lex_mode,
            ctx_mask,
            prev_kind,
            layout_stack,
        }
    }
}

/// How a block ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundaryTermination {
    ExplicitDelimiter,
    LayoutDedent {
        /// Minimum body indentation, strictly above the top frame's `col_primary` at entry.
        body_min_col: u32,
    },
    SingleLineSuite,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RawImportSpec {
    pub specifier: Box<str>,
    pub relative_level: u8,
}

#[derive(Clone, Debug)]
pub struct BoundaryEntry {
    pub id: BoundaryId,
    pub rule_id: RuleId,
    pub tight_range: TextRange,
    pub lex_range: TextRange,
    pub termination: BoundaryTermination,
    pub entry_state: ParseBoundaryState,
    pub exit_state: ParseBoundaryState,
    pub subtree: GreenSubtree,
    pub ast_ids: Arc<LocalAstIdMap>,
    pub has_self_attr_write: bool,
    pub local_imports: Box<[RawImportSpec]>,
}

#[derive(Clone, Debug, Default)]
pub struct BoundaryTable {
    pub entries: Box<[BoundaryEntry]>,
}

impl BoundaryTable {
    pub fn find_by_id(&self, id: BoundaryId) -> Option<&BoundaryEntry> {
        self.entries.iter().find(|e| e.id == id)
    }

    /// Finds the smallest boundary covering `range`. Entries must be sorted by
    /// `lex_range.start()`.
    pub fn find_innermost_covering(&self, range: TextRange) -> Option<&BoundaryEntry> {
        let upper = self
            .entries
            .partition_point(|e| e.lex_range.start().0 <= range.start().0);
        self.entries[..upper]
            .iter()
            .filter(|e| range.end().0 <= e.lex_range.end().0)
            .min_by_key(|e| e.lex_range.len().0)
    }

    /// Lists boundaries from innermost to outermost for Tier 1 retries at wider scopes.
    pub fn find_covering_inner_to_outer(&self, range: TextRange) -> Vec<&BoundaryEntry> {
        let upper = self
            .entries
            .partition_point(|e| e.lex_range.start().0 <= range.start().0);
        let mut covering: Vec<&BoundaryEntry> = self.entries[..upper]
            .iter()
            .filter(|e| range.end().0 <= e.lex_range.end().0)
            .collect();
        covering.sort_by_key(|e| e.lex_range.len().0);
        covering
    }
}

/// In-memory view of a parsed file, including its live tree and erased skeleton.
#[derive(Clone, Debug)]
pub struct LigninFileTree {
    pub live_root: GreenSubtree,
    pub erased_skeleton: GreenSubtree,
    pub skeleton_ast_ids: Arc<LocalAstIdMap>,
    pub boundaries: Arc<BoundaryTable>,
    pub diagnostics: Arc<[Diagnostic]>,
}

impl LigninFileTree {
    /// Include reused boundaries whose nodes live in a different arena.
    pub fn is_incomplete(&self) -> bool {
        std::iter::once(&self.live_root)
            .chain(self.boundaries.entries.iter().map(|b| &b.subtree))
            .any(|t| t.arena.nodes.iter().any(|node| node.is_incomplete()))
    }
}
