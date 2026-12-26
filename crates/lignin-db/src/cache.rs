//! redb 分片 KV 双层可重定位持久化缓存 `.lignin-cache/`（规格 06 §3.4）

use std::path::Path;

use lignin_base::{BoundaryId, CanonicalPredicateKey, Digest32, RuleId, StructuralDigest128};
use redb::{Database, ReadableDatabase, TableDefinition};

use crate::project::CanonicalUnitKey;
use crate::vfs::VfsPath;

const L1_CORE_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l1_core");
const L1_SLICE_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l1_slice");
const L2_SCC_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l2_scc");
const L2_BODY_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("l2_body");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L1CoreKey {
    pub lignin_version: u32,
    pub grammar_digest: Digest32,
    pub syntax_target_hash: u64,
    pub file_content_hash: Digest32,
}

impl L1CoreKey {
    pub fn to_bytes(self) -> [u8; 76] {
        let mut out = [0u8; 76];
        out[0..4].copy_from_slice(&self.lignin_version.to_le_bytes());
        out[4..36].copy_from_slice(&self.grammar_digest.0);
        out[36..44].copy_from_slice(&self.syntax_target_hash.to_le_bytes());
        out[44..76].copy_from_slice(&self.file_content_hash.0);
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L1BoundaryMeta {
    pub boundary_id: BoundaryId,
    pub rule_id: RuleId,
    pub digest: StructuralDigest128,
    pub has_self_attr_write: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct L1FileHeader {
    pub skeleton_digest: StructuralDigest128,
    pub boundaries: Box<[L1BoundaryMeta]>,
}

impl L1FileHeader {
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(20 + self.boundaries.len() * 27);
        buf.extend_from_slice(&self.skeleton_digest.0);
        buf.extend_from_slice(&(self.boundaries.len() as u32).to_le_bytes());
        for b in self.boundaries.iter() {
            buf.extend_from_slice(&b.boundary_id.0.to_le_bytes());
            buf.extend_from_slice(&b.rule_id.0.to_le_bytes());
            buf.extend_from_slice(&b.digest.0);
            buf.push(b.has_self_attr_write as u8);
        }
        buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 20 {
            return None;
        }
        let mut sk = [0u8; 16];
        sk.copy_from_slice(&bytes[0..16]);
        let count = u32::from_le_bytes(bytes[16..20].try_into().ok()?) as usize;
        let mut off = 20;
        let mut boundaries = Vec::with_capacity(count);
        for _ in 0..count {
            if off + 27 > bytes.len() {
                return None;
            }
            let bid = BoundaryId(u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?));
            let rid = RuleId(u16::from_le_bytes(bytes[off + 8..off + 10].try_into().ok()?));
            let mut dig = [0u8; 16];
            dig.copy_from_slice(&bytes[off + 10..off + 26]);
            let has_write = bytes[off + 26] != 0;
            off += 27;
            boundaries.push(L1BoundaryMeta {
                boundary_id: bid,
                rule_id: rid,
                digest: StructuralDigest128(dig),
                has_self_attr_write: has_write,
            });
        }
        Some(Self {
            skeleton_digest: StructuralDigest128(sk),
            boundaries: boundaries.into_boxed_slice(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L1FactSliceKey {
    pub l1_core_hash: Digest32,
    pub predicate_key: CanonicalPredicateKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L2SccInterfaceKey {
    pub lignin_version: u32,
    pub scc_members_l1_merkle: Digest32,
    pub tier_b_plugin_digest: Digest32,
    pub scc_unit_layout_hash: u64,
    pub scc_macro_context_hash: Digest32,
    pub external_upstream_interface_hash: Digest32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct L2BodyFactsKey {
    pub file_l1_core_hash: Digest32,
    pub own_scc_interface_hash: Digest32,
    pub body_imported_interfaces_hash: Digest32,
    pub unit_layout_hash: u64,
    pub tier_b_plugin_digest: Digest32,
    pub macro_context_hash: Digest32,
    pub predicate_key: CanonicalPredicateKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileFactSlicePack {
    pub transitive_sccs: Box<[(CanonicalUnitKey, Digest32)]>,
    pub blocks: Box<[BlockFactSliceEntry]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockFactSliceEntry {
    pub boundary_id: BoundaryId,
    /// 本块实际依赖的 transitive_sccs 下标（防止 A -> B -> C 传递投毒且保持同文件无关块零失效）
    pub dep_scc_indices: Box<[u16]>,
    pub payload: Box<[u8]>,
}

impl FileFactSlicePack {
    /// 逐块传递依赖校验：仅校验本块 dep_scc_indices 指向的 SCC 摘要
    pub fn validate_block<F>(&self, boundary_id: BoundaryId, mut current_scc_hash: F) -> bool
    where
        F: FnMut(&CanonicalUnitKey) -> Option<Digest32>,
    {
        let Some(entry) = self.blocks.iter().find(|b| b.boundary_id == boundary_id) else {
            return false;
        };
        for &idx in entry.dep_scc_indices.iter() {
            let Some((unit_key, expected)) = self.transitive_sccs.get(idx as usize) else {
                return false;
            };
            if current_scc_hash(unit_key).as_ref() != Some(expected) {
                return false;
            }
        }
        true
    }
}

/// 全维可重定位落盘信封（规格 06 §3.4.3）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedArtifactEnvelope<T> {
    pub local_files: Box<[VfsPath]>,
    pub local_units: Box<[CanonicalUnitKey]>,
    pub local_strings: Box<[Box<str>]>,
    pub payload: T,
}

pub struct DiskCache {
    db: Database,
}

impl DiskCache {
    pub fn open(path: &Path) -> Result<Self, redb::Error> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let db = Database::create(path)?;
        let write_txn = db.begin_write()?;
        {
            let _ = write_txn.open_table(L1_CORE_TABLE)?;
            let _ = write_txn.open_table(L1_SLICE_TABLE)?;
            let _ = write_txn.open_table(L2_SCC_TABLE)?;
            let _ = write_txn.open_table(L2_BODY_TABLE)?;
        }
        write_txn.commit()?;
        Ok(Self { db })
    }

    pub fn put_l1_header(&self, key: L1CoreKey, header: &L1FileHeader) -> Result<(), redb::Error> {
        let kb = key.to_bytes();
        let vb = header.encode();
        let txn = self.db.begin_write()?;
        {
            let mut tbl = txn.open_table(L1_CORE_TABLE)?;
            tbl.insert(kb.as_slice(), vb.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get_l1_header(&self, key: L1CoreKey) -> Result<Option<L1FileHeader>, redb::Error> {
        let kb = key.to_bytes();
        let txn = self.db.begin_read()?;
        let tbl = txn.open_table(L1_CORE_TABLE)?;
        Ok(tbl
            .get(kb.as_slice())?
            .and_then(|g| L1FileHeader::decode(g.value())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redb_l1_header_roundtrip_and_transitive_invalidation() {
        let dir = std::env::temp_dir().join("lignin_test_cache");
        let path = dir.join("cache.redb");
        let _ = std::fs::remove_file(&path);
        let cache = DiskCache::open(&path).unwrap();

        let key = L1CoreKey {
            lignin_version: 1,
            grammar_digest: Digest32([1; 32]),
            syntax_target_hash: 0,
            file_content_hash: Digest32([2; 32]),
        };
        let hdr = L1FileHeader {
            skeleton_digest: StructuralDigest128([3; 16]),
            boundaries: Box::new([L1BoundaryMeta {
                boundary_id: BoundaryId(42),
                rule_id: RuleId(7),
                digest: StructuralDigest128([4; 16]),
                has_self_attr_write: false,
            }]),
        };
        cache.put_l1_header(key, &hdr).unwrap();
        let got = cache.get_l1_header(key).unwrap();
        assert_eq!(got, Some(hdr));

        // Block 1 depends on C; Block 2 does NOT depend on C
        let unit_c = CanonicalUnitKey("pkg.c".into());
        let old_c = Digest32([9; 32]);
        let new_c = Digest32([10; 32]);
        let pack = FileFactSlicePack {
            transitive_sccs: Box::new([(unit_c.clone(), old_c)]),
            blocks: Box::new([
                BlockFactSliceEntry {
                    boundary_id: BoundaryId(1),
                    dep_scc_indices: Box::new([0]),
                    payload: Box::new([]),
                },
                BlockFactSliceEntry {
                    boundary_id: BoundaryId(2),
                    dep_scc_indices: Box::new([]),
                    payload: Box::new([]),
                },
            ]),
        };
        assert!(!pack.validate_block(BoundaryId(1), |u| (u == &unit_c).then_some(new_c)));
        assert!(pack.validate_block(BoundaryId(2), |u| (u == &unit_c).then_some(new_c)));

        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
