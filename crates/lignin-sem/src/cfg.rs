//! 按需块内轻量 CFG 与 O(N) Euler 序支配区间（规格 05 §2.4）

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use lignin_base::BoundaryId;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyCfg {
    pub boundary_id: BoundaryId,
    pub entry: CfgNodeId,
    pub virtual_exit: CfgNodeId,
    pub node_count: usize,
    pub edges: Vec<CfgEdge>,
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
        let mut fwd_all: Vec<Vec<CfgNodeId>> = vec![Vec::new(); node_count];
        let mut rev_pdom: Vec<Vec<CfgNodeId>> = vec![Vec::new(); node_count];
        let mut rev_normal_pdom: Vec<Vec<CfgNodeId>> = vec![Vec::new(); node_count];

        for e in &edges {
            if e.from.0 as usize >= node_count || e.to.0 as usize >= node_count {
                continue;
            }
            fwd_all[e.from.0 as usize].push(e.to);
            if e.kind != CfgEdgeKind::ConditionalCleanup {
                rev_pdom[e.to.0 as usize].push(e.from);
            }
            if matches!(e.kind, CfgEdgeKind::Normal | CfgEdgeKind::UnconditionalCleanup) {
                rev_normal_pdom[e.to.0 as usize].push(e.from);
            }
        }

        let dom_intervals = compute_dom_euler(entry, &fwd_all);
        let pdom_intervals = compute_dom_euler(virtual_exit, &rev_pdom);
        let normal_pdom_intervals = compute_dom_euler(virtual_exit, &rev_normal_pdom);

        Self {
            boundary_id,
            entry,
            virtual_exit,
            node_count,
            edges,
            dom_intervals,
            pdom_intervals,
            normal_pdom_intervals,
        }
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

fn compute_dom_euler(root: CfgNodeId, adj: &[Vec<CfgNodeId>]) -> BTreeMap<CfgNodeId, EulerInterval> {
    let n = adj.len();
    if root.0 as usize >= n {
        return BTreeMap::new();
    }

    // BFS 收集从 root 可达节点（自然排除无法到达 virtual_exit 的死循环）
    let mut reachable = BTreeSet::new();
    let mut q = VecDeque::new();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    reachable.insert(root.0 as usize);
    q.push_back(root.0 as usize);
    let mut rpo = Vec::new();

    while let Some(u) = q.pop_front() {
        rpo.push(u);
        for &v in &adj[u] {
            let vi = v.0 as usize;
            preds[vi].push(u);
            if reachable.insert(vi) {
                q.push_back(vi);
            }
        }
    }

    // Cooper-Harvey-Kennedy 迭代支配树
    let mut doms: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    let all_reach: BTreeSet<usize> = reachable.iter().copied().collect();
    for &u in &rpo {
        if u == root.0 as usize {
            let mut s = BTreeSet::new();
            s.insert(u);
            doms.insert(u, s);
        } else {
            doms.insert(u, all_reach.clone());
        }
    }

    let mut changed = true;
    while changed {
        changed = false;
        for &u in &rpo {
            if u == root.0 as usize {
                continue;
            }
            let valid_preds: Vec<usize> = preds[u]
                .iter()
                .copied()
                .filter(|p| reachable.contains(p))
                .collect();
            if valid_preds.is_empty() {
                continue;
            }
            let mut new_set = doms[&valid_preds[0]].clone();
            for &p in &valid_preds[1..] {
                new_set.retain(|x| doms[&p].contains(x));
            }
            new_set.insert(u);
            if doms[&u] != new_set {
                doms.insert(u, new_set);
                changed = true;
            }
        }
    }

    // 从支配集合提取直接支配父节点并建立支配树
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &u in &rpo {
        children.entry(u).or_default();
        if u == root.0 as usize {
            continue;
        }
        let u_dom = &doms[&u];
        let mut idom = root.0 as usize;
        let mut best_size = 0usize;
        for &cand in u_dom {
            if cand == u {
                continue;
            }
            let sz = doms[&cand].len();
            if sz > best_size {
                best_size = sz;
                idom = cand;
            }
        }
        children.entry(idom).or_default().push(u);
    }

    // 单次 O(N) DFS 投影 Euler 序进出区间
    let mut intervals = BTreeMap::new();
    let mut timer = 0u32;
    let mut stack: Vec<(usize, bool)> = vec![(root.0 as usize, false)];
    let mut tins: BTreeMap<usize, u32> = BTreeMap::new();
    while let Some((u, exiting)) = stack.pop() {
        if exiting {
            let tin = tins[&u];
            intervals.insert(CfgNodeId(u as u32), EulerInterval { tin, tout: timer });
        } else {
            tins.insert(u, timer);
            timer += 1;
            stack.push((u, true));
            if let Some(ch) = children.get(&u) {
                for &c in ch.iter().rev() {
                    stack.push((c, false));
                }
            }
        }
    }
    intervals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfg_dominance_and_infinite_loop_excluded_from_pdom() {
        // 0 (entry) -> 1 (branch) -> 2 (loop self)
        //                         -> 3 (cleanup) -> 4 (exit)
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
}
