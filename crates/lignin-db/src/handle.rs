//! Evictable handles for green trees, AST ID maps and semantic data. A 64-shard file registry
//! supports bulk restoration under a shared LRU budget.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Weak};

use arc_swap::ArcSwapOption;
use lignin_base::{BoundaryId, FileId, StructuralDigest128};
use lignin_syntax::{GreenSubtree, LocalAstIdMap};
use parking_lot::Mutex;

/// A handle whose contents `ArenaBudgetLru` can evict.
pub trait Evictable: Send + Sync {
    fn evict_now(&self);
    fn is_live(&self) -> bool;
}

/// A green tree handle whose equality and hash depend only on the block's `StructuralDigest128`.
/// Eviction leaves the Salsa revision unchanged.
#[derive(Clone)]
pub struct EvictableGreenHandle {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub digest: StructuralDigest128,
    slot: Arc<ArcSwapOption<GreenSubtree>>,
}

impl std::fmt::Debug for EvictableGreenHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvictableGreenHandle")
            .field("file_id", &self.file_id)
            .field("boundary_id", &self.boundary_id)
            .field("digest", &self.digest)
            .field("resident", &self.is_resident())
            .finish()
    }
}

impl PartialEq for EvictableGreenHandle {
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id
            && self.boundary_id == other.boundary_id
            && self.digest == other.digest
    }
}
impl Eq for EvictableGreenHandle {}

impl Hash for EvictableGreenHandle {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.file_id.hash(state);
        self.boundary_id.hash(state);
        self.digest.hash(state);
    }
}

impl Evictable for EvictableGreenHandle {
    fn evict_now(&self) {
        self.evict();
    }
    fn is_live(&self) -> bool {
        self.is_resident()
    }
}

impl EvictableGreenHandle {
    pub fn new_resident(file_id: FileId, boundary_id: BoundaryId, subtree: GreenSubtree) -> Self {
        let digest = subtree.arena.structural_digest;
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::from(Some(Arc::new(subtree)))),
        }
    }

    /// Creates an evicted handle from a cached `L1FileHeader` so a warm start can skip parsing.
    pub fn new_evicted(
        file_id: FileId,
        boundary_id: BoundaryId,
        digest: StructuralDigest128,
    ) -> Self {
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::const_empty()),
        }
    }

    pub fn load(&self) -> Option<Arc<GreenSubtree>> {
        self.slot.load_full()
    }

    pub fn store(&self, subtree: GreenSubtree) {
        assert_eq!(
            subtree.arena.structural_digest, self.digest,
            "determinism invariant violated on rematerialize: file={:?}, boundary={:?}",
            self.file_id, self.boundary_id
        );
        self.slot.store(Some(Arc::new(subtree)));
    }

    pub fn evict(&self) {
        self.slot.store(None);
    }

    pub fn is_resident(&self) -> bool {
        self.slot.load_full().is_some()
    }

    pub fn downgrade(&self) -> Weak<ArcSwapOption<GreenSubtree>> {
        Arc::downgrade(&self.slot)
    }
}

/// An evictable `LocalAstIdMap` handle paired with an `EvictableGreenHandle`.
#[derive(Clone)]
pub struct EvictableAstIdMapHandle {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub digest: StructuralDigest128,
    slot: Arc<ArcSwapOption<LocalAstIdMap>>,
}

impl std::fmt::Debug for EvictableAstIdMapHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvictableAstIdMapHandle")
            .field("file_id", &self.file_id)
            .field("boundary_id", &self.boundary_id)
            .field("digest", &self.digest)
            .field("resident", &self.is_resident())
            .finish()
    }
}

impl PartialEq for EvictableAstIdMapHandle {
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id
            && self.boundary_id == other.boundary_id
            && self.digest == other.digest
    }
}
impl Eq for EvictableAstIdMapHandle {}

