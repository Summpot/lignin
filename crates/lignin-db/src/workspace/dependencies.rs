//! Workspace roots and dependency interface discovery. Sources keep canonical
//! VFS identities. Module-relative names are used only during layout discovery.
use super::*;
use crate::{
    ImportKind, ImportRequest, ImportResolution, LigninConfig, TargetProfile, WorkspaceLayout,
};
use std::path::{Path, PathBuf};
use std::{env, fs, io};

#[derive(Default)]
pub(super) struct ProjectState {
    typeshed: &'static [(&'static str, &'static str)],
    pub aliases: BTreeMap<FileId, VfsPath>,
    builtins: BTreeMap<String, FileId>,
    pub root: Option<PathBuf>,
    pub virtual_revision: Option<u64>,
    toolchain: Vec<(String, PathBuf)>,
}

pub(super) fn is_manifest(path: &VfsPath) -> bool {
    matches!(
        path.as_str().rsplit('/').next(),
        Some(
            "go.mod"
                | "go.work"
                | "lignin.toml"
                | "lignin-grammar.toml"
                | "pyproject.toml"
                | "setup.cfg"
                | "modules.txt"
        )
    )
}

#[derive(Default)]
struct Search {
    python: Vec<(PathBuf, RootKind)>,
    editable: BTreeMap<String, PathBuf>,
    vendor: BTreeMap<String, PathBuf>,
    modules: BTreeMap<String, (PathBuf, RootKind)>,
    goroot: Option<PathBuf>,
    py_hash: u64,
}

fn path_join(root: &Path, rel: &str) -> PathBuf {
    root.join(rel.trim().trim_matches(['"', '\'']))
}
fn module_path(name: &str) -> String {
    name.chars()
        .flat_map(|c| {
            if c.is_ascii_uppercase() {
                vec!['!', c.to_ascii_lowercase()]
            } else {
                vec![c]
            }
        })
        .collect()
}
fn directory_entries(path: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    entries
}
fn add_path(list: &mut Vec<(PathBuf, RootKind)>, dir: PathBuf, kind: RootKind) {
    if dir.is_dir() {
        let path = fs::canonicalize(&dir).unwrap_or(dir);
        if !list.iter().any(|(p, _)| p == &path) {
            list.push((path, kind));
        }
    }
}
fn python_project_roots(text: &str, setup: bool) -> Vec<String> {
    let mut roots = Vec::new();
    if setup {
        let mut section = "";
        let mut package_dir = false;
        for line in text
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
        {
            if line.starts_with('[') {
                section = line;
                package_dir = false;
                continue;
            }
            if !section.starts_with("[options") {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                if !key.is_empty() {
                    package_dir = key == "package_dir";
                }
                if key == "where" || package_dir {
                    let value = value.rsplit('=').next().unwrap_or("").trim();
                    if !value.is_empty() {
                        roots.push(value.to_string());
                    }
                }
            }
        }
        return roots;
    }
    if let Ok(doc) = toml::from_str::<toml::Value>(text) {
        for path in [
            "tool.setuptools.packages.find.where",
            "tool.setuptools.package-dir",
            "tool.poetry.packages",
            "tool.uv.build-backend.module-root",
            "tool.hatch.build.targets.wheel.packages",
        ] {
            let Some(value) = path.split('.').try_fold(&doc, |v, k| v.get(k)) else {
                continue;
            };
            let values = if let Some(values) = value.as_array() {
                values.as_slice()
            } else {
                std::slice::from_ref(value)
            };
            for value in values {
                if let Some(name) = value
                    .as_str()
                    .or_else(|| value.get("").or_else(|| value.get("from"))?.as_str())
                {
                    let name = if path.contains("hatch") {
                        name.rsplit_once('/').map_or(".", |(s, _)| s)
                    } else {
                        name
                    };
                    roots.push(name.to_string());
                }
            }
        }
    }
    roots
}

// PEP 660 setuptools finders contain a literal MAPPING dictionary. Never
// import a finder or execute a .pth directive.
fn editable_mapping(text: &str) -> Vec<(String, PathBuf)> {
    let Some(line) = text.lines().find(|l| l.trim_start().starts_with("MAPPING")) else {
        return vec![];
    };
    let Some((_, dict)) = line.split_once('{') else {
        return vec![];
    };
    dict.trim_end_matches('}')
        .split(',')
        .filter_map(|pair| {
            let (key, path) = pair.split_once(':')?;
            let key = key.trim().trim_matches(['\'', '"']);
            let path = path.trim().trim_matches(['\'', '"']).replace("\\\\", "\\");
            (key.chars().all(|c| c == '_' || c.is_alphanumeric()) && !path.is_empty())
                .then(|| (key.to_owned(), PathBuf::from(path)))
        })
        .collect()
}

