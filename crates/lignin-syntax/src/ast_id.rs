use std::sync::Arc;

use lignin_base::{
    BoundaryId, Diagnostic, EncodedLexState, LocalNodeIndex, NodeId, RuleId, TextRange,
};

use crate::green::{DecodedSlot, GreenSubtree};

/// 严格按单块隔离的局部身份映射
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalAstIdMap {
    pub boundary: BoundaryId,
    pub node_to_local: Box<[LocalNodeIndex]>,
    pub local_to_node: Box<[NodeId]>,
}

impl LocalAstIdMap {
    /// 对单块内节点按确定性前序结构 DFS 从 0 连续分配 LocalNodeIndex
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

/// 块边界的闭合终结策略
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoundaryTermination {
    ExplicitDelimiter,
    LayoutDedent {
        parent_col_8: u32,
        body_min_col_8: u32,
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
    pub entry_state: EncodedLexState,
    pub exit_state: EncodedLexState,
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

    /// 二分查找严格包裹 `range` 的最内层边界（假设 `entries` 按 `lex_range.start()` 升序排列）
    pub fn find_innermost_covering(&self, range: TextRange) -> Option<&BoundaryEntry> {
        let upper = self
            .entries
            .partition_point(|e| e.lex_range.start().0 <= range.start().0);
        self.entries[..upper]
            .iter()
            .filter(|e| range.end().0 <= e.lex_range.end().0)
            .min_by_key(|e| e.lex_range.len().0)
    }
}

/// 前端热文件聚合视图
#[derive(Clone, Debug)]
pub struct LigninFileTree {
    pub live_root: GreenSubtree,
    pub erased_skeleton: GreenSubtree,
    pub skeleton_ast_ids: Arc<LocalAstIdMap>,
    pub boundaries: Arc<BoundaryTable>,
    pub diagnostics: Arc<[Diagnostic]>,
}
