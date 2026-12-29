//! Workspace discovery, `lignin.toml` configuration and external dependency resolution in Rust.
//! Discovery runs without subprocesses by default.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lignin_base::{FileId, LanguageId, UnitId};
use serde::Deserialize;

use crate::vfs::{RootKind, VfsPath, VfsSnapshot};

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CanonicalUnitKey(pub Box<str>);

/// Explicit workspace settings from `lignin.toml`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LigninConfig {
    pub roots: Vec<String>,
    pub ignore: Vec<String>,
    pub plugins: Vec<PluginConfig>,
    #[serde(flatten)]
    pub languages: BTreeMap<String, toml::Value>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PluginConfig {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub digest: Option<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
    pub hook: Option<String>,
}

impl LigninConfig {
    pub fn from_toml(src: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(src)
    }

    /// Only the registered adapter decodes its own settings.
    pub fn settings<T: serde::de::DeserializeOwned + Default>(&self, name: &str) -> io::Result<T> {
        self.languages.get(name).map_or_else(
            || Ok(T::default()),
            |value| {
                value.clone().try_into().map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("lignin.toml [{name}]: {error}"),
                    )
                })
            },
        )
    }
}

pub trait StaticWorkspaceLanguage: lignin_ql::StaticQueryLanguage {
    const PROJECT: &'static dyn ProjectLanguage;
    const TYPING: Option<&'static dyn crate::typing::TypeLanguage> = None;
}

pub type ExportList = Arc<[Box<str>]>;

/// Static language rules. Runtime project state belongs to a single discovery pass.
pub trait ProjectLanguage: Send + Sync {
    fn manifests(&self) -> &'static [&'static str] {
        &[]
    }
    fn ignores(&self) -> &'static [&'static str] {
        &[]
    }
    fn additional_roots(&self, _root: &Path) -> Vec<PathBuf> {
        Vec::new()
    }
    fn classify(&self, _path: &VfsPath, _bytes: &[u8]) -> RootKind {
        RootKind::Workspace
    }
    fn encoding(&self, _bytes: &[u8]) -> crate::SourceEncoding {
        crate::SourceEncoding::Utf8
    }
    fn probe_toolchain(&self) -> Option<Toolchain> {
        None
    }
    fn prepare(&self, _ctx: &ProjectContext<'_>) -> io::Result<Box<dyn Project>> {
        Ok(Box::new(SingleFileProject))
    }
    fn stdlib(&self) -> &'static [EmbeddedModule] {
        &[]
    }

    fn import_name(
        &self,
        _origin: &CompilationUnit,
        name: &str,
        level: u8,
    ) -> Result<CanonicalUnitKey, UnresolvedReason> {
        if level == 0 {
            Ok(CanonicalUnitKey(name.into()))
        } else {
            Err(UnresolvedReason::InvalidRelativeImport)
        }
    }
    fn parent_modules(&self, _name: &str) -> Vec<String> {
        Vec::new()
    }
    fn child_module(&self, _module: &str, _item: &str) -> Option<String> {
        None
    }
    fn explicit_exports(&self, _source: &str) -> Option<ExportList> {
        None
    }
    fn is_exported(&self, _name: &str, _wildcard: bool, _exports: Option<&[Box<str>]>) -> bool {
        true
    }
}

pub struct Toolchain {
    pub description: String,
    pub paths: Vec<(String, PathBuf)>,
}

pub struct EmbeddedModule {
    pub name: String,
    pub path: String,
    pub source: &'static str,
}

pub struct ProjectContext<'a> {
    /// Absent for in-memory discovery. No filesystem or environment lookup in that mode.
    pub root: Option<&'a Path>,
    pub config: &'a LigninConfig,
    pub vfs: &'a VfsSnapshot,
    pub toolchain: &'a [(String, PathBuf)],
}

impl ProjectContext<'_> {
    pub fn tool_path(&self, name: &str) -> Option<PathBuf> {
        self.root?;
        self.toolchain
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, p)| p.clone())
            .or_else(|| {
                std::env::var_os(name)
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
    }
}

pub fn directory_entries(path: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    entries
}

/// A dependency on disk, its canonical module-relative path and its durability.
pub struct Dependency {
    pub path: PathBuf,
    pub alias: String,
    pub kind: RootKind,
}

pub trait Project {
    fn discover(&self, files: &ProjectFiles<'_>, units: &mut UnitBuilder<'_>);
    fn alias(&self, _path: &Path) -> Option<VfsPath> {
        None
    }
    fn dependencies(&self, _module: &str, _known: Option<&Module>) -> Vec<Dependency> {
        Vec::new()
    }
    fn include(&self, _bytes: &[u8]) -> bool {
        true
    }
    fn load_embedded(&self, _known: Option<&Module>) -> bool {
        true
    }
}