impl Search {
    fn new(root: &Path, vfs: &VfsSnapshot, config: &LigninConfig, state: &ProjectState) -> Self {
        let mut search = Self::default();
        let tool = |key: &str| {
            state
                .toolchain
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, p)| p.clone())
                .or_else(|| {
                    env::var_os(key)
                        .filter(|s| !s.is_empty())
                        .map(PathBuf::from)
                })
        };
        let cache = tool("GOMODCACHE").or_else(|| {
            let base = env::var_os("GOPATH")
                .and_then(|v| env::split_paths(&v).next())
                .or_else(|| {
                    tool("USERPROFILE")
                        .or_else(|| tool("HOME"))
                        .map(|h| h.join("go"))
                })?;
            Some(base.join("pkg/mod"))
        });
        search.goroot = tool("GOROOT").map(|p| p.join("src"));
        let mut work_modules = BTreeMap::new();
        let mut replacements = BTreeMap::new();
        for (_, e) in vfs.files() {
            let name = e.path.as_str();
            let Some(src) = e.text.as_deref() else {
                continue;
            };
            let dir = e
                .os_path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_owned)
                .unwrap_or_else(|| root.join(name).parent().unwrap_or(root).to_path_buf());
            if name.ends_with("go.mod") || name.ends_with("go.work") {
                let info = crate::parse_go_mod(src);
                if let Some(module) = info.module_path {
                    work_modules.insert(module, (dir.clone(), RootKind::Workspace));
                }
                if let Some(cache) = &cache {
                    for (module, ver) in info.requires {
                        let path =
                            cache.join(format!("{}@{}", module_path(&module), module_path(&ver)));
                        search.modules.insert(module, (path, RootKind::Library));
                    }
                }
                for (module, to) in info.replaces {
                    let dest = match to.split_whitespace().collect::<Vec<_>>().as_slice() {
                        [rel] => Some(path_join(&dir, rel)),
                        [package, version] => cache.as_ref().map(|p| {
                            p.join(format!("{}@{}", module_path(package), module_path(version)))
                        }),
                        _ => None,
                    };
                    if let Some(dest) = dest {
                        replacements.insert(module, (dest, RootKind::Library));
                    }
                }
                if name.ends_with("go.work") {
                    for path in crate::parse_go_work(src) {
                        let dir = path_join(&dir, &path);
                        if let Ok(text) = fs::read_to_string(dir.join("go.mod"))
                            && let Some(module) = crate::parse_go_mod(&text).module_path
                        {
                            work_modules.insert(module, (dir, RootKind::Workspace));
                        }
                    }
                }
                if config.go.vendor != Some(false)
                    && let Ok(src) = fs::read_to_string(dir.join("vendor/modules.txt"))
                {
                    for package in crate::parse_go_vendor_modules(&src) {
                        search
                            .vendor
                            .insert(package.clone(), dir.join("vendor").join(package));
                    }
                }
            }
            if name.ends_with("pyproject.toml") || name.ends_with("setup.cfg") {
                for path in python_project_roots(src, name.ends_with("setup.cfg")) {
                    add_path(
                        &mut search.python,
                        path_join(&dir, &path),
                        RootKind::Library,
                    );
                }
            }
        }
        search.modules.extend(replacements);
        search.modules.extend(work_modules);
        for path in &config.python.extra_paths {
            add_path(&mut search.python, path_join(root, path), RootKind::Library);
        }
        if let Some(paths) = env::var_os("PYTHONPATH") {
            for path in env::split_paths(&paths) {
                add_path(&mut search.python, path, RootKind::Library);
            }
        }
        let envs = config
            .python
            .venv
            .iter()
            .map(|p| path_join(root, p))
            .chain(tool("VIRTUAL_ENV"))
            .chain([root.join(".venv"), root.join("venv")]);
        for dir in envs {
            let mut candidates = vec![dir.join("Lib/site-packages"), dir.join("lib/site-packages")];
            for version in directory_entries(&dir.join("lib")) {
                if version
                    .file_name()
                    .is_some_and(|s| s.to_string_lossy().starts_with("python"))
                {
                    candidates.push(version.join("site-packages"));
                }
            }
            for site in candidates {
                add_path(&mut search.python, site.clone(), RootKind::Library);
                for path in directory_entries(&site) {
                    if path.extension().is_some_and(|ext| ext == "pth")
                        && let Ok(src) = fs::read_to_string(&path)
                    {
                        for extra in crate::parse_pth_file(&src) {
                            add_path(
                                &mut search.python,
                                path_join(&site, &extra),
                                RootKind::Library,
                            );
                        }
                    } else if path.file_name().is_some_and(|name| {
                        name.to_string_lossy().starts_with("__editable__")
                            && name.to_string_lossy().ends_with("_finder.py")
                    }) && let Ok(src) = fs::read_to_string(path)
                    {
                        search.editable.extend(editable_mapping(&src));
                    }
                }
            }
        }
        for (key, path) in &state.toolchain {
            if key == "PYTHONPATH" {
                add_path(&mut search.python, path.clone(), RootKind::Library);
            }
        }
        if let Some(home) = tool("PYTHONHOME") {
            add_path(&mut search.python, home.join("Lib"), RootKind::Stdlib);
            for version in directory_entries(&home.join("lib")) {
                if version
                    .file_name()
                    .is_some_and(|s| s.to_string_lossy().starts_with("python"))
                {
                    add_path(&mut search.python, version, RootKind::Stdlib);
                }
            }
        }
        let mut h = blake3::Hasher::new();
        for path in search
            .python
            .iter()
            .map(|(p, _)| p)
            .chain(search.editable.values())
        {
            let relative = path.strip_prefix(root).unwrap_or(path);
            h.update(relative.as_os_str().as_encoded_bytes());
            h.update(&[0]);
        }
        search.py_hash = u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap());
        search
    }

    fn go(&self, name: &str, profile: &TargetProfile) -> Vec<(PathBuf, String, RootKind)> {
        if name
            .split('/')
            .any(|p| p.is_empty() || matches!(p, "." | "..") || p.contains([':', '\\']))
        {
            return vec![];
        }
        let (dir, kind) = if let Some(dir) = self.vendor.get(name) {
            (dir.clone(), RootKind::Library)
        } else if let Some((prefix, (dir, kind))) = self
            .modules
            .iter()
            .filter(|(p, _)| {
                name == p.as_str()
                    || name
                        .strip_prefix(p.as_str())
                        .is_some_and(|tail| tail.starts_with('/'))
            })
            .max_by_key(|(p, _)| p.len())
        {
            (
                dir.join(name[prefix.len()..].trim_start_matches('/')),
                *kind,
            )
        } else if let Some(dir) = &self.goroot {
            (dir.join(name), RootKind::Stdlib)
        } else {
            return vec![];
        };
        directory_entries(&dir)
            .into_iter()
            .filter_map(|file| {
                let base = file.file_name()?.to_str()?;
                if !base.ends_with(".go")
                    || base.ends_with("_test.go")
                    || base.starts_with(['.', '_'])
                    || !crate::matches_go_filename_constraints(base, profile)
                {
                    return None;
                }
                let key = format!("vendor/{name}/{base}");
                Some((file, key, kind))
            })
            .collect()
    }
    fn python(&self, name: &str) -> Vec<(PathBuf, String, RootKind)> {
        if name
            .split('.')
            .any(|p| p.is_empty() || !p.chars().all(|c| c == '_' || c.is_alphanumeric()))
        {
            return vec![];
        }
        let stem = name.replace('.', "/");
        let (top, rest) = stem.split_once('/').unwrap_or((&stem, ""));
        let stub = if rest.is_empty() {
            format!("{top}-stubs")
        } else {
            format!("{top}-stubs/{rest}")
        };
        let mut slots = BTreeMap::new();
        let mut visit = |base: PathBuf, relative: &str, kind: RootKind, third: bool| {
            for (ext, category) in [
                (
                    "pyi",
                    u8::from(third) + u8::from(kind == RootKind::Stdlib) * 2,
                ),
                ("py", 3),
            ] {
                if slots.contains_key(&category) || third && ext == "py" {
                    continue;
                }
                let init = base.join(format!("__init__.{ext}"));
                if init.is_file() {
                    slots.insert(category, (init, format!("{relative}/__init__.{ext}"), kind));
                } else if base.with_extension(ext).is_file() {
                    slots.insert(
                        category,
                        (base.with_extension(ext), format!("{relative}.{ext}"), kind),
                    );
                }
            }
        };
        // Namespace portions merge only until a regular package owns a prefix.
        let mut eligible = self.python.iter().collect::<Vec<_>>();
        for (end, _) in stem.match_indices('/') {
            let prefix = &stem[..end];
            if let Some(&root) = eligible.iter().find(|(root, _)| {
                ["__init__.py", "__init__.pyi"]
                    .iter()
                    .any(|f| root.join(prefix).join(f).is_file())
            }) {
                eligible = vec![root];
            }
        }
        for (root, kind) in &self.python {
            if eligible.iter().any(|(path, _)| path == root) {
                visit(root.join(&stem), &stem, *kind, false);
            }
            visit(root.join(&stub), &stub, *kind, true);
        }
        if let Some(path) = self.editable.get(top) {
            visit(path.join(rest), &stem, RootKind::Library, false);
        }
        slots.into_values().collect()
    }
}

