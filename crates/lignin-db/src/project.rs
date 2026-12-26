//! Workspace 项目发现与外部依赖解析协议（纯 Rust，零默认子进程，规格 08 §2–3）

use std::collections::BTreeMap;
use std::sync::Arc;

use lignin_base::{FileId, LanguageId, SymbolId, UnitId};

use crate::vfs::{RootKind, VfsPath, VfsSnapshot};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CanonicalUnitKey(pub Box<str>);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TargetProfile {
    pub goos: Box<str>,
    pub goarch: Box<str>,
    pub cgo: bool,
    pub tags: Vec<Box<str>>,
}

impl Default for TargetProfile {
    fn default() -> Self {
        Self {
            goos: std::env::consts::OS.into(),
            goarch: std::env::consts::ARCH.into(),
            cgo: true,
            tags: Vec::new(),
        }
    }
}

impl TargetProfile {
    pub fn layout_hash(&self) -> u64 {
        let mut h = blake3::Hasher::new();
        h.update(b"lignin.target_profile.v1\0");
        h.update(self.goos.as_bytes());
        h.update(b"\0");
        h.update(self.goarch.as_bytes());
        h.update(&[self.cgo as u8]);
        for t in &self.tags {
            h.update(b"\0");
            h.update(t.as_bytes());
        }
        u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompilationUnit {
    pub id: UnitId,
    pub language: LanguageId,
    pub root_kind: RootKind,
    pub canonical_name: CanonicalUnitKey,
    pub files: Arc<[FileId]>,
    pub visibility_boundary: Option<VfsPath>,
    pub unit_layout_hash: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImportKind {
    Value,
    Type,
    Module,
    Grammar,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRequest {
    pub origin_file: FileId,
    pub origin_unit: UnitId,
    pub specifier: String,
    pub specifier_sym: SymbolId,
    pub relative_level: u8,
    pub kind: ImportKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnresolvedReason {
    NotFound,
    InternalPackageDenied,
    RelativeImportBeyondTopLevel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportResolution {
    Unit(UnitId),
    StubShadowed {
        stub_unit: UnitId,
        impl_unit: Option<UnitId>,
    },
    ExternalOpaque {
        canonical_name: CanonicalUnitKey,
    },
    Unresolved(UnresolvedReason),
}

#[derive(Clone, Debug, Default)]
pub struct WorkspaceLayout {
    pub units: BTreeMap<UnitId, CompilationUnit>,
    pub by_name: BTreeMap<CanonicalUnitKey, UnitId>,
    pub stub_by_name: BTreeMap<CanonicalUnitKey, UnitId>,
    pub target_profile: TargetProfile,
}

impl WorkspaceLayout {
    pub fn resolve_import(&self, req: &ImportRequest) -> ImportResolution {
        // Go `internal/` 可见性守卫（规格 08 §3.1）
        if let Some(internal_pos) = req.specifier.find("/internal/") {
            let allowed_prefix = &req.specifier[..internal_pos];
            if let Some(origin_unit) = self.units.get(&req.origin_unit)
                && !origin_unit.canonical_name.0.starts_with(allowed_prefix)
            {
                return ImportResolution::Unresolved(UnresolvedReason::InternalPackageDenied);
            }
        }

        // Python 相对导入层级越界守卫（规格 08 §3.2）
        let target_name = if req.relative_level > 0 {
            let Some(origin_unit) = self.units.get(&req.origin_unit) else {
                return ImportResolution::Unresolved(UnresolvedReason::NotFound);
            };
            let parts: Vec<&str> = origin_unit.canonical_name.0.split('.').collect();
            if (req.relative_level as usize) > parts.len() {
                return ImportResolution::Unresolved(
                    UnresolvedReason::RelativeImportBeyondTopLevel,
                );
            }
            let keep = parts.len() - req.relative_level as usize;
            let mut prefix = parts[..keep].join(".");
            if !req.specifier.is_empty() {
                if !prefix.is_empty() {
                    prefix.push('.');
                }
                prefix.push_str(&req.specifier);
            }
            CanonicalUnitKey(prefix.into_boxed_str())
        } else {
            CanonicalUnitKey(req.specifier.clone().into_boxed_str())
        };

        // PEP 561 `.pyi` 类型桩优先覆盖
        if let Some(&stub_unit) = self.stub_by_name.get(&target_name) {
            let impl_unit = self.by_name.get(&target_name).copied();
            return ImportResolution::StubShadowed {
                stub_unit,
                impl_unit,
            };
        }

        if let Some(&uid) = self.by_name.get(&target_name) {
            ImportResolution::Unit(uid)
        } else {
            ImportResolution::ExternalOpaque {
                canonical_name: target_name,
            }
        }
    }
}

pub trait ProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, profile: &TargetProfile) -> WorkspaceLayout;
}

pub struct GoProjectDiscoverer;
impl ProjectDiscoverer for GoProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, profile: &TargetProfile) -> WorkspaceLayout {
        let mut layout = WorkspaceLayout {
            target_profile: profile.clone(),
            ..Default::default()
        };
        let mut by_pkg_dir: BTreeMap<String, Vec<FileId>> = BTreeMap::new();
        for (&fid, entry) in vfs.files() {
            if !entry.path.as_str().ends_with(".go") {
                continue;
            }
            let dir = entry
                .path
                .as_str()
                .rsplit_once('/')
                .map(|(d, _)| d)
                .unwrap_or("")
                .to_string();
            by_pkg_dir.entry(dir).or_default().push(fid);
        }
        let mut next_uid = 0u32;
        for (dir, mut files) in by_pkg_dir {
            files.sort();
            let uid = UnitId(next_uid);
            next_uid += 1;
            let key = CanonicalUnitKey(dir.into_boxed_str());
            layout.by_name.insert(key.clone(), uid);
            layout.units.insert(
                uid,
                CompilationUnit {
                    id: uid,
                    language: LanguageId(2),
                    root_kind: RootKind::Workspace,
                    canonical_name: key,
                    files: files.into(),
                    visibility_boundary: None,
                    unit_layout_hash: profile.layout_hash(),
                },
            );
        }
        layout
    }
}

pub struct PythonProjectDiscoverer;
impl ProjectDiscoverer for PythonProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, profile: &TargetProfile) -> WorkspaceLayout {
        let mut layout = WorkspaceLayout {
            target_profile: profile.clone(),
            ..Default::default()
        };
        let mut next_uid = 0u32;
        for (&fid, entry) in vfs.files() {
            let p = entry.path.as_str();
            let is_pyi = p.ends_with(".pyi");
            let is_py = p.ends_with(".py");
            if !is_py && !is_pyi {
                continue;
            }
            let stem = p
                .trim_end_matches(".pyi")
                .trim_end_matches(".py")
                .replace('/', ".");
            let mod_name = stem.trim_end_matches(".__init__");
            let key = CanonicalUnitKey(mod_name.into());
            let uid = UnitId(next_uid);
            next_uid += 1;
            if is_pyi {
                layout.stub_by_name.insert(key.clone(), uid);
            } else {
                layout.by_name.insert(key.clone(), uid);
            }
            layout.units.insert(
                uid,
                CompilationUnit {
                    id: uid,
                    language: LanguageId(1),
                    root_kind: entry.root_kind,
                    canonical_name: key,
                    files: Arc::from([fid]),
                    visibility_boundary: None,
                    unit_layout_hash: profile.layout_hash(),
                },
            );
        }
        layout
    }
}

