use std::sync::Arc;

use dashmap::DashMap;
use parking_lot::RwLock;

use crate::id::SymbolId;

/// 单调递增、永不复用的分片无锁字符串驻留器
pub struct ConcurrentInterner {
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
        id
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
}
