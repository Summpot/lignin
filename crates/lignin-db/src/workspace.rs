//! Workspace / WorkspaceSnapshot / DatalogBridge / LanguageBundle（规格 06 §2, §4）

use std::collections::BTreeMap;
use std::sync::Arc;

use lignin_base::{
    BoundaryId, CanonicalAstId, CanonicalPredicateKey, FileId, LanguageId, LineCol, LineIndex,
};
use lignin_ql::{
    BoundaryInternTable, FactProjector, FactTuple, RevisionToken, SessionAgnosticFactSlice,
};
use lignin_sem::SemanticDriver;
use lignin_std::SyntaxDriver;
use lignin_syntax::LigninFileTree;

use crate::handle::EvictableGreenHandle;
use crate::vfs::{RootKind, Vfs, VfsPath, VfsSnapshot};

#[derive(Clone)]
pub struct LanguageBundle {
    pub language_id: LanguageId,
    pub syntax: Arc<dyn SyntaxDriver>,
    pub semantic: Option<Arc<dyn SemanticDriver>>,
    pub facts: Option<Arc<dyn FactProjector>>,
}

/// 零拷贝 Pull↔Push 桥接器（按块 Arc::ptr_eq 短路 + 临时打包 O(k) 归并 Diff）
#[derive(Default)]
pub struct DatalogBridge {
    pub interns: BoundaryInternTable,
    applied: BTreeMap<(FileId, BoundaryId, CanonicalPredicateKey), (RevisionToken, Arc<SessionAgnosticFactSlice>)>,
}

impl DatalogBridge {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sync_slice(
        &mut self,
        rev: RevisionToken,
        file: FileId,
        boundary: BoundaryId,
        pred: CanonicalPredicateKey,
        new_slice: Arc<SessionAgnosticFactSlice>,
    ) -> Option<(Vec<FactTuple>, Vec<FactTuple>)> {
        let key = (file, boundary, pred);
        if let Some((_, prev)) = self.applied.get(&key)
            && Arc::ptr_eq(prev, &new_slice)
        {
            return None;
        }
        let old_packed = self
            .applied
            .get(&key)
            .map(|(_, prev)| self.interns.pack_slice(file, boundary, prev))
            .unwrap_or_default();
        let new_packed = self.interns.pack_slice(file, boundary, &new_slice);

        // O(k) 双指针有序归并 Diff
        let mut added = Vec::new();
        let mut removed = Vec::new();
        let (mut i, mut j) = (0usize, 0usize);
        while i < old_packed.len() && j < new_packed.len() {
            match old_packed[i].cmp(&new_packed[j]) {
                std::cmp::Ordering::Less => {
                    removed.push(old_packed[i].clone());
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    added.push(new_packed[j].clone());
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    i += 1;
                    j += 1;
                }
            }
        }
        removed.extend_from_slice(&old_packed[i..]);
        added.extend_from_slice(&new_packed[j..]);

        self.applied.insert(key, (rev, new_slice));
        Some((added, removed))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedSpan {
    pub file: FileId,
    pub path: VfsPath,
    pub line_col: LineCol,
}

#[derive(Clone)]
pub struct WorkspaceSnapshot {
    pub vfs: VfsSnapshot,
    trees: Arc<BTreeMap<FileId, LigninFileTree>>,
    skeletons: Arc<BTreeMap<FileId, EvictableGreenHandle>>,
}

impl WorkspaceSnapshot {
    pub fn tree(&self, file_id: FileId) -> Option<&LigninFileTree> {
        self.trees.get(&file_id)
    }

    pub fn skeleton_handle(&self, file_id: FileId) -> Option<&EvictableGreenHandle> {
        self.skeletons.get(&file_id)
    }

    /// 展现层延迟坐标解析
    pub fn resolve_spans(&self, ids: &[CanonicalAstId]) -> Vec<ResolvedSpan> {
        let mut out = Vec::with_capacity(ids.len());
        for cid in ids {
            let Some(entry) = self.vfs.entry(cid.file) else {
                continue;
            };
            let line_col = entry
                .text
                .as_deref()
                .map(|t| {
                    let idx = LineIndex::new(t);
                    idx.line_col_utf8(lignin_base::TextSize(0))
                })
                .unwrap_or_default();
            out.push(ResolvedSpan {
                file: cid.file,
                path: entry.path.clone(),
                line_col,
            });
        }
        out
    }
}

#[derive(Default)]
pub struct Workspace {
    vfs: Vfs,
    languages: BTreeMap<LanguageId, LanguageBundle>,
    trees: BTreeMap<FileId, LigninFileTree>,
    skeletons: BTreeMap<FileId, EvictableGreenHandle>,
    revision: u64,
}

impl Workspace {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_language(&mut self, bundle: LanguageBundle) {
        self.languages.insert(bundle.language_id, bundle);
    }

    pub fn add_file(
        &mut self,
        path: VfsPath,
        root_kind: RootKind,
        language_id: LanguageId,
        content: &str,
    ) -> FileId {
        let fid = self.vfs.set_file_str(path, root_kind, content);
        if let Some(bundle) = self.languages.get(&language_id) {
            let tree = bundle.syntax.parse_file(content, None);
            let sk_handle = EvictableGreenHandle::new_resident(
                fid,
                BoundaryId::ROOT,
                tree.erased_skeleton.clone(),
            );
            self.trees.insert(fid, tree);
            self.skeletons.insert(fid, sk_handle);
        }
        self.revision += 1;
        fid
    }

    pub fn snapshot(&self) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            vfs: self.vfs.snapshot(),
            trees: Arc::new(self.trees.clone()),
            skeletons: Arc::new(self.skeletons.clone()),
        }
    }

    pub fn revision(&self) -> RevisionToken {
        RevisionToken(self.revision)
    }
}
