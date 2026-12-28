//! Virtual file system with immutable snapshots, symlink deduplication, `.gitignore` filtering
//! and rewrite restrictions for transcoded files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lignin_base::{Diagnostic, Digest32, FileId, LineCol, LineIndex, TextRange, TextSize};
use lignin_ql::RematerializeError;
use lignin_sem::{PreprocessSourceHook, PreprocessedSource};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VfsPath(pub Box<str>);

impl VfsPath {
    /// Normalizes path separators to forward slashes.
    pub fn new(raw: impl AsRef<str>) -> Self {
        let s = raw.as_ref().replace('\\', "/");
        Self(s.into_boxed_str())
    }

    /// Canonicalizes the path when possible and normalizes separators for the VFS.
    pub fn from_os_path(path: &Path) -> Self {
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let s = canon.to_string_lossy().replace('\\', "/");
        // Strip the Windows extended-length prefix `//?/`.
        let cleaned = s.strip_prefix("//?/").unwrap_or(&s);
        Self(cleaned.into())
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

impl RootKind {
    pub fn is_external(self) -> bool {
        matches!(self, Self::Library | Self::Stdlib)
    }

    /// Classify the canonical disk path even when a caller targets a single file.
    pub fn classify(self, path: &VfsPath, bytes: &[u8]) -> Self {
        if self != Self::Workspace {
            return self;
        }
        let directories = path.as_str().rsplit_once('/').map_or("", |(dir, _)| dir);
        if directories.split('/').any(|dir| {
            ["vendor", "site-packages", "dist-packages"]
                .iter()
                .any(|name| {
                    if cfg!(windows) {
                        dir.eq_ignore_ascii_case(name)
                    } else {
                        dir == *name
                    }
                })
        }) {
            return Self::Library;
        }
        if path.as_str().ends_with(".go")
            && bytes
                .split(|&b| b == b'\n')
                .map(|line| line.trim_ascii())
                .take_while(|line| !line.starts_with(b"package "))
                .any(|line| {
                    line.starts_with(b"// Code generated ") && line.ends_with(b" DO NOT EDIT.")
                })
        {
            return Self::Generated;
        }
        self
    }
}

#[derive(Clone, Debug)]
pub struct VfsFileEntry {
    pub interface_only: bool,
    pub file_id: FileId,
    pub path: VfsPath,
    pub os_path: Option<PathBuf>,
    pub root_kind: RootKind,
    pub encoding: EncodingStatus,
    pub content_hash: Digest32,
    pub text: Option<Arc<str>>,
    pub preprocessed: Option<Arc<PreprocessedSource>>,
    pub preprocess_faults: Arc<[Diagnostic]>,
}

impl VfsFileEntry {
    pub fn analysis_text(&self) -> Option<&Arc<str>> {
        self.preprocessed
            .as_ref()
            .map(|view| &view.text)
            .or(self.text.as_ref())
    }

    pub fn allows_rewrite(&self) -> bool {
        self.encoding.allows_rewrite()
            && self.root_kind == RootKind::Workspace
            && self.preprocess_faults.is_empty()
            && self
                .preprocessed
                .as_ref()
                .is_none_or(|view| view.allows_rewrite)
    }

    pub fn original_position(&self, point: LineCol) -> LineCol {
        let Some(view) = &self.preprocessed else {
            return point;
        };
        let upper = view
            .line_map
            .partition_point(|(generated, _)| *generated <= point.line);
        if upper == 0 {
            return point;
        }
        let (generated, original) = view.line_map[upper - 1];
        LineCol {
            line: original.saturating_add(point.line - generated),
            col: point.col,
        }
    }

    pub fn original_diagnostics(&self, diags: &Arc<[Diagnostic]>) -> Arc<[Diagnostic]> {
        let Some(view) = &self.preprocessed else {
            return diags.clone();
        };
        let mut out = diags.to_vec();
        if !view.line_map.is_empty()
            && !diags.is_empty()
            && let Some(src) = &self.text
        {
            let expanded = LineIndex::new(&view.text);
            let original = LineIndex::new(src);
            let map = |offset| {
                original
                    .offset_from_utf8(self.original_position(expanded.line_col_utf8(offset)))
                    .unwrap_or(TextSize(src.len() as u32))
                    .min(TextSize(src.len() as u32))
            };
            for d in &mut out {
                let start = map(d.range.start);
                d.range = TextRange::new(start, map(d.range.end).max(start));
            }
        }
        out.extend_from_slice(&self.preprocess_faults);
        out.into()
    }
}

/// Detects non-UTF-8 Python encoding declarations such as `# coding=cp1252` in the first two
/// lines (PEP 263).
fn detect_non_utf8_coding_cookie(bytes: &[u8]) -> Option<String> {
    let mut lines = bytes.split(|&b| b == b'\n').take(2);
    for line in &mut lines {
        let s = String::from_utf8_lossy(line);
        let lower = s.trim_start().to_ascii_lowercase();
        if !lower.starts_with('#') {
            if lower.is_empty() {
                continue;
            }
            break;
        }
        if let Some(idx) = lower.find("coding") {
            let rest = lower[idx + 6..].trim_start();
            let rest = rest
                .strip_prefix(':')
                .or_else(|| rest.strip_prefix('='))
                .map(str::trim_start);
            if let Some(r) = rest {
                let enc: String = r
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    .collect();
                if !enc.is_empty() && !matches!(enc.as_str(), "utf-8" | "utf8" | "utf_8" | "ascii")
                {
                    return Some(enc);
                }
            }
        }
    }
    None
}

fn decode_bytes(path: &VfsPath, bytes: &[u8]) -> (Arc<str>, EncodingStatus) {
    if (path.as_str().ends_with(".py") || path.as_str().ends_with(".pyi"))
        && detect_non_utf8_coding_cookie(bytes).is_some()
    {
        // Decode as Latin-1 for analysis and mark the result as lossy to prevent writes.
        let s: String = bytes.iter().map(|&b| b as char).collect();
        return (Arc::from(s), EncodingStatus::LossyTranscoded);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => (Arc::from(s), EncodingStatus::ValidUtf8),
        Err(_) => {
            let lossy = String::from_utf8_lossy(bytes);
            (Arc::from(lossy.as_ref()), EncodingStatus::LossyTranscoded)
        }
    }
}

#[derive(Clone, Debug)]
pub struct VfsSnapshot {
    pub revision: VfsRevision,
    entries: Arc<BTreeMap<FileId, VfsFileEntry>>,
    by_path: Arc<BTreeMap<VfsPath, FileId>>,
}

impl VfsSnapshot {
    /// Project-relative names retain the original FileIds and disk handles.
    pub fn relative_to(&self, root: &Path) -> Self {
        self.module_paths(root, &BTreeMap::new())
    }

    pub(crate) fn module_paths(&self, root: &Path, names: &BTreeMap<FileId, VfsPath>) -> Self {
        let root = VfsPath::from_os_path(root);
        let prefix = format!("{}/", root.as_str().trim_end_matches('/'));
        let mut entries = (*self.entries).clone();
        for entry in entries.values_mut() {
            if let Some(name) = names.get(&entry.file_id) {
                entry.path = name.clone();
            } else if let Some(path) = entry.path.as_str().strip_prefix(&prefix) {
                entry.path = VfsPath::new(path);
            }
        }
        let by_path = entries
            .iter()
            .map(|(&id, e)| (e.path.clone(), id))
            .collect();
        Self {
            revision: self.revision,
            entries: Arc::new(entries),
            by_path: Arc::new(by_path),
        }
    }

    pub fn entry(&self, file_id: FileId) -> Option<&VfsFileEntry> {
        self.entries.get(&file_id)
    }

    pub fn file_id(&self, path: &VfsPath) -> Option<FileId> {
        self.by_path.get(path).copied()
    }

    pub fn text(&self, file_id: FileId) -> Option<Arc<str>> {
        self.entries.get(&file_id)?.text.clone()
    }

    /// Returns text pinned by the snapshot in constant time. After eviction, reopens the file and
    /// reports `ExternalDrift` if its content hash has changed.
    pub fn load_or_verify_text(&self, file_id: FileId) -> Result<Arc<str>, RematerializeError> {
        let Some(entry) = self.entries.get(&file_id) else {
            return Err(RematerializeError::IoError(
                format!("unknown file ID {}", file_id.0).into(),
            ));
        };
        if let Some(ref t) = entry.text {
            return Ok(t.clone());
        }
        let Some(ref os_path) = entry.os_path else {
            return Err(RematerializeError::IoError(
                format!("cannot reload file {} without a path on disk", file_id.0).into(),
            ));
        };
        let bytes = std::fs::read(os_path).map_err(|e| {
            RematerializeError::IoError(lignin_base::diag::io_error("cannot reload file", e).into())
        })?;
        let actual = Digest32(*blake3::hash(&bytes).as_bytes());
        if actual != entry.content_hash {
            return Err(RematerializeError::ExternalDrift { file: file_id });
        }
        let (decoded, _) = decode_bytes(&entry.path, &bytes);
        Ok(decoded)
    }

    pub fn load_analysis_text(&self, file: FileId) -> Result<Arc<str>, RematerializeError> {
        let raw = self.load_or_verify_text(file)?;
        Ok(self
            .entry(file)
            .and_then(|e| e.preprocessed.as_ref())
            .map(|view| view.text.clone())
            .unwrap_or(raw))
    }

    pub fn allows_rewrite(&self, file_id: FileId) -> bool {
        self.entries
            .get(&file_id)
            .is_some_and(VfsFileEntry::allows_rewrite)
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

#[derive(Clone, Debug)]
struct IgnoreRule {
    negated: bool,
    base_prefix: String,
    pattern: String,
}

fn parse_gitignore_rules(dir: &Path, base_prefix: &str, out: &mut Vec<IgnoreRule>) {
    let gi = dir.join(".gitignore");
    let Ok(content) = std::fs::read_to_string(gi) else {
        return;
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (negated, pat) = if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest.trim())
        } else {
            (false, trimmed)
        };
        let cleaned = pat.trim_end_matches('/').to_string();
        if !cleaned.is_empty() {
            out.push(IgnoreRule {
                negated,
                base_prefix: base_prefix.to_string(),
                pattern: cleaned,
            });
        }
    }
}

fn default_ignore_rules(root: &Path, extra_ignores: &[String]) -> Vec<IgnoreRule> {
    let mut rules = Vec::new();
    for d in [
        ".git",
        "target",
        ".lignin-cache",
        "node_modules",
        "vendor",
        "site-packages",
        "dist-packages",
        ".venv",
        "venv",
        "__pycache__",
    ] {
        rules.push(IgnoreRule {
            negated: false,
            base_prefix: String::new(),
            pattern: d.to_string(),
        });
    }
    parse_gitignore_rules(root, "", &mut rules);
    for ex in extra_ignores {
        let trimmed = ex.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (negated, pat) = if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest.trim())
        } else {
            (false, trimmed)
        };
        rules.push(IgnoreRule {
            negated,
            base_prefix: String::new(),
            pattern: pat.trim_end_matches('/').to_string(),
        });
    }
    rules
}