impl Hash for EvictableAstIdMapHandle {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.file_id.hash(state);
        self.boundary_id.hash(state);
        self.digest.hash(state);
    }
}

impl Evictable for EvictableAstIdMapHandle {
    fn evict_now(&self) {
        self.evict();
    }
    fn is_live(&self) -> bool {
        self.is_resident()
    }
}

impl EvictableAstIdMapHandle {
    pub fn new_resident(
        file_id: FileId,
        boundary_id: BoundaryId,
        digest: StructuralDigest128,
        map: LocalAstIdMap,
    ) -> Self {
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::from(Some(Arc::new(map)))),
        }
    }

    pub fn new_evicted(
        file_id: FileId,
        boundary_id: BoundaryId,
        digest: StructuralDigest128,
    ) -> Self {
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::const_empty()),
        }
    }

    pub fn load(&self) -> Option<Arc<LocalAstIdMap>> {
        self.slot.load_full()
    }

    pub fn store(&self, map: LocalAstIdMap) {
        self.slot.store(Some(Arc::new(map)));
    }

    pub fn evict(&self) {
        self.slot.store(None);
    }

    pub fn is_resident(&self) -> bool {
        self.slot.load_full().is_some()
    }

    pub fn downgrade(&self) -> Weak<ArcSwapOption<LocalAstIdMap>> {
        Arc::downgrade(&self.slot)
    }
}

/// Evictable handle for one block's Layer 3 semantic data.
#[derive(Clone)]
pub struct EvictableBodySemHandle<T: Send + Sync + 'static> {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub digest: StructuralDigest128,
    slot: Arc<ArcSwapOption<T>>,
}

impl<T: Send + Sync + 'static> std::fmt::Debug for EvictableBodySemHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvictableBodySemHandle")
            .field("file_id", &self.file_id)
            .field("boundary_id", &self.boundary_id)
            .field("digest", &self.digest)
            .field("resident", &self.is_resident())
            .finish()
    }
}

impl<T: Send + Sync + 'static> PartialEq for EvictableBodySemHandle<T> {
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id
            && self.boundary_id == other.boundary_id
            && self.digest == other.digest
    }
}
impl<T: Send + Sync + 'static> Eq for EvictableBodySemHandle<T> {}

impl<T: Send + Sync + 'static> Hash for EvictableBodySemHandle<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.file_id.hash(state);
        self.boundary_id.hash(state);
        self.digest.hash(state);
    }
}

impl<T: Send + Sync + 'static> Evictable for EvictableBodySemHandle<T> {
    fn evict_now(&self) {
        self.evict();
    }
    fn is_live(&self) -> bool {
        self.is_resident()
    }
}

impl<T: Send + Sync + 'static> EvictableBodySemHandle<T> {
    pub fn new_resident(
        file_id: FileId,
        boundary_id: BoundaryId,
        digest: StructuralDigest128,
        val: T,
    ) -> Self {
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::from(Some(Arc::new(val)))),
        }
    }

    pub fn new_evicted(
        file_id: FileId,
        boundary_id: BoundaryId,
        digest: StructuralDigest128,
    ) -> Self {
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::const_empty()),
        }
    }

    pub fn store(&self, val: T) {
        self.slot.store(Some(Arc::new(val)));
    }

    pub fn evict(&self) {
        self.slot.store(None);
    }

    pub fn load(&self) -> Option<Arc<T>> {
        self.slot.load_full()
    }

    pub fn is_resident(&self) -> bool {
        self.slot.load_full().is_some()
    }
}

type WeakGreenEntry = (
    BoundaryId,
    StructuralDigest128,
    Weak<ArcSwapOption<GreenSubtree>>,
);
type WeakAstIdEntry = (
    BoundaryId,
    StructuralDigest128,
    Weak<ArcSwapOption<LocalAstIdMap>>,
);