impl Workspace {
    pub(super) fn refresh_transaction_layout(&mut self, manifest_changed: bool) {
        let mut profile = self
            .workspace_layout_input
            .map(|i| i.layout(&self.db).target_profile.clone())
            .unwrap_or_default();
        let root = self.project.root.clone().unwrap_or_default();
        if manifest_changed {
            let view = self.vfs.snapshot().relative_to(&root);
            if let Some(config) = view
                .file_id(&VfsPath::new("lignin.toml"))
                .and_then(|id| view.text(id))
                && let Ok(config) = LigninConfig::from_toml(&config)
            {
                profile = config.to_target_profile();
            }
            for (&file, entry) in view.files() {
                if entry.interface_only && entry.os_path.is_some() {
                    self.forget(file);
                }
            }
        }
        let layout = if self.project.root.is_some() {
            self.discover_layout(&root, &profile)
        } else {
            self.project_layout(&root, &profile, false)
                .map(|(_, layout)| layout)
        };
        if let Ok(layout) = layout {
            self.install_layout(layout);
        }
    }

    pub fn register_typeshed(&mut self, stubs: &'static [(&'static str, &'static str)]) {
        self.project.typeshed = stubs;
    }

    pub fn set_toolchain_paths(&mut self, paths: Vec<(String, PathBuf)>) {
        self.project.toolchain = paths;
    }

