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
    let mut sorted_units: Vec<UnitId> = units.to_vec();
    sorted_units.sort();
    sorted_units.dedup();

    let mut index = 0usize;
    let mut indices: BTreeMap<UnitId, usize> = BTreeMap::new();
    let mut lowlink: BTreeMap<UnitId, usize> = BTreeMap::new();
    let mut stack: Vec<UnitId> = Vec::new();
    let mut on_stack: BTreeSet<UnitId> = BTreeSet::new();
    let mut sccs: Vec<CanonicalSccKey> = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn strongconnect(
        v: UnitId,
        edges: &BTreeMap<UnitId, BTreeSet<UnitId>>,
        index: &mut usize,
        indices: &mut BTreeMap<UnitId, usize>,
        lowlink: &mut BTreeMap<UnitId, usize>,
        stack: &mut Vec<UnitId>,
        on_stack: &mut BTreeSet<UnitId>,
        sccs: &mut Vec<CanonicalSccKey>,
    ) {
        indices.insert(v, *index);
        lowlink.insert(v, *index);
        *index += 1;
        stack.push(v);
        on_stack.insert(v);

        if let Some(nexts) = edges.get(&v) {
            for &w in nexts {
                if !indices.contains_key(&w) {
                    strongconnect(w, edges, index, indices, lowlink, stack, on_stack, sccs);
                    let lw = lowlink[&w];
                    let lv = lowlink[&v];
                    lowlink.insert(v, lv.min(lw));
                } else if on_stack.contains(&w) {
                    let iw = indices[&w];
                    let lv = lowlink[&v];
                    lowlink.insert(v, lv.min(iw));
                }
            }
        }

        if lowlink[&v] == indices[&v] {
            let mut comp = Vec::new();
            while let Some(w) = stack.pop() {
                on_stack.remove(&w);
                comp.push(w);
                if w == v {
                    break;
                }
            }
            sccs.push(CanonicalSccKey::from_units(comp));
        }
    }

    for &u in &sorted_units {
        if !indices.contains_key(&u) {
            strongconnect(
                u,
                edges,
                &mut index,
                &mut indices,
                &mut lowlink,
                &mut stack,
                &mut on_stack,
                &mut sccs,
            );
        }
    }
    sccs.sort();
    sccs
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
