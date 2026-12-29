//! Locate dependency sources without invoking the Go toolchain.
use super::{constraints::*, manifest::*};
use lignin_db::{Dependency, ProjectContext, RootKind, project::directory_entries};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Search {
    vendor: BTreeMap<String, PathBuf>,
    modules: BTreeMap<String, (PathBuf, RootKind)>,
    goroot: Option<PathBuf>,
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

impl Search {
    pub(super) fn new(ctx: &ProjectContext<'_>, profile: &TargetProfile) -> Self {
        let mut search = Self::default();
        let Some(root) = ctx.root else { return search };
        let vfs = ctx.vfs;
        let tool = |key: &str| ctx.tool_path(key);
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
                let info = parse_go_mod(src);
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
                    for path in parse_go_work(src) {
                        let dir = path_join(&dir, &path);
                        if let Ok(text) = fs::read_to_string(dir.join("go.mod"))
                            && let Some(module) = parse_go_mod(&text).module_path
                        {
                            work_modules.insert(module, (dir, RootKind::Workspace));
                        }
                    }
                }
                if profile.vendor
                    && let Ok(src) = fs::read_to_string(dir.join("vendor/modules.txt"))
                {
                    for package in parse_go_vendor_modules(&src) {
                        search
                            .vendor
                            .insert(package.clone(), dir.join("vendor").join(package));
                    }
                }
            }
        }
        search.modules.extend(replacements);
        search.modules.extend(work_modules);
        search
    }

    pub(super) fn find(&self, name: &str, profile: &TargetProfile) -> Vec<Dependency> {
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
                    || !matches_go_filename_constraints(base, profile)
                {
                    return None;
                }
                let key = format!("vendor/{name}/{base}");
                Some(Dependency {
                    path: file,
                    alias: key,
                    kind,
                })
            })
            .collect()
    }
}