pub struct LigProjectDiscoverer;
impl ProjectDiscoverer for LigProjectDiscoverer {
    fn discover(&self, vfs: &VfsSnapshot, profile: &TargetProfile) -> WorkspaceLayout {
        let mut layout = WorkspaceLayout {
            target_profile: profile.clone(),
            ..Default::default()
        };
        let mut next_uid = 0u32;
        for (&fid, entry) in vfs.files() {
            if !entry.path.as_str().ends_with(".lig") {
                continue;
            }
            let uid = UnitId(next_uid);
            next_uid += 1;
            let key = CanonicalUnitKey(entry.path.0.clone());
            layout.by_name.insert(key.clone(), uid);
            layout.units.insert(
                uid,
                CompilationUnit {
                    id: uid,
                    language: LanguageId(0),
                    root_kind: entry.root_kind,
                    canonical_name: key,
                    files: Arc::from([fid]),
                    visibility_boundary: None,
                    unit_layout_hash: 0,
                },
            );
        }
        layout
    }
}

/// 纯 Rust `//go:build` 标签求值（支持 `&&`、`||`、`!`）
pub fn eval_go_build_constraint(expr: &str, profile: &TargetProfile) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return true;
    }
    if let Some((lhs, rhs)) = trimmed.split_once("||") {
        return eval_go_build_constraint(lhs, profile) || eval_go_build_constraint(rhs, profile);
    }
    if let Some((lhs, rhs)) = trimmed.split_once("&&") {
        return eval_go_build_constraint(lhs, profile) && eval_go_build_constraint(rhs, profile);
    }
    if let Some(inner) = trimmed.strip_prefix('!') {
        return !eval_go_build_constraint(inner, profile);
    }
    let tag = trimmed.trim_matches(['(', ')', ' ']);
    tag == profile.goos.as_ref()
        || tag == profile.goarch.as_ref()
        || (tag == "cgo" && profile.cgo)
        || profile.tags.iter().any(|t| t.as_ref() == tag)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::Vfs;

    #[test]
    fn go_internal_guard_and_build_constraints() {
        let mut vfs = Vfs::new();
        let f_app = vfs.set_file_str(VfsPath::new("acme/app/main.go"), RootKind::Workspace, "package app");
        vfs.set_file_str(VfsPath::new("acme/other/internal/secret/s.go"), RootKind::Workspace, "package secret");
        let snap = vfs.snapshot();
        let profile = TargetProfile {
            goos: "linux".into(),
            goarch: "amd64".into(),
            cgo: true,
            tags: vec!["integration".into()],
        };
        let layout = GoProjectDiscoverer.discover(&snap, &profile);
        let app_uid = layout.by_name[&CanonicalUnitKey("acme/app".into())];
        let res = layout.resolve_import(&ImportRequest {
            origin_file: f_app,
            origin_unit: app_uid,
            specifier: "acme/other/internal/secret".into(),
            specifier_sym: SymbolId(0),
            relative_level: 0,
            kind: ImportKind::Module,
        });
        assert_eq!(res, ImportResolution::Unresolved(UnresolvedReason::InternalPackageDenied));
        assert!(eval_go_build_constraint("linux && !arm64", &profile));
        assert!(!eval_go_build_constraint("windows || darwin", &profile));
    }

    #[test]
    fn python_pep561_stub_shadowing_and_relative_bounds() {
        let mut vfs = Vfs::new();
        let f_py = vfs.set_file_str(VfsPath::new("pkg/mod_a.py"), RootKind::Workspace, "");
        vfs.set_file_str(VfsPath::new("pkg/mod_a.pyi"), RootKind::Workspace, "");
        let snap = vfs.snapshot();
        let layout = PythonProjectDiscoverer.discover(&snap, &TargetProfile::default());
        let impl_uid = layout.by_name[&CanonicalUnitKey("pkg.mod_a".into())];
        let stub_uid = layout.stub_by_name[&CanonicalUnitKey("pkg.mod_a".into())];

        let res = layout.resolve_import(&ImportRequest {
            origin_file: f_py,
            origin_unit: impl_uid,
            specifier: "pkg.mod_a".into(),
            specifier_sym: SymbolId(0),
            relative_level: 0,
            kind: ImportKind::Module,
        });
        assert_eq!(
            res,
            ImportResolution::StubShadowed {
                stub_unit: stub_uid,
                impl_unit: Some(impl_uid),
            }
        );

        let bad_rel = layout.resolve_import(&ImportRequest {
            origin_file: f_py,
            origin_unit: impl_uid,
            specifier: "x".into(),
            specifier_sym: SymbolId(1),
            relative_level: 5,
            kind: ImportKind::Module,
        });
        assert_eq!(
            bad_rel,
            ImportResolution::Unresolved(UnresolvedReason::RelativeImportBeyondTopLevel)
        );
    }
}
