//! 按需块内轻量 CFG 与严格 O(N) 内存 Cooper-Harvey-Kennedy 支配树 + Euler 序区间（规格 05 §2.4 & 10 #5）

use std::collections::BTreeMap;

use lignin_base::{BoundaryId, LocalNodeIndex, NodeId};
use lignin_syntax::{DecodedSlot, GreenSubtree, LocalAstIdMap};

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

/// 语言 L3 控制流与资源清理节点的 `SyntaxKind` 映射表
#[derive(Clone, Debug, Default)]
pub struct CfgSyntaxKinds {
    pub block_kinds: Vec<u16>,
    pub branch_kinds: Vec<u16>,
    pub loop_kinds: Vec<u16>,
    pub return_kinds: Vec<u16>,
    pub unconditional_cleanup_kinds: Vec<u16>,
    pub conditional_cleanup_kinds: Vec<u16>,
    pub exception_kinds: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyCfg {
    pub boundary_id: BoundaryId,
    pub entry: CfgNodeId,
    pub virtual_exit: CfgNodeId,
    pub node_count: usize,
    pub edges: Vec<CfgEdge>,
    pub branch_edges: Vec<CfgBranchEdge>,
    pub node_to_local: BTreeMap<CfgNodeId, LocalNodeIndex>,
    pub dom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
    /// 基于 Normal | Exceptional | UnconditionalCleanup（显式排除 ConditionalCleanup 与死循环）
    pub pdom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
    /// 仅基于 Normal | UnconditionalCleanup
    pub normal_pdom_intervals: BTreeMap<CfgNodeId, EulerInterval>,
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
            if matches!(e.kind, CfgEdgeKind::Normal | CfgEdgeKind::UnconditionalCleanup) {
                rev_normal_pdom[t].push(f);
            }
        }

        let dom_intervals = compute_dom_euler_chk(entry.0 as usize, &fwd_all);
        let pdom_intervals = compute_dom_euler_chk(virtual_exit.0 as usize, &rev_pdom);
        let normal_pdom_intervals = compute_dom_euler_chk(virtual_exit.0 as usize, &rev_normal_pdom);

        Self {
            boundary_id,
            entry,
            virtual_exit,
            node_count,
            edges,
            branch_edges,
            node_to_local,
            dom_intervals,
            pdom_intervals,
            normal_pdom_intervals,
        }
    }

    /// 从无损绿树按 L3 控制流与清理语义零拷贝构建块内轻量 CFG（规格 04 §1.1 & 05 §2.4）
    pub fn build_from_green(
        boundary_id: BoundaryId,
        subtree: &GreenSubtree,
        ast_ids: &LocalAstIdMap,
        kinds: &CfgSyntaxKinds,
    ) -> Self {
        let entry = CfgNodeId(0);
        let virtual_exit = CfgNodeId(1);
        let mut next_id = 2u32;
        let mut edges = Vec::new();
        let mut branch_edges = Vec::new();
        let mut node_to_local = BTreeMap::new();
        let mut uncond_cleanups = Vec::new();

        let mut prev = entry;
        let arena = &subtree.arena;
        let mut stack: Vec<(NodeId, bool)> = vec![(subtree.node, false)];
        while let Some((nid, in_conditional)) = stack.pop() {
            let k = arena.nodes[nid.0 as usize].kind;
            let is_branch = kinds.branch_kinds.contains(&k);
            let is_loop = kinds.loop_kinds.contains(&k);
            let is_return = kinds.return_kinds.contains(&k);
            let is_uncond_cl = kinds.unconditional_cleanup_kinds.contains(&k);
            let is_cond_cl = kinds.conditional_cleanup_kinds.contains(&k);
            let is_exc = kinds.exception_kinds.contains(&k);

            if is_uncond_cl || is_cond_cl || is_return || is_branch || is_loop || is_exc {
                let cid = CfgNodeId(next_id);
                next_id += 1;
                if let Some(local) = ast_ids.local_of(nid) {
                    node_to_local.insert(cid, local);
                }
                let ekind = if is_cond_cl || (is_uncond_cl && in_conditional) {
                    CfgEdgeKind::ConditionalCleanup
                } else if is_uncond_cl {
                    uncond_cleanups.push(cid);
                    CfgEdgeKind::UnconditionalCleanup
                } else if is_exc {
                    CfgEdgeKind::Exceptional
                } else {
                    CfgEdgeKind::Normal
                };
                edges.push(CfgEdge {
                    from: prev,
                    to: cid,
                    kind: ekind,
                });
                if is_branch {
                    branch_edges.push(CfgBranchEdge {
                        from: prev,
                        kind: CfgBranchKind::True,
                        to: cid,
                    });
                }
                if is_loop {
                    edges.push(CfgEdge {
                        from: cid,
                        to: cid,
                        kind: CfgEdgeKind::Normal,
                    });
                    branch_edges.push(CfgBranchEdge {
                        from: cid,
                        kind: CfgBranchKind::LoopBack,
                        to: cid,
                    });
                }
                if is_return {
                    // Connect return through unconditional cleanups to virtual_exit
                    let mut cur = cid;
                    for &cl in uncond_cleanups.iter().rev() {
                        edges.push(CfgEdge {
                            from: cur,
                            to: cl,
                            kind: CfgEdgeKind::UnconditionalCleanup,
                        });
                        cur = cl;
                    }
                    edges.push(CfgEdge {
                        from: cur,
                        to: virtual_exit,
                        kind: CfgEdgeKind::Normal,
                    });
                }
                prev = cid;
            }

            let next_cond = in_conditional || is_branch || is_loop;
            for slot in arena.node_slots(nid).iter().rev() {
                if let DecodedSlot::LocalNode(child) = slot.decode() {
                    stack.push((NodeId(child), next_cond));
                }
            }
        }

        edges.push(CfgEdge {
            from: prev,
            to: virtual_exit,
            kind: CfgEdgeKind::Normal,
        });

        Self::build_with_meta(
            boundary_id,
            next_id as usize,
            entry,
            virtual_exit,
            edges,
            branch_edges,
            node_to_local,
        )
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
}

