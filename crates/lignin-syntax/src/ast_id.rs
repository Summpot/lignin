use std::sync::Arc;

use lignin_base::{BoundaryId, Diagnostic, LexModeId, LocalNodeIndex, NodeId, RuleId, TextRange};
use smallvec::SmallVec;

use crate::abi::LayoutFrame;
use crate::green::{DecodedSlot, GreenSubtree};
use crate::{StaticTokenTextFn, SyntaxNode};

/// Maps node identities within a single boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAstIdMap {
    pub boundary: BoundaryId,
    pub node_to_local: Box<[LocalNodeIndex]>,
    pub local_to_node: Box<[NodeId]>,
}

impl LocalAstIdMap {
    /// Walk the nodes owned by this boundary without entering nested bodies.
    /// Passing a root from the live tree keeps source positions file-relative.
    pub fn nodes<'a>(
        &'a self,
        root: &'a SyntaxNode,
        text: StaticTokenTextFn,
    ) -> impl Iterator<Item = (LocalNodeIndex, SyntaxNode)> + 'a {
        let mut stack = vec![root.clone()];
        std::iter::from_fn(move || {
            while let Some(node) = stack.pop() {
                if Arc::ptr_eq(&node.green().arena, &root.green().arena)
                    && let Some(local) = self.local_of(node.green().node)
                {
                    stack.extend(node.children(text).into_iter().rev());
                    return Some((local, node));
                }
            }
            None
        })
    }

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
    /// A live speculative choice, a parse-local binding or an earlier probe
    /// into this body prevents restarting it independently.
    pub requires_full_parse: bool,
    pub lex_mode: LexModeId,
    pub ctx_mask: u8,
    pub prev_kind: u16,
    pub layout_stack: SmallVec<[LayoutFrame; 4]>,
    pub layout_metrics: SmallVec<[u8; 4]>,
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

impl BoundaryTermination {
    pub(crate) fn from_end(single_line: bool, popped_col: Option<u32>) -> Self {
        match popped_col {
            Some(body_min_col) => Self::LayoutDedent { body_min_col },
            None if single_line => Self::SingleLineSuite,
            None => Self::ExplicitDelimiter,
        }
    }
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
    pub has_member_write: bool,
    pub local_imports: Box<[RawImportSpec]>,
}

#[derive(Clone, Debug, Default)]
pub struct BoundaryTable {
    /// Restart points for a flat syntax list, independent of semantic boundaries.
    pub list: Option<Arc<crate::incremental::ListIndex>>,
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
    /// Pair each boundary with its enclosing boundary and live syntax root.
    /// The table and the syntax walk are both ordered by source position.
    pub fn boundary_roots(
        &self,
        text: StaticTokenTextFn,
    ) -> impl Iterator<Item = (&BoundaryEntry, Option<BoundaryId>, SyntaxNode)> + '_ {
        let mut entries = self.boundaries.entries.iter().peekable();
        let mut stack = vec![(SyntaxNode::new_root(self.live_root.clone()), None)];
        std::iter::from_fn(move || {
            while let Some((node, parent)) = stack.pop() {
                let &entry = entries.peek()?;
                if node.text_range().end() < entry.lex_range.start() {
                    continue;
                }
                let green = node.green();
                let matched = green.node == entry.subtree.node
                    && Arc::ptr_eq(&green.arena, &entry.subtree.arena);
                let owner = if matched { Some(entry.id) } else { parent };
                stack.extend(node.children(text).into_iter().rev().map(|n| (n, owner)));
                if matched {
                    entries.next();
                    return Some((entry, parent, node));
                }
            }
            None
        })
    }

    /// Include reused boundaries whose nodes live in a different arena.
    pub fn is_incomplete(&self) -> bool {
        std::iter::once(&self.live_root)
            .chain(self.boundaries.entries.iter().map(|b| &b.subtree))
            .any(|t| t.arena.nodes.iter().any(|node| node.is_incomplete()))
    }
}
