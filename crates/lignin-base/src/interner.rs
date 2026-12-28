use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use dashmap::DashMap;
use parking_lot::RwLock;

use crate::id::{SymbolId, TypeTermDigest128, TypeTermId};

/// A sharded string interner that assigns monotonically increasing IDs and never reuses them.
pub struct ConcurrentInterner {
    resident: AtomicUsize,
    map: DashMap<Arc<str>, SymbolId>,
    vec: RwLock<Vec<Arc<str>>>,
}

impl Default for ConcurrentInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl ConcurrentInterner {
    pub fn new() -> Self {
        Self {
            resident: AtomicUsize::new(0),
            map: DashMap::new(),
            vec: RwLock::new(Vec::new()),
        }
    }

    pub fn intern(&self, text: &str) -> SymbolId {
        if let Some(id) = self.map.get(text) {
            return *id;
        }
        let mut vec = self.vec.write();
        if let Some(id) = self.map.get(text) {
            return *id;
        }
        let id = SymbolId(u32::try_from(vec.len()).expect("SymbolId overflow"));
        let arc: Arc<str> = Arc::from(text);
        vec.push(Arc::clone(&arc));
        self.map.insert(arc, id);
        self.resident.fetch_add(
            text.len() + 2 * size_of::<Arc<str>>() + 2 * size_of::<usize>() + size_of::<SymbolId>(),
            Ordering::Relaxed,
        );
        id
    }

    pub fn resident_bytes(&self) -> usize {
        self.resident.load(Ordering::Relaxed)
    }

    pub fn resolve(&self, id: SymbolId) -> Arc<str> {
        let vec = self.vec.read();
        Arc::clone(&vec[id.0 as usize])
    }

    pub fn len(&self) -> usize {
        self.vec.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A concurrent interner that caches `TypeTermDigest128` values and assigns increasing IDs.
pub struct TypeDigestInterner {
    map: DashMap<TypeTermDigest128, TypeTermId>,
    vec: RwLock<Vec<TypeTermDigest128>>,
}

impl Default for TypeDigestInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeDigestInterner {
    pub fn new() -> Self {
        Self {
            map: DashMap::new(),
            vec: RwLock::new(Vec::new()),
        }
    }

    pub fn intern_digest(&self, digest: TypeTermDigest128) -> TypeTermId {
        if let Some(id) = self.map.get(&digest) {
            return *id;
        }
        let mut vec = self.vec.write();
        if let Some(id) = self.map.get(&digest) {
            return *id;
        }
        let id = TypeTermId(u32::try_from(vec.len()).expect("TypeTermId overflow"));
        vec.push(digest);
        self.map.insert(digest, id);
        id
    }

    pub fn digest_of(&self, id: TypeTermId) -> Option<TypeTermDigest128> {
        self.vec.read().get(id.0 as usize).copied()
    }

    pub fn len(&self) -> usize {
        self.vec.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interner_monotonic_and_stable() {
        let interner = ConcurrentInterner::new();
        let a = interner.intern("alpha");
        let b = interner.intern("beta");
        let a2 = interner.intern("alpha");
        assert_eq!(a, a2);
        assert_ne!(a, b);
        assert_eq!(a.0, 0);
        assert_eq!(b.0, 1);
        assert_eq!(&*interner.resolve(a), "alpha");
        assert_eq!(&*interner.resolve(b), "beta");
    }

    #[test]
    fn type_digest_interner_roundtrip() {
        let interner = TypeDigestInterner::new();
        let d1 = TypeTermDigest128([1; 16]);
        let d2 = TypeTermDigest128([2; 16]);
        let id1 = interner.intern_digest(d1);
        let id2 = interner.intern_digest(d2);
        let id1_again = interner.intern_digest(d1);
        assert_eq!(id1, id1_again);
        assert_ne!(id1, id2);
        assert_eq!(interner.digest_of(id1), Some(d1));
        assert_eq!(interner.digest_of(id2), Some(d2));
        assert_eq!(interner.digest_of(TypeTermId(99)), None);
    }
}