#[derive(Default)]
struct FileRegistryShard {
    greens: BTreeMap<FileId, Vec<WeakGreenEntry>>,
    ast_ids: BTreeMap<FileId, Vec<WeakAstIdEntry>>,
}

/// A 64-shard registry of weak references. Restoring one block can refill all matching handles
/// for the same file.
pub struct FileHandleRegistry {
    shards: Vec<Mutex<FileRegistryShard>>,
}

impl Default for FileHandleRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl FileHandleRegistry {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(64);
        for _ in 0..64 {
            shards.push(Mutex::new(FileRegistryShard::default()));
        }
        Self { shards }
    }

    #[inline]
    fn shard_idx(file_id: FileId) -> usize {
        (file_id.0 as usize) & 63
    }

    pub fn register(&self, handle: &EvictableGreenHandle) {
        let mut guard = self.shards[Self::shard_idx(handle.file_id)].lock();
        let vec = guard.greens.entry(handle.file_id).or_default();
        if vec.len().is_power_of_two() {
            vec.retain(|(_, _, w)| w.strong_count() > 0);
        }
        vec.push((handle.boundary_id, handle.digest, handle.downgrade()));
    }

    pub fn register_ast_ids(&self, handle: &EvictableAstIdMapHandle) {
        let mut guard = self.shards[Self::shard_idx(handle.file_id)].lock();
        let vec = guard.ast_ids.entry(handle.file_id).or_default();
        if vec.len().is_power_of_two() {
            vec.retain(|(_, _, w)| w.strong_count() > 0);
        }
        vec.push((handle.boundary_id, handle.digest, handle.downgrade()));
    }

    /// Refills live green tree handles for a file when their digests match, in `O(K log K)` time.
    pub fn backfill_file(&self, file_id: FileId, rebuilt: &[(BoundaryId, GreenSubtree)]) -> usize {
        let mut by_bid: BTreeMap<BoundaryId, usize> = BTreeMap::new();
        for (idx, (bid, _)) in rebuilt.iter().enumerate() {
            by_bid.insert(*bid, idx);
        }
        let mut guard = self.shards[Self::shard_idx(file_id)].lock();
        let Some(entries) = guard.greens.get_mut(&file_id) else {
            return 0;
        };
        let mut filled = 0usize;
        entries.retain(|(bid, expected_digest, weak)| {
            let Some(slot) = weak.upgrade() else {
                return false;
            };
            if let Some(&idx) = by_bid.get(bid)
                && rebuilt[idx].1.arena.structural_digest == *expected_digest
            {
                slot.store(Some(Arc::new(rebuilt[idx].1.clone())));
                filled += 1;
            }
            true
        });
        filled
    }

    /// Refills both green tree and AST ID map handles for a file in one `O(K log K)` operation.
    pub fn backfill_file_full(
        &self,
        file_id: FileId,
        rebuilt: &[(BoundaryId, GreenSubtree, LocalAstIdMap)],
        lru: &ArenaBudgetLru,
    ) -> usize {
        let mut by_bid: BTreeMap<BoundaryId, usize> = BTreeMap::new();
        for (idx, (bid, _, _)) in rebuilt.iter().enumerate() {
            by_bid.insert(*bid, idx);
        }
        let mut guard = self.shards[Self::shard_idx(file_id)].lock();
        let mut filled = 0usize;
        if let Some(entries) = guard.greens.get_mut(&file_id) {
            entries.retain(|(bid, expected_digest, weak)| {
                let Some(slot) = weak.upgrade() else {
                    return false;
                };
                if let Some(&idx) = by_bid.get(bid)
                    && rebuilt[idx].1.arena.structural_digest == *expected_digest
                {
                    let tree = &rebuilt[idx].1;
                    slot.store(Some(Arc::new(tree.clone())));
                    let bytes = tree.arena.allocated_bytes();
                    lru.record(
                        (file_id, *bid, 0),
                        Arc::new(EvictableGreenHandle {
                            file_id,
                            boundary_id: *bid,
                            digest: *expected_digest,
                            slot,
                        }),
                        bytes,
                    );
                    filled += 1;
                }
                true
            });
        }
        if let Some(entries) = guard.ast_ids.get_mut(&file_id) {
            entries.retain(|(bid, expected_digest, weak)| {
                let Some(slot) = weak.upgrade() else {
                    return false;
                };
                if let Some(&idx) = by_bid.get(bid)
                    && rebuilt[idx].1.arena.structural_digest == *expected_digest
                {
                    let map = &rebuilt[idx].2;
                    slot.store(Some(Arc::new(map.clone())));
                    lru.record(
                        (file_id, *bid, 1),
                        Arc::new(EvictableAstIdMapHandle {
                            file_id,
                            boundary_id: *bid,
                            digest: *expected_digest,
                            slot,
                        }),
                        4 * (map.node_to_local.len() + map.local_to_node.len()),
                    );
                    filled += 1;
                }
                true
            });
        }
        filled
    }
}