fn glob_match_segment(pat: &str, text: &str) -> bool {
    if pat == "*" || pat == "**" {
        return true;
    }
    if let Some((pre, suf)) = pat.split_once('*') {
        text.starts_with(pre) && text.ends_with(suf) && text.len() >= pre.len() + suf.len()
    } else {
        pat == text
    }
}

fn match_ignore_rule(rel: &str, rule: &IgnoreRule) -> bool {
    let local_rel = if rule.base_prefix.is_empty() {
        rel
    } else if let Some(stripped) = rel.strip_prefix(&format!("{}/", rule.base_prefix)) {
        stripped
    } else {
        return false;
    };
    let name = local_rel.rsplit('/').next().unwrap_or(local_rel);
    let p = rule.pattern.trim_start_matches('/');
    if let Some(sub) = p.strip_prefix("**/") {
        return local_rel == sub
            || local_rel.ends_with(&format!("/{sub}"))
            || glob_match_segment(sub, name);
    }
    if let Some(pre) = p.strip_suffix("/**") {
        return local_rel == pre || local_rel.starts_with(&format!("{pre}/"));
    }
    if p.contains('/') {
        local_rel == p || local_rel.starts_with(&format!("{p}/"))
    } else {
        glob_match_segment(p, name) || local_rel == p || local_rel.starts_with(&format!("{p}/"))
    }
}

