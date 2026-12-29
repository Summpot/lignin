//! The workspace owns file identity, snapshots and cache transactions. Registered
//! projects supply compilation units, dependency candidates and search order.
use super::*;
use crate::{LigninConfig, Project, ProjectContext, WorkspaceLayout};
use std::path::{Path, PathBuf};
use std::{fs, io};

#[derive(Default)]
pub(super) struct ProjectState {
    pub aliases: BTreeMap<FileId, VfsPath>,
    builtins: BTreeMap<(LanguageId, String), FileId>,
    pub root: Option<PathBuf>,
    pub virtual_revision: Option<u64>,
    toolchain: Vec<(String, PathBuf)>,
}

impl Workspace {
    pub fn project_languages(
        &self,
    ) -> impl Iterator<Item = &'static dyn crate::ProjectLanguage> + '_ {
        self.languages.values().map(|bundle| bundle.project)
    }

    pub fn manifests(&self) -> BTreeSet<&'static str> {
        self.project_languages()
            .flat_map(|lang| lang.manifests().iter().copied())
            .chain(["lignin.toml"])
            .collect()
    }

    pub(super) fn is_manifest(&self, path: &VfsPath) -> bool {
        let path = path.as_str();
        let matches =
            |name: &str| path == name || path.strip_suffix(name).is_some_and(|p| p.ends_with('/'));
        matches("lignin.toml")
            || self
                .project_languages()
                .any(|lang| lang.manifests().iter().any(|name| matches(name)))
    }

    pub(super) fn store_source(
        &mut self,
        path: VfsPath,
        os_path: Option<PathBuf>,
        mut kind: RootKind,
        lang: Option<LanguageId>,
        bytes: &[u8],
    ) -> FileId {
        let mut encoding = crate::SourceEncoding::Utf8;
        if let Some(bundle) = lang.and_then(|id| self.languages.get(&id)) {
            if kind == RootKind::Workspace {
                kind = bundle.project.classify(&path, bytes);
            }
            encoding = bundle.project.encoding(bytes);
        }
        self.vfs
            .set_file_bytes_with_os_path(path, os_path, kind, bytes, encoding)
    }

    pub(super) fn refresh_transaction_layout(&mut self, manifest_changed: bool) {
        let root = self.project.root.clone().unwrap_or_default();
        if manifest_changed {
            let view = self.vfs.snapshot();
            for (&file, entry) in view.files() {
                if entry.interface_only && entry.os_path.is_some() {
                    self.forget(file);
                }
            }
        }
        let layout = if self.project.root.is_some() {
            self.discover_layout(&root)
        } else {
            self.project_layout(&root, false).map(|(_, layout)| layout)
        };
        if let Ok(layout) = layout {
            self.install_layout(layout);
        }
    }

    pub fn set_toolchain_paths(&mut self, paths: Vec<(String, PathBuf)>) {
        self.project.toolchain = paths;
    }

    fn mount_stdlib(&mut self) {
        for (lang, bundle) in self.languages.iter() {
            let provider = self.languages.key(lang).digest();
            for module in bundle.project.stdlib() {
                let key = (lang, module.name.clone());
                if self.project.builtins.contains_key(&key) {
                    continue;
                }
                let path = VfsPath::new(format!("@stdlib/{provider:x}/{}", module.path));
                let file = self.vfs.set_file_str(path, RootKind::Stdlib, module.source);
                self.project
                    .aliases
                    .insert(file, VfsPath::new(&module.path));
                self.project.builtins.insert(key, file);
            }
        }
    }

    fn load_interface(
        &mut self,
        file: FileId,
        lang: LanguageId,
        headers: &mut Vec<(L1CoreKey, L1FileHeader)>,
    ) {
        let Some(bundle) = self.languages.get(&lang).cloned() else {
            return;
        };
        self.vfs.mark_interface(file);
        let entry = self.vfs.entry(file).unwrap();
        let key = L1CoreKey {
            language_digest: self.languages.key(lang).digest(),
            lignin_version: CACHE_VERSION | 0x8000_0000,
            grammar_digest: bundle.syntax.digest(),
            syntax_target_hash: 0,
            file_content_hash: entry.content_hash,
        };
        let prepared = if let Some(cache) = &self.disk_cache
            && let Ok(Some(header)) = cache.get_l1_header(key)
        {
            PreparedSource::Cached(key, header)
        } else {
            PreparedSource::Parsed(
                self.disk_cache.is_some().then_some(key),
                bundle
                    .syntax
                    .parse_interface(entry.analysis_text().unwrap()),
            )
        };
        self.commit_source(file, lang, prepared, headers);
    }

    fn requests(
        &self,
        layout: &WorkspaceLayout,
        seen: &mut BTreeSet<(LanguageId, String)>,
    ) -> BTreeSet<(LanguageId, String)> {
        let mut todo = BTreeSet::new();
        for unit in layout.units.values() {
            for &file in unit.files.iter().chain(unit.overlay_files.iter()) {
                let Some(sk) = self.file_skeleton_inputs.get(&file) else {
                    continue;
                };
                let policy = self.languages[&unit.language].project;
                let mut add = |name: &str, level: u8| {
                    let Ok(target) = policy.import_name(unit, name, level) else {
                        return;
                    };
                    let names = policy
                        .parent_modules(&target.0)
                        .into_iter()
                        .chain([target.0.into_string()]);
                    for name in names {
                        if !name.is_empty() && seen.insert((unit.language, name.clone())) {
                            todo.insert((unit.language, name));
                        }
                    }
                };
                for spec in sk.raw_imports(&self.db).iter() {
                    add(&spec.specifier, spec.relative_level);
                }
                for row in sk.signatures(&self.db).iter() {
                    if let Some(import) = &row.import {
                        add(&import.module, import.relative_level);
                        if let Some(child) = import
                            .item
                            .as_deref()
                            .and_then(|item| policy.child_module(&import.module, item))
                        {
                            add(&child, import.relative_level);
                        }
                    }
                }
                if !unit.root_kind.is_external() {
                    for meta in sk.boundary_metas(&self.db).iter() {
                        if let Some(input) =
                            self.boundary_block_inputs.get(&(file, meta.boundary_id))
                        {
                            for item in input.local_imports(&self.db).iter() {
                                add(&item.specifier, item.relative_level);
                            }
                        }
                    }
                }
            }
        }
        todo
    }

    pub(super) fn project_layout(
        &mut self,
        root: &Path,
        native: bool,
    ) -> io::Result<(VfsSnapshot, WorkspaceLayout)> {
        let original = self.vfs.snapshot().relative_to(root);
        let config = original
            .file_id(&VfsPath::new("lignin.toml"))
            .and_then(|id| original.text(id))
            .map(|text| LigninConfig::from_toml(&text))
            .transpose()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .unwrap_or_default();
        let context = ProjectContext {
            root: native.then_some(root),
            config: &config,
            vfs: &original,
            toolchain: &self.project.toolchain,
        };
        let projects = self
            .languages
            .iter()
            .map(|(lang, bundle)| Ok((lang, bundle.project.prepare(&context)?)))
            .collect::<io::Result<BTreeMap<_, Box<dyn Project>>>>()?;
        if native {
            self.project.root = Some(root.to_path_buf());
        }
        self.mount_stdlib();
        let mut seen = BTreeSet::new();
        let mut headers = Vec::new();
        let mut known = BTreeSet::new();
        let mut owners = self.file_langs.clone();
        for ((lang, _), &file) in &self.project.builtins {
            owners.insert(file, *lang);
        }
        let mut files = self
            .vfs
            .snapshot()
            .files()
            .map(|(&id, e)| (e.path.clone(), id))
            .collect::<BTreeMap<_, _>>();
        for (&file, entry) in original.files() {
            let Some(&lang) = self.file_langs.get(&file) else {
                continue;
            };
            if entry.root_kind == RootKind::Stdlib && entry.os_path.is_none() {
                continue;
            }
            if native
                && !entry.root_kind.is_external()
                && let Some(path) = entry.os_path.as_deref()
            {
                if let Some(name) = projects[&lang].alias(path) {
                    self.project.aliases.insert(file, name);
                } else {
                    self.project.aliases.remove(&file);
                }
            }
            let name = self.project.aliases.get(&file).unwrap_or(&entry.path);
            known.insert((lang, name.clone()));
        }
        loop {
            let view = self
                .vfs
                .snapshot()
                .module_paths(root, &self.project.aliases);
            let mut layout = WorkspaceLayout::default();
            for (&lang, project) in &projects {
                layout.discover(lang, project.as_ref(), &view, &owners);
            }
            let wanted = self.requests(&layout, &mut seen);
            let mut added = false;
            for (lang, module) in wanted {
                let project = &projects[&lang];
                let existing = layout.module(lang, &module);
                let found = if native {
                    project.dependencies(&module, existing)
                } else {
                    Vec::new()
                };
                for dependency in found {
                    let alias = VfsPath::new(dependency.alias);
                    if known.contains(&(lang, alias.clone())) {
                        continue;
                    }
                    let Ok(path) = fs::canonicalize(dependency.path) else {
                        continue;
                    };
                    let canonical = VfsPath::from_os_path(&path);
                    if files
                        .get(&canonical)
                        .is_some_and(|id| owners.contains_key(id))
                    {
                        continue;
                    }
                    let Ok(bytes) = fs::read(&path) else { continue };
                    if !project.include(&bytes) {
                        continue;
                    }
                    let kind = dependency.kind;
                    let fid =
                        self.store_source(canonical.clone(), Some(path), kind, Some(lang), &bytes);
                    self.project.aliases.insert(fid, alias.clone());
                    known.insert((lang, alias));
                    files.insert(canonical, fid);
                    owners.insert(fid, lang);
                    if kind == RootKind::Workspace {
                        self.ingest(fid, lang, None, &mut headers);
                    } else {
                        self.load_interface(fid, lang, &mut headers);
                    }
                    added = true;
                }
                if let Some(&file) = self.project.builtins.get(&(lang, module))
                    && !self.file_langs.contains_key(&file)
                    && project.load_embedded(existing)
                {
                    self.load_interface(file, lang, &mut headers);
                    added = true;
                }
            }
            if !added {
                if let Some(cache) = &self.disk_cache
                    && !headers.is_empty()
                {
                    let _ = cache.put_l1_headers_batch(&headers);
                }
                return Ok((view, layout));
            }
        }
    }

    /// Build a project only from registered in-memory files and virtual roots.
    pub fn discover_virtual_project(&mut self) {
        if self.project.root.is_some() || self.project.virtual_revision == Some(self.revision) {
            return;
        }
        if let Ok((_, layout)) = self.project_layout(Path::new(""), false) {
            self.set_workspace_layout(layout);
            self.project.virtual_revision = Some(self.revision);
        }
    }
}
