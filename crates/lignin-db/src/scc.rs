//! Tarjan condensation and deterministic fixed-point evaluation of component interfaces.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use lignin_base::{Digest32, UnitId};

pub const MAX_CYCLE_ITERS: usize = 8;

/// Sorted component members form the same cache key regardless of where a thread enters a cycle.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CanonicalSccKey(pub Arc<[UnitId]>);

impl CanonicalSccKey {
    pub fn from_units(mut units: Vec<UnitId>) -> Self {
        units.sort();
        units.dedup();
        Self(units.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SccIndex {
    pub groups: Vec<CanonicalSccKey>,
    pub by_unit: std::collections::HashMap<UnitId, usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SccInterfaceResult {
    pub key: CanonicalSccKey,
    pub iterations: usize,
    pub converged: bool,
    pub interface_digest: Digest32,
    pub modules: BTreeMap<lignin_base::FileId, Arc<lignin_sem::ModuleInterfaceGraph>>,
}

/// Computes strongly connected components with a stable order for both components and members,
/// independent of traversal order.
pub fn condense_sccs(
    units: &[UnitId],
    edges: &BTreeMap<UnitId, BTreeSet<UnitId>>,
) -> Vec<CanonicalSccKey> {
    let mut groups: Vec<_> = components(units, edges)
        .into_iter()
        .map(CanonicalSccKey::from_units)
        .collect();
    groups.sort();
    groups
}

/// Iterative Tarjan traversal. For caller-to-callee edges the output has
/// callees first, so an SCC only depends on already computed summaries.
pub(crate) fn components<K: Copy + Ord>(
    nodes: &[K],
    edges: &BTreeMap<K, BTreeSet<K>>,
) -> Vec<Vec<K>> {
    enum Visit<K> {
        Enter(K),
        AfterChild(K, K),
        Exit(K),
    }
    use Visit::*;
    let mut index = BTreeMap::new();
    let mut low = BTreeMap::new();
    let mut stack = Vec::new();
    let mut active = BTreeSet::new();
    let mut result = Vec::new();
    for &root in nodes {
        let mut work = vec![Enter(root)];
        while let Some(action) = work.pop() {
            match action {
                Enter(n) => {
                    if index.contains_key(&n) {
                        continue;
                    }
                    let next = index.len();
                    index.insert(n, next);
                    low.insert(n, next);
                    stack.push(n);
                    active.insert(n);
                    work.push(Exit(n));
                    if let Some(children) = edges.get(&n) {
                        for &child in children.iter().rev() {
                            work.push(AfterChild(n, child));
                            work.push(Enter(child));
                        }
                    }
                }
                AfterChild(n, c) if active.contains(&c) => {
                    let bound = if index[&c] > index[&n] {
                        low[&c]
                    } else {
                        index[&c]
                    };
                    low.insert(n, low[&n].min(bound));
                }
                AfterChild(..) => {}
                Exit(n) if low[&n] == index[&n] => {
                    let mut group = Vec::new();
                    while let Some(member) = stack.pop() {
                        active.remove(&member);
                        group.push(member);
                        if n == member {
                            break;
                        }
                    }
                    group.sort();
                    result.push(group);
                }
                Exit(_) => {}
            }
        }
    }
    result
}

/// Solves interfaces in canonical order for at most eight iterations (`MAX_CYCLE_ITERS`).
pub fn resolve_scc_interfaces<F>(key: &CanonicalSccKey, mut step_fn: F) -> SccInterfaceResult
where
    F: FnMut(UnitId, &BTreeMap<UnitId, Digest32>) -> Digest32,
{
    let mut state: BTreeMap<UnitId, Digest32> =
        key.0.iter().map(|&u| (u, Digest32([0u8; 32]))).collect();
    let mut converged = false;
    let mut iters = 0usize;

    while iters < MAX_CYCLE_ITERS {
        iters += 1;
        let mut next_state = BTreeMap::new();
        for &u in key.0.iter() {
            next_state.insert(u, step_fn(u, &state));
        }
        if next_state == state {
            converged = true;
            break;
        }
        state = next_state;
    }

    let mut h = blake3::Hasher::new();
    h.update(b"lignin.scc_iface.v1\0");
    for (u, d) in &state {
        h.update(&u.0.to_le_bytes());
        h.update(&d.0);
    }

    SccInterfaceResult {
        key: key.clone(),
        modules: BTreeMap::new(),
        iterations: iters,
        converged,
        interface_digest: Digest32(*h.finalize().as_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_order_is_dependency_first_on_deep_and_cyclic_graphs() {
        let chain = (0..16_384u32)
            .map(|id| (id, BTreeSet::from([id + 1])))
            .collect();
        let groups = components(&[0], &chain);
        assert_eq!(groups.len(), 16_385);
        assert_eq!(groups.first().unwrap(), &[16_384]);
        for mask in 0..512 {
            let nodes = [0usize, 1, 2];
            let mut edges = BTreeMap::new();
            for node in nodes {
                edges.insert(
                    node,
                    nodes
                        .into_iter()
                        .filter(|to| mask & (1 << (3 * node + to)) != 0)
                        .collect::<BTreeSet<_>>(),
                );
            }
            let groups = components(&nodes, &edges);
            let group = |n| groups.iter().position(|g| g.contains(&n)).unwrap();
            let reachable = |a, b| {
                a == b || edges[&a].contains(&b) || edges[&a].iter().any(|c| edges[c].contains(&b))
            };
            for a in nodes {
                for b in nodes {
                    if reachable(a, b) {
                        assert!(group(b) <= group(a));
                        assert_eq!(group(a) == group(b), reachable(b, a));
                    }
                }
            }
        }
    }

    #[test]
    fn fifteen_node_cycle_is_entry_order_independent() {
        let mut units: Vec<UnitId> = (0..15).map(UnitId).collect();
        let mut edges: BTreeMap<UnitId, BTreeSet<UnitId>> = BTreeMap::new();
        for i in 0..15u32 {
            let mut s = BTreeSet::new();
            s.insert(UnitId((i + 1) % 15));
            edges.insert(UnitId(i), s);
        }

        let sccs_forward = condense_sccs(&units, &edges);
        units.reverse();
        let sccs_reverse = condense_sccs(&units, &edges);
        assert_eq!(sccs_forward.len(), 1);
        assert_eq!(sccs_forward, sccs_reverse);

        let r1 = resolve_scc_interfaces(&sccs_forward[0], |u, prev| {
            let mut h = blake3::Hasher::new();
            h.update(&u.0.to_le_bytes());
            let next_u = UnitId((u.0 + 1) % 15);
            h.update(&prev[&next_u].0);
            Digest32(*h.finalize().as_bytes())
        });
        let r2 = resolve_scc_interfaces(&sccs_reverse[0], |u, prev| {
            let mut h = blake3::Hasher::new();
            h.update(&u.0.to_le_bytes());
            let next_u = UnitId((u.0 + 1) % 15);
            h.update(&prev[&next_u].0);
            Digest32(*h.finalize().as_bytes())
        });
        assert_eq!(r1.interface_digest, r2.interface_digest);
    }
}