fn is_ignored_rules(rel: &str, rules: &[IgnoreRule]) -> bool {
    let mut ignored = false;
    for r in rules {
        if match_ignore_rule(rel, r) {
            ignored = !r.negated;
        }
    }
    ignored
}

#[derive(Debug, Default)]
pub struct Vfs {
    next_file_id: u32,
    revision: VfsRevision,
    entries: BTreeMap<FileId, VfsFileEntry>,
    by_path: BTreeMap<VfsPath, FileId>,
}

impl Vfs {
    pub(crate) fn from_snapshot(source: &VfsSnapshot) -> Self {
        Self {
            next_file_id: source.entries.keys().next_back().map_or(0, |id| id.0 + 1),
            entries: (*source.entries).clone(),
            by_path: (*source.by_path).clone(),
            revision: source.revision,
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn entry(&self, file: FileId) -> Option<&VfsFileEntry> {
        self.entries.get(&file)
    }

    pub fn remove(&mut self, file: FileId) -> bool {
        let Some(entry) = self.entries.remove(&file) else {
            return false;
        };
        self.by_path.remove(&entry.path);
        self.revision.0 += 1;
        true
    }

    pub(crate) fn preprocess(&mut self, file: FileId, hooks: &[Arc<dyn PreprocessSourceHook>]) {
        if hooks.is_empty() {
            return;
        }
        let entry = self.entries.get_mut(&file).unwrap();
        let raw = entry.text.clone().unwrap();
        let mut text = raw.clone();
        let mut allows_rewrite = true;
        let mut faults = Vec::new();
        let mut line_map = Vec::<(u32, u32)>::new();
        for hook in hooks {
            match hook.preprocess(&text) {
                Ok(view) => {
                    allows_rewrite &= view.allows_rewrite && view.text == text;
                    if !view.line_map.is_empty() {
                        let mut mapping = view.line_map.into_vec();
                        mapping.sort_by_key(|&(generated, _)| generated);
                        // Compose the breakpoints of both piecewise-linear source maps.
                        let mut combined = Vec::new();
                        for (i, &(dst, src)) in mapping.iter().enumerate() {
                            let offset = line_map.partition_point(|&(line, _)| line <= src);
                            let original = if offset == 0 {
                                src
                            } else {
                                let (from, to) = line_map[offset - 1];
                                to.saturating_add(src - from)
                            };
                            combined.push((dst, original));
                            for &(line, to) in &line_map[offset..] {
                                let next = dst.saturating_add(line - src);
                                if mapping.get(i + 1).is_some_and(|&(end, _)| next >= end) {
                                    break;
                                }
                                combined.push((next, to));
                            }
                        }
                        line_map = combined;
                    }
                    text = view.text;
                }
                Err(diag) => {
                    faults.push(diag);
                    allows_rewrite = false;
                }
            }
        }
        entry.preprocessed = Some(Arc::new(PreprocessedSource {
            text,
            line_map: line_map.into(),
            allows_rewrite,
        }));
        entry.preprocess_faults = faults.into();
    }

    pub fn edit_utf8(&mut self, file: FileId, source: &str) {
        let entry = self.entries.get_mut(&file).expect("registered source");
        entry.content_hash = Digest32(*blake3::hash(source.as_bytes()).as_bytes());
        entry.text = Some(Arc::from(source));
        self.revision.0 += 1;
    }

    pub fn set_file_bytes(&mut self, path: VfsPath, root_kind: RootKind, bytes: &[u8]) -> FileId {
        self.set_file_bytes_with_os_path(path, None, root_kind, bytes)
    }

    pub fn set_file_bytes_with_os_path(
        &mut self,
        path: VfsPath,
        os_path: Option<PathBuf>,
        root_kind: RootKind,
        bytes: &[u8],
    ) -> FileId {
        let hash = Digest32(*blake3::hash(bytes).as_bytes());
        let (text, encoding) = decode_bytes(&path, bytes);
        let root_kind = root_kind.classify(&path, bytes);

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
                interface_only: false,
                file_id,
                path,
                os_path,
                root_kind,
                encoding,
                content_hash: hash,
                preprocessed: None,
                preprocess_faults: Arc::default(),
                text: Some(text),
            },
        );
        self.revision = VfsRevision(self.revision.0 + 1);
        file_id
    }