/// Only files assigned to this language are candidates. Manifests are shared.
pub struct ProjectFiles<'a> {
    pub vfs: &'a VfsSnapshot,
    language: LanguageId,
    owners: &'a BTreeMap<FileId, LanguageId>,
}

impl ProjectFiles<'_> {
    pub fn sources(&self) -> impl Iterator<Item = (FileId, &crate::VfsFileEntry)> {
        self.vfs.files().filter_map(|(&id, e)| {
            (self.owners.get(&id) == Some(&self.language)).then_some((id, e))
        })
    }
}

pub struct SingleFileProject;
impl ProjectLanguage for SingleFileProject {}
impl Project for SingleFileProject {
    fn discover(&self, files: &ProjectFiles<'_>, units: &mut UnitBuilder<'_>) {
        for (file, entry) in files.sources() {
            units.add(entry.path.as_str(), entry.root_kind, [file]);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompilationUnit {
    pub id: UnitId,
    pub language: LanguageId,
    pub canonical_name: CanonicalUnitKey,
    pub root_kind: RootKind,
    pub files: Arc<[FileId]>,
    /// Additional sources with access to private names, excluded from public exports.
    pub overlay_files: Arc<[FileId]>,
    pub unit_layout_hash: u64,
    pub relative_base: Option<Box<str>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRequest<'a> {
    pub origin_unit: UnitId,
    pub specifier: &'a str,
    pub relative_level: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnresolvedReason {
    NotFound,
    AccessDenied,
    InvalidRelativeImport,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Module {
    pub implementation: Option<UnitId>,
    /// An interface shadows the implementation. Smaller ranks take priority.
    pub interfaces: BTreeMap<u8, UnitId>,
}

impl Module {
    pub fn interface(&self) -> Option<UnitId> {
        self.interfaces.first_key_value().map(|(_, &id)| id)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceLayout {
    pub units: BTreeMap<UnitId, CompilationUnit>,
    pub modules: BTreeMap<LanguageId, BTreeMap<CanonicalUnitKey, Module>>,
    project_imports: BTreeMap<UnitId, BTreeMap<String, CanonicalUnitKey>>,
}

impl std::borrow::Borrow<str> for CanonicalUnitKey {
    fn borrow(&self) -> &str {
        &self.0
    }
}

pub struct UnitBuilder<'a> {
    language: LanguageId,
    layout: &'a mut WorkspaceLayout,
}

impl UnitBuilder<'_> {
    pub fn contains(&self, name: &str) -> bool {
        self.layout.module(self.language, name).is_some()
    }
    pub fn add(
        &mut self,
        name: impl Into<Box<str>>,
        kind: RootKind,
        files: impl Into<Arc<[FileId]>>,
    ) -> &mut CompilationUnit {
        self.insert(name.into(), kind, files.into(), None)
    }

    pub fn add_interface(
        &mut self,
        name: impl Into<Box<str>>,
        kind: RootKind,
        files: impl Into<Arc<[FileId]>>,
        rank: u8,
    ) -> &mut CompilationUnit {
        self.insert(name.into(), kind, files.into(), Some(rank))
    }

    fn insert(
        &mut self,
        name: Box<str>,
        root_kind: RootKind,
        files: Arc<[FileId]>,
        rank: Option<u8>,
    ) -> &mut CompilationUnit {
        let canonical_name = CanonicalUnitKey(name);
        let id = self
            .layout
            .units
            .last_key_value()
            .map_or(UnitId(0), |(id, _)| UnitId(id.0 + 1));
        let module = self
            .layout
            .modules
            .entry(self.language)
            .or_default()
            .entry(canonical_name.clone())
            .or_default();
        if let Some(rank) = rank {
            module.interfaces.insert(rank, id);
        } else {
            module.implementation = Some(id);
        }
        self.layout.units.entry(id).or_insert(CompilationUnit {
            id,
            language: self.language,
            canonical_name,
            root_kind,
            files,
            overlay_files: Arc::from([]),
            unit_layout_hash: 0,
            relative_base: None,
        })
    }
}

impl WorkspaceLayout {
    pub fn discover(
        &mut self,
        language: LanguageId,
        project: &dyn Project,
        vfs: &VfsSnapshot,
        owners: &BTreeMap<FileId, LanguageId>,
    ) {
        let files = ProjectFiles {
            vfs,
            language,
            owners,
        };
        project.discover(
            &files,
            &mut UnitBuilder {
                language,
                layout: self,
            },
        );
    }

    pub fn module(&self, language: LanguageId, name: &str) -> Option<&Module> {
        self.modules.get(&language)?.get(name)
    }

    pub fn resolve_import(
        &self,
        language: &dyn ProjectLanguage,
        req: &ImportRequest<'_>,
    ) -> ImportResolution {
        let Some(origin) = self.units.get(&req.origin_unit) else {
            return ImportResolution::Unresolved(UnresolvedReason::NotFound);
        };
        let specifier = if req.relative_level == 0 {
            self.project_imports
                .get(&req.origin_unit)
                .and_then(|mapping| mapping.get(req.specifier))
                .map_or(req.specifier, |name| name.0.as_ref())
        } else {
            req.specifier
        };
        let target = match language.import_name(origin, specifier, req.relative_level) {
            Ok(name) => name,
            Err(reason) => return ImportResolution::Unresolved(reason),
        };
        if let Some(module) = self.module(origin.language, &target.0) {
            if let Some(stub_unit) = module.interface() {
                return ImportResolution::StubShadowed {
                    stub_unit,
                    impl_unit: module.implementation,
                };
            }
            if let Some(id) = module.implementation {
                return ImportResolution::Unit(id);
            }
        }
        ImportResolution::ExternalOpaque {
            canonical_name: target,
        }
    }

    pub fn apply_project_mapping(
        &mut self,
        vfs: &VfsSnapshot,
        languages: &BTreeMap<FileId, LanguageId>,
        mut mapping: ProjectMapping,
    ) -> Result<(), String> {
        let mut files = BTreeSet::new();
        let mut groups = BTreeMap::<(LanguageId, CanonicalUnitKey), Vec<FileId>>::new();
        mapping.members.sort();
        for (path, name) in mapping.members {
            let file = vfs
                .file_id(&VfsPath::new(&path))
                .ok_or_else(|| format!("unknown project path {path}"))?;
            let &lang = languages
                .get(&file)
                .ok_or_else(|| format!("missing syntax for {path}"))?;
            if !files.insert(file)
                || name.trim().is_empty()
                || name.contains('\0')
                || vfs.entry(file).unwrap().root_kind != RootKind::Workspace
            {
                return Err(format!("invalid project assignment for {path}"));
            }
            groups
                .entry((lang, CanonicalUnitKey(name.into())))
                .or_default()
                .push(file);
        }
        let mut updated = self.clone();
        let mut empty = BTreeSet::new();
        for unit in updated.units.values_mut() {
            let mut changed = false;
            for members in [&mut unit.files, &mut unit.overlay_files] {
                if members.iter().any(|f| files.contains(f)) {
                    *members = members
                        .iter()
                        .copied()
                        .filter(|f| !files.contains(f))
                        .collect();
                    changed = true;
                }
            }
            if changed && unit.files.is_empty() && unit.overlay_files.is_empty() {
                empty.insert(unit.id);
            }
        }
        updated.units.retain(|id, _| !empty.contains(id));
        updated.project_imports.retain(|id, _| !empty.contains(id));
        for index in updated.modules.values_mut() {
            index.retain(|_, module| {
                module.implementation = module.implementation.filter(|id| !empty.contains(id));
                module.interfaces.retain(|_, id| !empty.contains(id));
                module.implementation.is_some() || !module.interfaces.is_empty()
            });
        }
        for ((language, name), members) in groups {
            if updated
                .module(language, &name.0)
                .is_some_and(|m| m.implementation.is_some())
            {
                return Err(format!("duplicate project unit {}", name.0));
            }
            UnitBuilder {
                language,
                layout: &mut updated,
            }
            .add(name.0, RootKind::Workspace, members);
        }
        mapping.imports.sort();
        for (origin, specifier, target) in mapping.imports {
            // The hook names an origin without specifying its language. Never
            // guess between implementations with the same canonical name.
            let mut ids = updated
                .modules
                .values()
                .filter_map(|index| index.get(origin.as_str())?.implementation);
            let id = ids
                .next()
                .ok_or_else(|| format!("unknown origin unit {origin}"))?;
            if ids.next().is_some() {
                return Err(format!("ambiguous origin unit {origin}"));
            }
            let name = CanonicalUnitKey(target.into());
            if specifier.is_empty()
                || name.0.is_empty()
                || updated
                    .project_imports
                    .entry(id)
                    .or_default()
                    .insert(specifier.clone(), name.clone())
                    .is_some()
            {
                return Err(format!("invalid import mapping for {specifier}"));
            }
            let unit = updated.units.get_mut(&id).unwrap();
            let mut h = blake3::Hasher::new();
            h.update(&unit.unit_layout_hash.to_le_bytes());
            h.update(&(specifier.len() as u64).to_le_bytes());
            h.update(specifier.as_bytes());
            h.update(name.0.as_bytes());
            unit.unit_layout_hash =
                u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap());
        }
        *self = updated;
        Ok(())
    }
}
/// Project hook paths refer only to files already present in the VFS.
#[derive(Clone, Debug, Default)]
pub struct ProjectMapping {
    pub members: Vec<(String, String)>,
    pub imports: Vec<(String, String, String)>,
}

pub trait ProjectDiscovererHook: Send + Sync {
    fn discover_project(
        &self,
        root: &str,
        config: &str,
        vfs: &VfsSnapshot,
    ) -> Result<ProjectMapping, String>;
}
