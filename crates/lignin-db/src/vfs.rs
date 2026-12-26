//! 虚拟文件系统（VFS）、MVCC 不可变快照与 UTF-8 / LossyTranscoded 编码守卫（规格 08 §1）

use std::collections::BTreeMap;
use std::sync::Arc;

use lignin_base::{Digest32, FileId};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VfsPath(pub Box<str>);

impl VfsPath {
    /// 归一化为 POSIX 风格规范路径
    pub fn new(raw: impl AsRef<str>) -> Self {
        let s = raw.as_ref().replace('\\', "/");
        Self(s.into_boxed_str())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct VfsRevision(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EncodingStatus {
    ValidUtf8,
    LossyTranscoded,
}

impl EncodingStatus {
    pub fn allows_rewrite(self) -> bool {
        matches!(self, Self::ValidUtf8)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RootKind {
    Workspace,
    Generated,
    Library,
    Stdlib,
}

#[derive(Clone, Debug)]
pub struct VfsFileEntry {
    pub file_id: FileId,
    pub path: VfsPath,
    pub root_kind: RootKind,
    pub encoding: EncodingStatus,
    pub content_hash: Digest32,
    pub text: Option<Arc<str>>,
}

#[derive(Clone, Debug)]
pub struct VfsSnapshot {
    pub revision: VfsRevision,
    entries: Arc<BTreeMap<FileId, VfsFileEntry>>,
    by_path: Arc<BTreeMap<VfsPath, FileId>>,
}

impl VfsSnapshot {
    pub fn entry(&self, file_id: FileId) -> Option<&VfsFileEntry> {
        self.entries.get(&file_id)
    }

    pub fn file_id(&self, path: &VfsPath) -> Option<FileId> {
        self.by_path.get(path).copied()
    }

    pub fn text(&self, file_id: FileId) -> Option<Arc<str>> {
        self.entries.get(&file_id)?.text.clone()
    }

    pub fn allows_rewrite(&self, file_id: FileId) -> bool {
        self.entries
            .get(&file_id)
            .is_some_and(|e| e.encoding.allows_rewrite() && e.root_kind == RootKind::Workspace)
    }

    pub fn check_content_hash(&self, file_id: FileId, disk_bytes: &[u8]) -> Result<(), ()> {
        let Some(entry) = self.entries.get(&file_id) else {
            return Err(());
        };
        let actual = Digest32(*blake3::hash(disk_bytes).as_bytes());
        if actual == entry.content_hash {
            Ok(())
        } else {
            Err(())
        }
    }

    pub fn files(&self) -> impl Iterator<Item = (&FileId, &VfsFileEntry)> {
        self.entries.iter()
    }
}

#[derive(Debug, Default)]
pub struct Vfs {
    next_file_id: u32,
    revision: VfsRevision,
    entries: BTreeMap<FileId, VfsFileEntry>,
    by_path: BTreeMap<VfsPath, FileId>,
}

impl Vfs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_file_bytes(&mut self, path: VfsPath, root_kind: RootKind, bytes: &[u8]) -> FileId {
        let hash = Digest32(*blake3::hash(bytes).as_bytes());
        let (text, encoding) = match std::str::from_utf8(bytes) {
            Ok(s) => (Arc::from(s), EncodingStatus::ValidUtf8),
            Err(_) => {
                let lossy = String::from_utf8_lossy(bytes);
                (Arc::from(lossy.as_ref()), EncodingStatus::LossyTranscoded)
            }
        };

        let file_id = if let Some(&existing) = self.by_path.get(&path) {
            existing
        } else {
            let id = FileId(self.next_file_id);
            self.next_file_id += 1;
            self.by_path.insert(path.clone(), id);
            id
        };

        self.entries.insert(
            file_id,
            VfsFileEntry {
                file_id,
                path,
                root_kind,
                encoding,
                content_hash: hash,
                text: Some(text),
            },
        );
        self.revision = VfsRevision(self.revision.0 + 1);
        file_id
    }

    pub fn set_file_str(&mut self, path: VfsPath, root_kind: RootKind, text: &str) -> FileId {
        self.set_file_bytes(path, root_kind, text.as_bytes())
    }

    pub fn evict_text(&mut self, file_id: FileId) {
        if let Some(entry) = self.entries.get_mut(&file_id) {
            entry.text = None;
        }
    }

    pub fn snapshot(&self) -> VfsSnapshot {
        VfsSnapshot {
            revision: self.revision,
            entries: Arc::new(self.entries.clone()),
            by_path: Arc::new(self.by_path.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mvcc_snapshot_pinning_and_lossy_guard() {
        let mut vfs = Vfs::new();
        let p_utf8 = VfsPath::new("src/main.go");
        let id_utf8 = vfs.set_file_str(p_utf8.clone(), RootKind::Workspace, "package main\n");
        let snap1 = vfs.snapshot();

        let p_latin = VfsPath::new("legacy/old.py");
        let id_latin = vfs.set_file_bytes(p_latin, RootKind::Workspace, &[0xFF, 0xFE, b'x']);
        vfs.set_file_str(p_utf8, RootKind::Workspace, "package main // v2\n");
        let snap2 = vfs.snapshot();

        assert_eq!(snap1.text(id_utf8).as_deref(), Some("package main\n"));
        assert_eq!(snap2.text(id_utf8).as_deref(), Some("package main // v2\n"));
        assert!(snap2.allows_rewrite(id_utf8));
        assert!(!snap2.allows_rewrite(id_latin));
        assert!(snap1.check_content_hash(id_utf8, b"package main\n").is_ok());
        assert!(snap1.check_content_hash(id_utf8, b"drifted!").is_err());
    }
}