    pub fn set_file_str(&mut self, path: VfsPath, root_kind: RootKind, text: &str) -> FileId {
        self.set_file_bytes(path, root_kind, text.as_bytes())
    }

    pub(crate) fn mark_interface(&mut self, file: FileId) {
        if let Some(entry) = self.entries.get_mut(&file) {
            entry.interface_only = true;
        }
    }

    pub fn set_disk_file(
        &mut self,
        os_path: &Path,
        root_kind: RootKind,
    ) -> std::io::Result<FileId> {
        let canon = std::fs::canonicalize(os_path)?;
        let bytes = std::fs::read(&canon)?;
        let vpath = VfsPath::from_os_path(&canon);
        Ok(self.set_file_bytes_with_os_path(vpath, Some(canon), root_kind, &bytes))
    }

    /// Registers a disk file with its BLAKE3 digest and encoding, leaving `text` unset. A later
    /// read verifies the digest before returning the text.
    pub fn register_cold_file(
        &mut self,
        os_path: &Path,
        root_kind: RootKind,
    ) -> std::io::Result<FileId> {
        let canon = std::fs::canonicalize(os_path)?;
        let bytes = std::fs::read(&canon)?;
        let hash = Digest32(*blake3::hash(&bytes).as_bytes());
        let vpath = VfsPath::from_os_path(&canon);
        let (_, encoding) = decode_bytes(&vpath, &bytes);
        let root_kind = root_kind.classify(&vpath, &bytes);

        let file_id = if let Some(&existing) = self.by_path.get(&vpath) {
            existing
        } else {
            let id = FileId(self.next_file_id);
            self.next_file_id += 1;
            self.by_path.insert(vpath.clone(), id);
            id
        };

        self.entries.insert(
            file_id,
            VfsFileEntry {
                interface_only: false,
                file_id,
                path: vpath,
                os_path: Some(canon),
                root_kind,
                encoding,
                content_hash: hash,
                preprocessed: None,
                preprocess_faults: Arc::default(),
                text: None,
            },
        );
        self.revision = VfsRevision(self.revision.0 + 1);
        Ok(file_id)
    }

