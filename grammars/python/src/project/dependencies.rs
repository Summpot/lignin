//! Python import roots, editable installs and stub distributions.
use super::PythonConfig;
use lignin_db::{Dependency, ProjectContext, RootKind, project::directory_entries};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Search {
    pub(super) paths: Vec<(PathBuf, RootKind)>,
    editable: BTreeMap<String, PathBuf>,
    pub(super) hash: u64,
}

pub fn parse_pth_file(src: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("import ") {
            continue;
        }
        paths.push(line.to_string());
    }
    paths
}

fn path_join(root: &Path, rel: &str) -> PathBuf {
    root.join(rel.trim().trim_matches(['"', '\'']))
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
    pub(super) fn new(ctx: &ProjectContext<'_>, config: &PythonConfig) -> Self {
        let mut search = Self::default();
        let Some(root) = ctx.root else { return search };
        let vfs = ctx.vfs;
        let tool = |key: &str| ctx.tool_path(key);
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
            if name.ends_with("pyproject.toml") || name.ends_with("setup.cfg") {
                for path in python_project_roots(src, name.ends_with("setup.cfg")) {
                    add_path(&mut search.paths, path_join(&dir, &path), RootKind::Library);
                }
            }
        }
        for path in &config.extra_paths {
            add_path(&mut search.paths, path_join(root, path), RootKind::Library);
        }
        if let Some(paths) = env::var_os("PYTHONPATH") {
            for path in env::split_paths(&paths) {
                add_path(&mut search.paths, path, RootKind::Library);
            }
        }
        let envs = config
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
                add_path(&mut search.paths, site.clone(), RootKind::Library);
                for path in directory_entries(&site) {
                    if path.extension().is_some_and(|ext| ext == "pth")
                        && let Ok(src) = fs::read_to_string(&path)
                    {
                        for extra in parse_pth_file(&src) {
                            add_path(
                                &mut search.paths,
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
        for (key, path) in ctx.toolchain {
            if key == "PYTHONPATH" {
                add_path(&mut search.paths, path.clone(), RootKind::Library);
            }
        }
        if let Some(home) = tool("PYTHONHOME") {
            add_path(&mut search.paths, home.join("Lib"), RootKind::Stdlib);
            for version in directory_entries(&home.join("lib")) {
                if version
                    .file_name()
                    .is_some_and(|s| s.to_string_lossy().starts_with("python"))
                {
                    add_path(&mut search.paths, version, RootKind::Stdlib);
                }
            }
        }
        let mut h = blake3::Hasher::new();
        for path in search
            .paths
            .iter()
            .map(|(p, _)| p)
            .chain(search.editable.values())
        {
            let relative = path.strip_prefix(root).unwrap_or(path);
            h.update(relative.as_os_str().as_encoded_bytes());
            h.update(&[0]);
        }
        search.hash = u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap());
        search
    }

    pub(super) fn find(&self, name: &str) -> Vec<Dependency> {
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
        let mut eligible = self.paths.iter().collect::<Vec<_>>();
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
        for (root, kind) in &self.paths {
            if eligible.iter().any(|(path, _)| path == root) {
                visit(root.join(&stem), &stem, *kind, false);
            }
            visit(root.join(&stub), &stub, *kind, true);
        }
        if let Some(path) = self.editable.get(top) {
            visit(path.join(rest), &stem, RootKind::Library, false);
        }
        slots
            .into_values()
            .map(|(path, alias, kind)| Dependency { path, alias, kind })
            .collect()
    }
}
