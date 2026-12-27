//! 虚拟文件系统（VFS）、MVCC 不可变快照、软链接去重、.gitignore 与 UTF-8 / LossyTranscoded 编码守卫（规格 08 §1）

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lignin_base::{Digest32, FileId};
use lignin_ql::RematerializeError;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VfsPath(pub Box<str>);

impl VfsPath {
    /// 归一化为 POSIX 风格规范路径
    pub fn new(raw: impl AsRef<str>) -> Self {
        let s = raw.as_ref().replace('\\', "/");
        Self(s.into_boxed_str())
    }

    /// 对原生路径执行软链接规范化去重并转为 POSIX 风格
    pub fn from_os_path(path: &Path) -> Self {
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let s = canon.to_string_lossy().replace('\\', "/");
        // 去除 Windows 扩展长度前缀 `//?/`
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

#[derive(Clone, Debug)]
pub struct VfsFileEntry {
    pub file_id: FileId,
    pub path: VfsPath,
    pub os_path: Option<PathBuf>,
    pub root_kind: RootKind,
    pub encoding: EncodingStatus,
    pub content_hash: Digest32,
    pub text: Option<Arc<str>>,
}

/// 检测 Python PEP 263 编码声明（如 `# -*- coding: latin-1 -*-` 或 `# coding=cp1252`）
fn detect_non_utf8_coding_cookie(bytes: &[u8]) -> Option<String> {
    let mut lines = bytes.split(|&b| b == b'\n').take(2);
    for line in &mut lines {
        let s = String::from_utf8_lossy(line);
        let lower = s.to_ascii_lowercase();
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
                if !enc.is_empty() && !matches!(enc.as_str(), "utf-8" | "utf8" | "utf_8" | "ascii") {
                    return Some(enc);
                }
            }
        }
    }
    None
}

fn decode_bytes(bytes: &[u8]) -> (Arc<str>, EncodingStatus) {
    if detect_non_utf8_coding_cookie(bytes).is_some() {
        // 显式按 Latin-1 单字节映射并标记为 LossyTranscoded（只读降级，禁止写回）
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
    pub fn entry(&self, file_id: FileId) -> Option<&VfsFileEntry> {
        self.entries.get(&file_id)
    }

    pub fn file_id(&self, path: &VfsPath) -> Option<FileId> {
        self.by_path.get(path).copied()
    }

    pub fn text(&self, file_id: FileId) -> Option<Arc<str>> {
        self.entries.get(&file_id)?.text.clone()
    }

    /// 获取文件文本：Hot/MVCC 钉住态直接 O(1) 返回；已驱逐态回盘校验 ContentHash，失配返回 `ExternalDrift`
    pub fn load_or_verify_text(&self, file_id: FileId) -> Result<Arc<str>, RematerializeError> {
        let Some(entry) = self.entries.get(&file_id) else {
            return Err(RematerializeError::IoError(
                format!("unknown file id {file_id:?}").into(),
            ));
        };
        if let Some(ref t) = entry.text {
            return Ok(t.clone());
        }
        let Some(ref os_path) = entry.os_path else {
            return Err(RematerializeError::IoError(
                format!("file {file_id:?} evicted with no backing os_path").into(),
            ));
        };
        let bytes = std::fs::read(os_path)
            .map_err(|e| RematerializeError::IoError(e.to_string().into()))?;
        let actual = Digest32(*blake3::hash(&bytes).as_bytes());
        if actual != entry.content_hash {
            return Err(RematerializeError::ExternalDrift { file: file_id });
        }
        let (decoded, _) = decode_bytes(&bytes);
        Ok(decoded)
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
    for d in [".git", "target", ".lignin-cache", "node_modules", "__pycache__"] {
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
    pub fn new() -> Self {
        Self::default()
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
        let (text, encoding) = decode_bytes(bytes);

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
                os_path,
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

    pub fn set_disk_file(&mut self, os_path: &Path, root_kind: RootKind) -> std::io::Result<FileId> {
        let canon = std::fs::canonicalize(os_path)?;
        let bytes = std::fs::read(&canon)?;
        let vpath = VfsPath::from_os_path(&canon);
        Ok(self.set_file_bytes_with_os_path(vpath, Some(canon), root_kind, &bytes))
    }

    /// 惰性冷态注册磁盘文件：仅计算 BLAKE3 摘要并保留 `text: None`，按需回盘校验物化（规格 06 §3.1）
    pub fn register_cold_file(
        &mut self,
        os_path: &Path,
        root_kind: RootKind,
    ) -> std::io::Result<FileId> {
        let canon = std::fs::canonicalize(os_path)?;
        let bytes = std::fs::read(&canon)?;
        let hash = Digest32(*blake3::hash(&bytes).as_bytes());
        let (_, encoding) = decode_bytes(&bytes);
        let vpath = VfsPath::from_os_path(&canon);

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
                file_id,
                path: vpath,
                os_path: Some(canon),
                root_kind,
                encoding,
                content_hash: hash,
                text: None,
            },
        );
        self.revision = VfsRevision(self.revision.0 + 1);
        Ok(file_id)
    }

    /// 扫描目录并加载文件（软链接去重 + 嵌套 `.gitignore`（含 `!` 取反与 `**`）+ 额外忽略规则）
    pub fn load_directory(
        &mut self,
        root: &Path,
        root_kind: RootKind,
        extra_ignores: &[String],
    ) -> std::io::Result<Vec<FileId>> {
        let canon_root = std::fs::canonicalize(root)?;
        let mut rules = default_ignore_rules(&canon_root, extra_ignores);

        let mut seen_canon: BTreeSet<PathBuf> = BTreeSet::new();
        let mut stack: Vec<(PathBuf, String)> = vec![(canon_root.clone(), String::new())];
        let mut loaded = Vec::new();

        while let Some((dir, rel_dir)) = stack.pop() {
            if !rel_dir.is_empty() {
                parse_gitignore_rules(&dir, &rel_dir, &mut rules);
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
            entries.sort_by_key(|e| e.path());
            for entry in entries {
                let raw_path = entry.path();
                let Ok(canon) = std::fs::canonicalize(&raw_path) else {
                    continue;
                };
                if !seen_canon.insert(canon.clone()) {
                    continue;
                }
                let rel = raw_path
                    .strip_prefix(&canon_root)
                    .unwrap_or(&raw_path)
                    .to_string_lossy()
                    .replace('\\', "/");
                if is_ignored_rules(&rel, &rules) {
                    continue;
                }
                if canon.is_dir() {
                    stack.push((canon, rel));
                } else if canon.is_file()
                    && let Ok(bytes) = std::fs::read(&canon)
                {
                    let vpath = VfsPath::from_os_path(&canon);
                    loaded.push(self.set_file_bytes_with_os_path(
                        vpath,
                        Some(canon),
                        root_kind,
                        &bytes,
                    ));
                }
            }
        }
        Ok(loaded)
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