    /// Loads files under a directory, deduplicating symlinks and applying nested `.gitignore`
    /// rules (including `!` and `**`) and additional exclusions.
    pub fn load_directory(
        &mut self,
        root: &Path,
        root_kind: RootKind,
        extra_ignores: &[String],
    ) -> std::io::Result<Vec<FileId>> {
        Self::discover_paths(root, extra_ignores)?
            .into_iter()
            .map(|path| self.set_disk_file(&path, root_kind))
            .collect()
    }

    /// Reads only ignore rules. The loader filters by language before reading file contents.
    pub fn discover_paths(root: &Path, extra_ignores: &[String]) -> std::io::Result<Vec<PathBuf>> {
        let canon_root = std::fs::canonicalize(root)?;
        let mut rules = default_ignore_rules(&canon_root, extra_ignores);

        let mut seen_canon = BTreeSet::from([canon_root.clone()]);
        let mut stack: Vec<(PathBuf, String)> = vec![(canon_root.clone(), String::new())];
        let mut loaded = Vec::new();

        while let Some((dir, rel_dir)) = stack.pop() {
            if !rel_dir.is_empty() {
                parse_gitignore_rules(&dir, &rel_dir, &mut rules);
            }
            let mut entries = std::fs::read_dir(&dir)?.collect::<std::io::Result<Vec<_>>>()?;
            entries.sort_by_key(|e| e.path());
            for entry in entries {
                let raw_path = entry.path();
                let Ok(canon) = std::fs::canonicalize(&raw_path) else {
                    continue;
                };
                let rel = raw_path
                    .strip_prefix(&canon_root)
                    .unwrap_or(&raw_path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if is_ignored_rules(&rel, &rules)
                    || !canon.starts_with(&canon_root)
                    || !seen_canon.insert(canon.clone())
                {
                    continue;
                }
                if canon.is_dir() {
                    stack.push((canon, rel));
                } else if canon.is_file() {
                    loaded.push(canon);
                }
            }
        }
        loaded.sort();
        Ok(loaded)
    }

    pub fn evict_text(&mut self, file_id: FileId) {
        if let Some(entry) = self.entries.get_mut(&file_id)
            && entry.os_path.is_some()
        {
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
        let p_cookie = VfsPath::new("legacy/cookie.py");
        let id_cookie = vfs.set_file_bytes(
            p_cookie,
            RootKind::Workspace,
            b"# -*- coding: latin-1 -*-\nx = 1\n",
        );
        vfs.set_file_str(p_utf8, RootKind::Workspace, "package main // v2\n");
        let snap2 = vfs.snapshot();

        assert_eq!(snap1.text(id_utf8).as_deref(), Some("package main\n"));
        assert_eq!(snap2.text(id_utf8).as_deref(), Some("package main // v2\n"));
        assert!(snap2.allows_rewrite(id_utf8));
        assert!(!snap2.allows_rewrite(id_latin));
        assert!(!snap2.allows_rewrite(id_cookie));
        assert!(snap1.check_content_hash(id_utf8, b"package main\n").is_ok());
        assert!(snap1.check_content_hash(id_utf8, b"drifted!").is_err());
    }
}