    fn mount_stdlib(&mut self) {
        if self.languages.contains_key(&LanguageId::LIG) {
            for &(module, source) in lignin_base::LIG_STD_MODULES {
                if self.project.builtins.contains_key(module) {
                    continue;
                }
                let file = self.vfs.set_file_str(
                    VfsPath::new(format!("@lignin/{module}.lig")),
                    RootKind::Stdlib,
                    source,
                );
                self.project.builtins.insert(module.to_string(), file);
            }
        }
        for &(name, source) in self.project.typeshed {
            let module = name
                .trim_end_matches(".pyi")
                .trim_end_matches("/__init__")
                .replace('/', ".");
            if self.project.builtins.contains_key(&module) {
                continue;
            }
            let file = self.vfs.set_file_str(
                VfsPath::new(format!("@typeshed/{name}")),
                RootKind::Stdlib,
                source,
            );
            self.project.aliases.insert(file, VfsPath::new(name));
            self.project.builtins.insert(module, file);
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
            for &file in unit.files.iter().chain(unit.test_overlay_files.iter()) {
                let Some(sk) = self.file_skeleton_inputs.get(&file) else {
                    continue;
                };
                let mut add = |name: &str, level: u8| {
                    let name = if level == 0 {
                        name.to_string()
                    } else {
                        let req = ImportRequest {
                            origin_file: file,
                            origin_unit: unit.id,
                            specifier: name.into(),
                            specifier_sym: self.shared.interner.intern(name),
                            relative_level: level,
                            kind: ImportKind::Module,
                        };
                        match layout.resolve_import(&req) {
                            ImportResolution::ExternalOpaque { canonical_name } => {
                                canonical_name.0.to_string()
                            }
                            ImportResolution::StubShadowed { stub_unit, .. }
                            | ImportResolution::Unit(stub_unit) => {
                                layout.units[&stub_unit].canonical_name.0.to_string()
                            }
                            _ => return,
                        }
                    };
                    if unit.language == LanguageId::PYTHON {
                        for (end, _) in name.match_indices('.') {
                            let package = name[..end].to_owned();
                            if seen.insert((unit.language, package.clone())) {
                                todo.insert((unit.language, package));
                            }
                        }
                    }
                    if !name.is_empty() && seen.insert((unit.language, name.clone())) {
                        todo.insert((unit.language, name));
                    }
                };
                for spec in sk.raw_imports(&self.db).iter() {
                    add(&spec.specifier, spec.relative_level);
                }
                for row in sk.signatures(&self.db).iter() {
                    if let Some(import) = &row.import {
                        add(&import.module, import.relative_level);
                        if let Some(item) = &import.item {
                            let child = if import.module.is_empty() {
                                item.clone()
                            } else {
                                format!("{}.{item}", import.module)
                            };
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
        profile: &TargetProfile,
        native: bool,
    ) -> io::Result<(VfsSnapshot, WorkspaceLayout)> {
        let original = self.vfs.snapshot().relative_to(root);
        let config = original
            .file_id(&VfsPath::new("lignin.toml"))
            .and_then(|id| original.text(id))
            .and_then(|text| LigninConfig::from_toml(&text).ok())
            .unwrap_or_default();
        let search = if native {
            Search::new(root, &original, &config, &self.project)
        } else {
            Search::default()
        };
        if native {
            self.project.root = Some(root.to_path_buf());
        }
        self.mount_stdlib();
        let mut seen = BTreeSet::new();
        let mut headers = Vec::new();
        let mut known: BTreeMap<_, _> = original
            .files()
            .map(|(&id, e)| (e.path.clone(), id))
            .collect();
        let mut files = self
            .vfs
            .snapshot()
            .files()
            .map(|(&id, e)| (e.path.clone(), id))
            .collect::<BTreeMap<_, _>>();
        if native {
            for (&file, e) in original.files() {
                let Some(path) = e.os_path.as_deref() else {
                    continue;
                };
                if !e.root_kind.is_external()
                    && matches!(
                        path.extension().and_then(|s| s.to_str()),
                        Some("py" | "pyi")
                    )
                {
                    if let Some(relative) = search
                        .python
                        .iter()
                        .find_map(|(p, _)| path.strip_prefix(p).ok())
                    {
                        let name = VfsPath::new(relative.to_string_lossy());
                        self.project.aliases.insert(file, name.clone());
                        known.insert(name, file);
                    }
                }
            }
        }
        loop {
            let view = self
                .vfs
                .snapshot()
                .module_paths(root, &self.project.aliases);
            let mut layout = WorkspaceLayout::discover(&view, profile);
            let wanted = self.requests(&layout, &mut seen);
            let mut added = false;
            for (lang, module) in wanted {
                let Some(_) = self.languages.get(&lang) else {
                    continue;
                };
                let key = crate::CanonicalUnitKey(module.clone().into());
                let workspace_hit = layout
                    .by_name
                    .get(&key)
                    .is_some_and(|id| layout.units[id].language == lang);
                let found = if !native {
                    vec![]
                } else if lang == LanguageId::PYTHON {
                    search.python(&module)
                } else if lang == LanguageId::GO && !workspace_hit {
                    search.go(&module, profile)
                } else {
                    vec![]
                };
                for (file, alias, kind) in found {
                    let alias = VfsPath::new(alias);
                    if let Some(&known_file) = known.get(&alias)
                        && self.file_langs.contains_key(&known_file)
                    {
                        continue;
                    }
                    let Ok(path) = fs::canonicalize(file) else {
                        continue;
                    };
                    let canonical = VfsPath::from_os_path(&path);
                    if let Some(&existing) = files.get(&canonical)
                        && self.file_langs.contains_key(&existing)
                    {
                        continue;
                    }
                    let Ok(bytes) = fs::read(&path) else { continue };
                    if lang == LanguageId::GO
                        && !crate::parse_go_build_directives(
                            &String::from_utf8_lossy(&bytes),
                            profile,
                        )
                    {
                        continue;
                    }
                    let fid = self.vfs.set_file_bytes_with_os_path(
                        canonical.clone(),
                        Some(path),
                        kind,
                        &bytes,
                    );
                    self.project.aliases.insert(fid, alias.clone());
                    known.insert(alias, fid);
                    files.insert(canonical, fid);
                    if kind == RootKind::Workspace {
                        self.ingest(fid, lang, None, &mut headers);
                    } else {
                        self.load_interface(fid, lang, &mut headers);
                    }
                    added = true;
                }
                if matches!(lang, LanguageId(0 | 1))
                    && let Some(&file) = self.project.builtins.get(&module)
                    && !self.file_langs.contains_key(&file)
                    && (lang == LanguageId::LIG) == module.starts_with("std/")
                    && !layout.stub_by_name.contains_key(&key)
                    && !layout.third_party_stubs.contains_key(&key)
                {
                    self.load_interface(file, lang, &mut headers);
                    added = true;
                }
            }
            if !added {
                for unit in layout
                    .units
                    .values_mut()
                    .filter(|u| u.language == LanguageId::PYTHON)
                {
                    unit.unit_layout_hash ^= search.py_hash;
                }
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
        if let Ok((_, layout)) =
            self.project_layout(Path::new(""), &TargetProfile::default(), false)
        {
            self.set_workspace_layout(layout);
            self.project.virtual_revision = Some(self.revision);
        }
    }
}
