use smallvec::SmallVec;

macro_rules! define_id {
    ($name:ident, $inner:ty) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
        #[repr(transparent)]
        pub struct $name(pub $inner);
    };
}

define_id!(FileId, u32);
define_id!(UnitId, u32);
define_id!(LanguageId, u16);
define_id!(RuleId, u16);
define_id!(NodeId, u32);
define_id!(LocalNodeIndex, u32);
define_id!(SymbolId, u32);
define_id!(TypeTermId, u32);
define_id!(LexModeId, u16);
define_id!(ScopeId, u32);
define_id!(DeclId, u32);
define_id!(BoundaryInternId, u32);

/// 域分离 BLAKE3-64 复合路径锚定的边界 ID（0 保留给文件顶层骨架）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct BoundaryId(pub u64);

impl BoundaryId {
    pub const ROOT: Self = Self(0);
    const DOMAIN: &'static [u8] = b"lignin.boundary.v1";
    const ANON_TAG: &'static [u8] = b"__anon__";

    pub fn compute(
        parent: BoundaryId,
        node_kind: u16,
        anchor_key_bytes: &[u8],
        occurrence_index: u32,
    ) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(Self::DOMAIN);
        h.update(&parent.0.to_le_bytes());
        h.update(&node_kind.to_le_bytes());
        h.update(&(anchor_key_bytes.len() as u32).to_le_bytes());
        h.update(anchor_key_bytes);
        h.update(&occurrence_index.to_le_bytes());
        let out = h.finalize();
        let raw = u64::from_le_bytes(out.as_bytes()[..8].try_into().unwrap());
        Self(if raw == 0 { 1 } else { raw })
    }

    pub fn compute_anon(parent: BoundaryId, node_kind: u16, occurrence_index: u32) -> Self {
        Self::compute(parent, node_kind, Self::ANON_TAG, occurrence_index)
    }

    #[inline]
    pub const fn is_root(self) -> bool {
        self.0 == 0
    }
}

/// 位置无关的规范 128 位节点身份
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct CanonicalAstId {
    pub file: FileId,
    pub boundary: BoundaryId,
    pub local: LocalNodeIndex,
}

impl CanonicalAstId {
    #[inline]
    pub const fn new(file: FileId, boundary: BoundaryId, local: LocalNodeIndex) -> Self {
        Self {
            file,
            boundary,
            local,
        }
    }
}

/// Datalog 会话内压缩的 64 位节点键：[ 高 32 位: BoundaryInternId | 低 32 位: LocalNodeIndex ]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct SessionAstId(pub u64);

impl SessionAstId {
    #[inline]
    pub const fn pack(boundary: BoundaryInternId, local: LocalNodeIndex) -> Self {
        Self(((boundary.0 as u64) << 32) | (local.0 as u64))
    }

    #[inline]
    pub const fn boundary_intern(self) -> BoundaryInternId {
        BoundaryInternId((self.0 >> 32) as u32)
    }

    #[inline]
    pub const fn local_index(self) -> LocalNodeIndex {
        LocalNodeIndex(self.0 as u32)
    }
}

/// 跨进程确定性规范谓词键
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(transparent)]
pub struct CanonicalPredicateKey(pub u64);

impl CanonicalPredicateKey {
    pub fn compute(namespace: &str, name: &str, arity: u8, schema_version: u16) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.pred.v1\0");
        h.update(namespace.as_bytes());
        h.update(b"\0");
        h.update(name.as_bytes());
        h.update(&[arity]);
        h.update(&schema_version.to_le_bytes());
        let out = h.finalize();
        Self(u64::from_le_bytes(out.as_bytes()[..8].try_into().unwrap()))
    }
}

/// 128 位确定性结构摘要（BLAKE3-128）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct StructuralDigest128(pub [u8; 16]);

/// 256 位摘要（SHA-256 / BLAKE3-256）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Digest32(pub [u8; 32]);

/// 跨进程确定性编译单元规范键（独立于进程内 FileId/UnitId 分配顺序，规格 04 §3.2 & 06 §3.4）
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct CanonicalUnitKey(pub String);

impl CanonicalUnitKey {
    #[inline]
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for CanonicalUnitKey {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// 128 位 TypeTerm 规范结构摘要
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct TypeTermDigest128(pub [u8; 16]);

/// 类型擦除的解析边界状态快照（EncodedBoundaryState，规格 07 §2.1）
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct EncodedBoundaryState(pub SmallVec<[u32; 8]>);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boundary_id_domain_and_nonzero() {
        let a = BoundaryId::compute(BoundaryId::ROOT, 1, b"foo", 0);
        let b = BoundaryId::compute(BoundaryId::ROOT, 1, b"bar", 0);
        let c = BoundaryId::compute(BoundaryId::ROOT, 1, b"foo", 1);
        let d = BoundaryId::compute(a, 1, b"foo", 0);
        let anon = BoundaryId::compute_anon(BoundaryId::ROOT, 1, 0);
        assert_ne!(a, BoundaryId::ROOT);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_ne!(a, anon);
        assert_eq!(a, BoundaryId::compute(BoundaryId::ROOT, 1, b"foo", 0));
    }

    #[test]
    fn session_ast_id_pack_unpack() {
        let b = BoundaryInternId(0x1234_5678);
        let l = LocalNodeIndex(0x9ABC_DEF0);
        let packed = SessionAstId::pack(b, l);
        assert_eq!(packed.boundary_intern(), b);
        assert_eq!(packed.local_index(), l);
    }

    #[test]
    fn canonical_predicate_key_deterministic() {
        let k1 = CanonicalPredicateKey::compute("std", "u_call_expr", 1, 1);
        let k2 = CanonicalPredicateKey::compute("std", "u_call_expr", 1, 1);
        let k3 = CanonicalPredicateKey::compute("std", "u_call_expr", 2, 1);
        let k4 = CanonicalPredicateKey::compute("py", "u_call_expr", 1, 1);
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
    }
}
