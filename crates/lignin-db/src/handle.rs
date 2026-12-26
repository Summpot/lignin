//! 可驱逐绿树/语义句柄、64 分片 FileHandleRegistry 与 ArenaBudgetLru（规格 06 §1, §3.1）

use std::collections::VecDeque;
use std::sync::{Arc, Weak};

use arc_swap::ArcSwapOption;
use lignin_base::{BoundaryId, FileId, StructuralDigest128};
use lignin_syntax::GreenSubtree;
use parking_lot::Mutex;

/// 内存可驱逐绿树句柄（PartialEq 严格锚定 128 位块级 StructuralDigest128，零 Revision 推进）
#[derive(Clone)]
pub struct EvictableGreenHandle {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub digest: StructuralDigest128,
    slot: Arc<ArcSwapOption<GreenSubtree>>,
}

impl PartialEq for EvictableGreenHandle {
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id
            && self.boundary_id == other.boundary_id
            && self.digest == other.digest
    }
}
impl Eq for EvictableGreenHandle {}

impl EvictableGreenHandle {
    pub fn new_resident(
        file_id: FileId,
        boundary_id: BoundaryId,
        subtree: GreenSubtree,
    ) -> Self {
        let digest = subtree.arena.structural_digest;
        Self {
            file_id,
            boundary_id,
            digest,
            slot: Arc::new(ArcSwapOption::from(Some(Arc::new(subtree)))),
        }
    }

    /// 预驱逐构造器：供 CI 热启动命中 L1FileHeader 时零解析初始化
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

/// Layer 3 块级语义可驱逐句柄
#[derive(Clone)]
pub struct EvictableBodySemHandle<T: Send + Sync + 'static> {
    pub file_id: FileId,
    pub boundary_id: BoundaryId,
    pub digest: StructuralDigest128,
    slot: Arc<ArcSwapOption<T>>,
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

    pub fn evict(&self) {
        self.slot.store(None);
    }

    pub fn load(&self) -> Option<Arc<T>> {
        self.slot.load_full()
    }
}

type WeakGreenEntry = (BoundaryId, StructuralDigest128, Weak<ArcSwapOption<GreenSubtree>>);

/// 64 分片弱引用注册表：单块触发重物化时一次性批量回填同文件全部匹配句柄（O(N)）
pub struct FileHandleRegistry {
    shards: Vec<Mutex<std::collections::BTreeMap<FileId, Vec<WeakGreenEntry>>>>,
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
            shards.push(Mutex::new(std::collections::BTreeMap::new()));
        }
        Self { shards }
    }

    #[inline]
    fn shard_idx(file_id: FileId) -> usize {
        (file_id.0 as usize) & 63
    }

    pub fn register(&self, handle: &EvictableGreenHandle) {
        let mut guard = self.shards[Self::shard_idx(handle.file_id)].lock();
        let vec = guard.entry(handle.file_id).or_default();
        vec.retain(|(_, _, w)| w.strong_count() > 0);
        vec.push((handle.boundary_id, handle.digest, handle.downgrade()));
    }

    /// 批量回填同文件所有摘要匹配的存活弱引用句柄，返回回填数量
    pub fn backfill_file(
        &self,
        file_id: FileId,
        rebuilt: &[(BoundaryId, GreenSubtree)],
    ) -> usize {
        let mut guard = self.shards[Self::shard_idx(file_id)].lock();
        let Some(entries) = guard.get_mut(&file_id) else {
            return 0;
        };
        let mut filled = 0usize;
        entries.retain(|(bid, expected_digest, weak)| {
            let Some(slot) = weak.upgrade() else {
                return false;
            };
            if let Some((_, tree)) = rebuilt.iter().find(|(b, _)| b == bid)
                && tree.arena.structural_digest == *expected_digest
            {
                slot.store(Some(Arc::new(tree.clone())));
                filled += 1;
            }
            true
        });
        filled
    }
}

/// 统一预算驱逐 LRU 队列
pub struct ArenaBudgetLru {
    budget_bytes: usize,
    used_bytes: usize,
    queue: Mutex<VecDeque<(EvictableGreenHandle, usize)>>,
}

impl ArenaBudgetLru {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            used_bytes: 0,
            queue: Mutex::new(VecDeque::new()),
        }
    }

    pub fn record(&mut self, handle: EvictableGreenHandle, approx_bytes: usize) {
        let mut q = self.queue.lock();
        q.push_back((handle, approx_bytes));
        self.used_bytes += approx_bytes;
        while self.used_bytes > self.budget_bytes {
            if let Some((old, sz)) = q.pop_front() {
                old.evict();
                self.used_bytes = self.used_bytes.saturating_sub(sz);
            } else {
                break;
            }
        }
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_syntax::{HostRuntime, TreeSink, TreeSinkConfig};

    fn make_tree(src: &str) -> GreenSubtree {
        let mut rt = HostRuntime::new(0, 0);
        rt.start_node(1, false, 0);
        rt.push_token(10, 0, src.len() as u32, true);
        rt.finish_node();
        TreeSink::build(src, &rt.events, TreeSinkConfig::simple(|_| None)).subtree
    }

    #[test]
    fn evict_and_coalesced_backfill() {
        let t1 = make_tree("fn_a");
        let t2 = make_tree("fn_b");
        let h1 = EvictableGreenHandle::new_resident(FileId(1), BoundaryId(1), t1.clone());
        let h2 = EvictableGreenHandle::new_resident(FileId(1), BoundaryId(2), t2.clone());
        let reg = FileHandleRegistry::new();
        reg.register(&h1);
        reg.register(&h2);

        h1.evict();
        h2.evict();
        assert!(!h1.is_resident());
        assert!(!h2.is_resident());

        let filled = reg.backfill_file(FileId(1), &[(BoundaryId(1), t1), (BoundaryId(2), t2)]);
        assert_eq!(filled, 2);
        assert!(h1.is_resident());
        assert!(h2.is_resident());
    }
}
