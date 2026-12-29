//! Stable language identities and compact handles scoped to one registry.
use crate::{Digest32, FileId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Opaque slot valid only in the registry that issued it. Never persist this value.
///
/// ```compile_fail
/// use lignin_base::LanguageId;
/// let id = LanguageId(42);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(transparent)]
pub struct LanguageId(u16);

/// A frontend, a named grammar plugin and an installed pack may implement the
/// same grammar. They occupy distinct namespaces even when their names match.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LanguageKey(Arc<str>);

impl LanguageKey {
    pub fn frontend(name: &str) -> Self {
        Self(format!("frontend:{name}").into())
    }

    pub fn plugin(name: &str) -> Self {
        Self(format!("plugin:{name}").into())
    }

    pub fn wasm(digest: Digest32) -> Self {
        Self(format!("wasm:{digest:x}").into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Fixed-size form for cache keys and virtual file paths.
    pub fn digest(&self) -> Digest32 {
        Digest32(*blake3::hash(self.as_str().as_bytes()).as_bytes())
    }
}

impl std::borrow::Borrow<str> for LanguageKey {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

/// Append-only. Cloning preserves all existing slots, including in snapshot forks.
#[derive(Clone, Debug)]
pub struct LanguageRegistry<T> {
    entries: Vec<(LanguageKey, T)>,
    keys: BTreeMap<LanguageKey, LanguageId>,
    extensions: BTreeMap<String, LanguageId>,
}

impl<T> Default for LanguageRegistry<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            keys: BTreeMap::new(),
            extensions: BTreeMap::new(),
        }
    }
}

impl<T> LanguageRegistry<T> {
    /// Reserve a slot only after validating the complete registration.
    pub fn register(
        &mut self,
        key: LanguageKey,
        extensions: &[&str],
        value: T,
    ) -> Result<LanguageId, String> {
        let name = key.as_str();
        if name
            .split_once(':')
            .is_none_or(|(_, s)| s.trim().is_empty() || s.contains('\0'))
        {
            return Err(format!("invalid language key {name:?}"));
        }
        if self.keys.contains_key(&key) {
            return Err(format!("duplicate language key {name}"));
        }
        let mut unique = BTreeSet::new();
        for ext in extensions {
            let ext = ext.trim_start_matches('.');
            if ext.is_empty() || !unique.insert(ext) || self.extensions.contains_key(ext) {
                return Err(format!("invalid or duplicate extension {ext}"));
            }
        }
        let id = LanguageId(
            self.entries
                .len()
                .try_into()
                .map_err(|_| "language IDs exhausted")?,
        );
        self.keys.insert(key.clone(), id);
        self.entries.push((key, value));
        for ext in unique {
            self.extensions.insert(ext.to_owned(), id);
        }
        Ok(id)
    }

    pub fn id(&self, key: &LanguageKey) -> Option<LanguageId> {
        self.keys.get(key).copied()
    }

    pub fn by_extension(&self, ext: &str) -> Option<LanguageId> {
        self.extensions.get(ext.trim_start_matches('.')).copied()
    }

    pub fn key(&self, id: LanguageId) -> &LanguageKey {
        &self.entries[usize::from(id.0)].0
    }

    pub fn get(&self, id: &LanguageId) -> Option<&T> {
        self.entries.get(usize::from(id.0)).map(|(_, v)| v)
    }

    /// Iterate in stable key order, independent of registration order.
    pub fn iter(&self) -> impl Iterator<Item = (LanguageId, &T)> {
        self.keys.values().map(|id| (*id, &self[id]))
    }

    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.iter().map(|(_, value)| value)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Translate a synthetic builtin file before writing a cache record.
    pub fn builtin_key(&self, file: FileId) -> Option<&LanguageKey> {
        let slot = FileId::BUILTIN_BASE.checked_sub(file.0)?;
        self.entries.get(slot as usize).map(|(key, _)| key)
    }

    /// Rebuild the synthetic file in this registry. A missing provider is a cache miss.
    pub fn builtin_file(&self, key: &str) -> Option<FileId> {
        self.keys.get(key).copied().map(FileId::builtins)
    }
}

impl<T> std::ops::Index<&LanguageId> for LanguageRegistry<T> {
    type Output = T;
    fn index(&self, id: &LanguageId) -> &T {
        &self.entries[usize::from(id.0)].1
    }
}

impl FileId {
    // Reserve a synthetic file per slot just below the all-ones sentinel.
    const BUILTIN_BASE: u32 = u32::MAX - 1;

    pub const fn builtins(language: LanguageId) -> Self {
        Self(Self::BUILTIN_BASE - language.0 as u32)
    }

    pub const fn is_builtin(self) -> bool {
        self.0 >= Self::BUILTIN_BASE - u16::MAX as u32 && self.0 <= Self::BUILTIN_BASE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_rejects_conflicts_without_reserving_keys_or_extensions() {
        let mut registry = LanguageRegistry::default();
        let static_key = LanguageKey::frontend("alpha");
        let plugin_key = LanguageKey::plugin("alpha");
        let first = registry
            .register(static_key.clone(), &["a"], "initial")
            .unwrap();

        for (key, extensions) in [
            (static_key.clone(), vec!["unused"]),
            (plugin_key.clone(), vec!["unused", ".a"]),
            (plugin_key.clone(), vec!["unused", ".unused"]),
            (plugin_key.clone(), vec!["unused", "."]),
            (LanguageKey::frontend(""), vec!["unused"]),
            (LanguageKey::plugin("a\0b"), vec!["unused"]),
        ] {
            assert!(registry.register(key, &extensions, "conflict").is_err());
            assert_eq!(registry.len(), 1);
            assert_eq!(registry.by_extension("unused"), None);
            assert_eq!(registry.by_extension("a"), Some(first));
            assert_eq!(registry[&first], "initial");
        }
        let second = registry
            .register(plugin_key.clone(), &[".unused"], "second")
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(registry.by_extension("unused"), Some(second));
        assert_eq!(registry.id(&plugin_key), Some(second));
        assert_eq!(registry.key(second), &plugin_key);
        assert_eq!(registry.key(first), &static_key);
        let pack = LanguageKey::wasm(Digest32([1; 32]));
        assert_ne!(pack, LanguageKey::wasm(Digest32([2; 32])));
        registry.register(pack.clone(), &[], "pack").unwrap();
        assert!(registry.register(pack, &[], "again").is_err());
    }

    #[test]
    fn every_slot_has_a_unique_builtin_file_and_exhaustion_does_not_wrap() {
        assert_eq!(std::mem::size_of::<LanguageId>(), 2);
        let mut registry = LanguageRegistry::default();
        for index in 0..=u16::MAX {
            let key = LanguageKey::plugin(&index.to_string());
            let id = registry.register(key.clone(), &[], ()).unwrap();
            let file = FileId::builtins(id);
            assert!(file.is_builtin());
            assert_eq!(registry.builtin_key(file), Some(&key));
        }
        let overflow = LanguageKey::plugin("overflow");
        assert!(
            registry
                .register(overflow.clone(), &["overflow"], ())
                .is_err()
        );
        assert_eq!(registry.len(), usize::from(u16::MAX) + 1);
        assert_eq!(registry.id(&overflow), None);
        assert_eq!(registry.by_extension("overflow"), None);
        assert!(!FileId(u32::MAX).is_builtin());
        assert!(!FileId(FileId::BUILTIN_BASE - u32::from(u16::MAX) - 1).is_builtin());
    }
}