/// 严格 O(N) 内存 Cooper-Harvey-Kennedy 直接支配树与单次 DFS Euler 序区间投影
fn compute_dom_euler_chk(root: usize, adj: &[Vec<usize>]) -> BTreeMap<CfgNodeId, EulerInterval> {
    let n = adj.len();
    if root >= n {
        return BTreeMap::new();
    }

    // 1. 迭代 DFS 计算后序并反转得到 RPO（自然排除从 root 不可达的死循环节点）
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

    // 2. Cooper-Harvey-Kennedy 迭代直接支配者数组 idom[0..n]（严格 O(N) 内存）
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

    // 3. 构建支配树并执行单次 O(N) DFS 投影 Euler 序进出区间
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
    intervals
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    #[test]
    fn cfg_dominance_and_infinite_loop_excluded_from_pdom() {
        let cfg = BodyCfg::build(
            BoundaryId::ROOT,
            5,
            CfgNodeId(0),
            CfgNodeId(4),
            vec![
                CfgEdge { from: CfgNodeId(0), to: CfgNodeId(1), kind: CfgEdgeKind::Normal },
                CfgEdge { from: CfgNodeId(1), to: CfgNodeId(2), kind: CfgEdgeKind::Normal },
                CfgEdge { from: CfgNodeId(2), to: CfgNodeId(2), kind: CfgEdgeKind::Normal },
                CfgEdge { from: CfgNodeId(1), to: CfgNodeId(3), kind: CfgEdgeKind::UnconditionalCleanup },
                CfgEdge { from: CfgNodeId(3), to: CfgNodeId(4), kind: CfgEdgeKind::Normal },
            ],
        );
        assert!(cfg.dominates(CfgNodeId(0), CfgNodeId(3)));
        assert!(cfg.dominates(CfgNodeId(1), CfgNodeId(2)));
        assert!(cfg.post_dominates(CfgNodeId(3), CfgNodeId(1)));
        // 死循环节点 2 无法到达 virtual_exit，不出现在 pdom_intervals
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
    fn build_from_green_classifies_conditional_vs_unconditional_cleanup() {
        let mut rt = HostRuntime::new(0, 0);
        rt.start_node(1, false, 0); // Block
        rt.start_node(20, false, 0); // Unconditional defer at top level
        rt.finish_node();
        rt.start_node(10, false, 0); // Branch (if)
        rt.start_node(20, false, 0); // Conditional defer inside if!
        rt.finish_node();
        rt.finish_node();
        rt.finish_node();
        let out = TreeSink::build("", &rt.events, TreeSinkConfig::simple(|_| None));
        let kinds = CfgSyntaxKinds {
            branch_kinds: vec![10],
            unconditional_cleanup_kinds: vec![20],
            ..Default::default()
        };
        let cfg = BodyCfg::build_from_green(BoundaryId::ROOT, &out.subtree, &out.ast_ids, &kinds);
        assert!(cfg.edges.iter().any(|e| e.kind == CfgEdgeKind::UnconditionalCleanup));
        assert!(cfg.edges.iter().any(|e| e.kind == CfgEdgeKind::ConditionalCleanup));
    }
}