pub type LruSlotKey = (FileId, BoundaryId, u8);

struct LruEntry {
    slot: Arc<dyn Evictable>,
    approx_bytes: usize,
    last_access: u64,
}

struct LruState {
    used_bytes: usize,
    clock: u64,
    entries: BTreeMap<LruSlotKey, LruEntry>,
    /// Eviction queue ordered by monotonic access time. Recording, touching and evicting each
    /// take `O(log N)` time.
    by_access: BTreeMap<u64, LruSlotKey>,
}

/// A single least-recently-used eviction budget for green arenas, local AST ID maps and Layer 3
/// semantic handles.
pub struct ArenaBudgetLru {
    budget_bytes: usize,
    state: Mutex<LruState>,
}

impl ArenaBudgetLru {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            state: Mutex::new(LruState {
                used_bytes: 0,
                clock: 0,
                entries: BTreeMap::new(),
                by_access: BTreeMap::new(),
            }),
        }
    }

    pub fn record(&self, key: LruSlotKey, slot: Arc<dyn Evictable>, approx_bytes: usize) {
        let mut st = self.state.lock();
        st.clock += 1;
        let seq = st.clock;
        if let Some(prev) = st.entries.insert(
            key,
            LruEntry {
                slot,
                approx_bytes,
                last_access: seq,
            },
        ) {
            st.by_access.remove(&prev.last_access);
            st.used_bytes = st.used_bytes.saturating_sub(prev.approx_bytes);
        }
        st.by_access.insert(seq, key);
        st.used_bytes += approx_bytes;
        self.evict_excess(&mut st);
    }

    pub fn touch(&self, key: LruSlotKey) {
        let mut st = self.state.lock();
        st.clock += 1;
        let seq = st.clock;
        let prev_access = if let Some(entry) = st.entries.get_mut(&key) {
            let old = entry.last_access;
            entry.last_access = seq;
            Some(old)
        } else {
            None
        };
        if let Some(old) = prev_access {
            st.by_access.remove(&old);
            st.by_access.insert(seq, key);
        }
    }

    fn evict_excess(&self, st: &mut LruState) {
        while st.used_bytes > self.budget_bytes {
            let Some((_, vk)) = st.by_access.pop_first() else {
                break;
            };
            if let Some(victim) = st.entries.remove(&vk) {
                victim.slot.evict_now();
                st.used_bytes = st.used_bytes.saturating_sub(victim.approx_bytes);
            }
        }
    }

    pub fn evict_boundary(&self, file: FileId, bid: BoundaryId) {
        let mut st = self.state.lock();
        for layer in 0..=3 {
            if let Some(entry) = st.entries.remove(&(file, bid, layer)) {
                st.by_access.remove(&entry.last_access);
                entry.slot.evict_now();
                st.used_bytes = st.used_bytes.saturating_sub(entry.approx_bytes);
            }
        }
    }

    /// Evicts all K registered handles for the selected file in `O(K log N)` time, leaving other
    /// files untouched.
    pub fn evict_file(&self, file_id: FileId) {
        let mut st = self.state.lock();
        let keys: Vec<LruSlotKey> = st
            .entries
            .range((file_id, BoundaryId(0), 0)..=(file_id, BoundaryId(u64::MAX), u8::MAX))
            .map(|(&k, _)| k)
            .collect();
        for k in keys {
            if let Some(entry) = st.entries.remove(&k) {
                st.by_access.remove(&entry.last_access);
                entry.slot.evict_now();
                st.used_bytes = st.used_bytes.saturating_sub(entry.approx_bytes);
            }
        }
    }

    pub fn evict_all(&self) {
        let mut st = self.state.lock();
        for (_, entry) in std::mem::take(&mut st.entries) {
            entry.slot.evict_now();
        }
        st.by_access.clear();
        st.used_bytes = 0;
    }

    pub fn used_bytes(&self) -> usize {
        self.state.lock().used_bytes
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    fn make_tree(src: &str) -> (GreenSubtree, LocalAstIdMap) {
        let mut rt = HostRuntime::new();
        rt.start_node(1, false, 0);
        rt.push_token(10, 0, src.len() as u32, true);
        rt.finish_node();
        let out = TreeSink::build(src, &rt.events, TreeSinkConfig::simple(|_| None));
        (out.subtree, out.ast_ids)
    }

    #[test]
    fn evict_and_coalesced_backfill_full() {
        let (t1, id1) = make_tree("fn_a");
        let (t2, id2) = make_tree("fn_b");
        let h1 = EvictableGreenHandle::new_resident(FileId(1), BoundaryId(1), t1.clone());
        let a1 = EvictableAstIdMapHandle::new_resident(
            FileId(1),
            BoundaryId(1),
            t1.arena.structural_digest,
            id1.clone(),
        );
        let h2 = EvictableGreenHandle::new_resident(FileId(1), BoundaryId(2), t2.clone());
        let reg = FileHandleRegistry::new();
        reg.register(&h1);
        reg.register_ast_ids(&a1);
        reg.register(&h2);

        h1.evict();
        a1.evict();
        h2.evict();
        assert!(!h1.is_resident() && !a1.is_resident() && !h2.is_resident());

        let filled = reg.backfill_file_full(
            FileId(1),
            &[(BoundaryId(1), t1, id1), (BoundaryId(2), t2, id2)],
            &ArenaBudgetLru::new(1 << 20),
        );
        assert_eq!(filled, 3);
        assert!(h1.is_resident() && a1.is_resident() && h2.is_resident());
    }

    #[test]
    fn true_lru_evicts_least_recently_used_entry() {
        let (t1, _) = make_tree("aa");
        let (t2, _) = make_tree("bb");
        let (t3, _) = make_tree("cc");
        let h1 = EvictableGreenHandle::new_resident(FileId(1), BoundaryId(1), t1);
        let h2 = EvictableGreenHandle::new_resident(FileId(1), BoundaryId(2), t2);
        let h3 = EvictableGreenHandle::new_resident(FileId(1), BoundaryId(3), t3);

        let lru = ArenaBudgetLru::new(200);
        lru.record((FileId(1), BoundaryId(1), 0), Arc::new(h1.clone()), 100);
        lru.record((FileId(1), BoundaryId(2), 0), Arc::new(h2.clone()), 100);
        // Touch h1 so h2 becomes LRU
        lru.touch((FileId(1), BoundaryId(1), 0));
        lru.record((FileId(1), BoundaryId(3), 0), Arc::new(h3.clone()), 100);

        assert!(h1.is_resident(), "recently touched h1 must remain resident");
        assert!(!h2.is_resident(), "LRU h2 must be evicted");
        assert!(h3.is_resident(), "newly inserted h3 must remain resident");
    }
}
