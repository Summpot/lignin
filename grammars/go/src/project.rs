//! Go packages, test overlays and module visibility.
pub mod constraints;
mod dependencies;
pub mod manifest;

use crate::GoLanguage;
use constraints::*;
use lignin_base::FileId;
use lignin_db::{
    CanonicalUnitKey, CompilationUnit, Dependency, Module, Project, ProjectContext, ProjectFiles,
    ProjectLanguage, RootKind, Toolchain, UnitBuilder, UnresolvedReason, VfsPath,
};
use manifest::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::{fs, io};

struct GoProject {
    profile: TargetProfile,
    search: dependencies::Search,
}

impl ProjectLanguage for GoLanguage {
    fn manifests(&self) -> &'static [&'static str] {
        &["go.mod", "go.work", "vendor/modules.txt"]
    }
    fn ignores(&self) -> &'static [&'static str] {
        &["vendor"]
    }

    fn additional_roots(&self, root: &Path) -> Vec<PathBuf> {
        let Ok(work) = fs::read_to_string(root.join("go.work")) else {
            return Vec::new();
        };
        parse_go_work(&work)
            .into_iter()
            .map(|path| root.join(path))
            .filter(|dir| dir.join("go.mod").is_file())
            .collect()
    }

    fn classify(&self, path: &VfsPath, bytes: &[u8]) -> RootKind {
        if path.in_directory("vendor") {
            return RootKind::Library;
        }
        if bytes
            .split(|&b| b == b'\n')
            .map(|line| line.trim_ascii())
            .take_while(|line| !line.starts_with(b"package "))
            .any(|line| line.starts_with(b"// Code generated ") && line.ends_with(b" DO NOT EDIT."))
        {
            return RootKind::Generated;
        }
        RootKind::Workspace
    }

    fn probe_toolchain(&self) -> Option<Toolchain> {
        let output = std::process::Command::new("go")
            .args(["env", "GOROOT", "GOMODCACHE"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines();
        let (root, cache) = (lines.next()?, lines.next()?);
        Some(Toolchain {
            description: format!("toolchain[go]: GOROOT={root} GOMODCACHE={cache}"),
            paths: vec![
                ("GOROOT".into(), root.into()),
                ("GOMODCACHE".into(), cache.into()),
            ],
        })
    }

    fn prepare(&self, ctx: &ProjectContext<'_>) -> io::Result<Box<dyn Project>> {
        let profile = ctx.config.settings::<GoConfig>("go")?.profile();
        let search = dependencies::Search::new(ctx, &profile);
        Ok(Box::new(GoProject { profile, search }))
    }

    fn import_name(
        &self,
        origin: &CompilationUnit,
        name: &str,
        level: u8,
    ) -> Result<CanonicalUnitKey, UnresolvedReason> {
        if level != 0 {
            return Err(UnresolvedReason::InvalidRelativeImport);
        }
        // Only the parent tree of the last "internal" segment can import it.
        let segments: Vec<_> = name.split('/').collect();
        if let Some(idx) = segments.iter().rposition(|&s| s == "internal") {
            let allowed = segments[..idx].join("/");
            let origin = &origin.canonical_name.0;
            if !allowed.is_empty()
                && **origin != allowed
                && !origin.starts_with(&format!("{allowed}/"))
            {
                return Err(UnresolvedReason::AccessDenied);
            }
        }
        Ok(CanonicalUnitKey(name.into()))
    }

    fn is_exported(&self, name: &str, _: bool, _: Option<&[Box<str>]>) -> bool {
        name.starts_with(char::is_uppercase)
    }
}

fn go_package_name(src: &str) -> Option<&str> {
    for raw in src.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("//") || line.starts_with("/*") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("package ") {
            return rest.split_whitespace().next();
        }
        break;
    }
    None
}

/// Resolve a go.work use path lexically. Virtual projects need not exist on disk.
fn go_work_member(dir: &str, member: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    let mut resolved = PathBuf::new();
    for part in Path::new(dir).join(member).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if resolved.file_name().is_some() => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    VfsPath::new(resolved.to_string_lossy()).as_str().to_owned()
}

impl Project for GoProject {
    fn dependencies(&self, module: &str, known: Option<&Module>) -> Vec<Dependency> {
        if known.is_some() {
            return Vec::new();
        }
        self.search.find(module, &self.profile)
    }

    fn include(&self, bytes: &[u8]) -> bool {
        parse_go_build_directives(&String::from_utf8_lossy(bytes), &self.profile)
    }

    fn discover(&self, files: &ProjectFiles<'_>, units: &mut UnitBuilder<'_>) {
        let vfs = files.vfs;
        let profile = &self.profile;
        // A package inherits only its nearest module and the workspaces that
        // explicitly include it. Dependencies propagate through the import graph.
        let profile_hash = profile.layout_hash();
        let mut modules = BTreeMap::new();
        let mut workspaces = BTreeMap::<String, BTreeSet<[u8; 32]>>::new();
        for (_, entry) in vfs.files() {
            let path = entry.path.as_str();
            let (dir, filename) = path.rsplit_once('/').unwrap_or(("", path));
            let Some(text) = entry.text.as_deref() else {
                continue;
            };
            match filename {
                "go.mod" => {
                    let info = parse_go_mod(text);
                    if let Some(module) = info.module_path {
                        let mut hash = blake3::Hasher::new();
                        hash.update(b"lignin.go.module\0");
                        hash.update(&profile_hash.to_le_bytes());
                        hash.update(module.as_bytes());
                        for (name, version) in info.requires {
                            hash.update(b"\0require\0")
                                .update(name.as_bytes())
                                .update(b"\0")
                                .update(version.as_bytes());
                        }
                        for (name, target) in info.replaces {
                            hash.update(b"\0replace\0")
                                .update(name.as_bytes())
                                .update(b"\0")
                                .update(target.as_bytes());
                        }
                        modules.insert(dir, (module, hash));
                    }
                }
                "go.work" => {
                    let hash = *blake3::hash(text.as_bytes()).as_bytes();
                    for member in parse_go_work(text) {
                        workspaces
                            .entry(go_work_member(dir, &member))
                            .or_default()
                            .insert(hash);
                    }
                }
                _ => {}
            }
        }
        let modules = modules
            .into_iter()
            .map(|(dir, (module, mut hash))| {
                if let Some(work) = workspaces.get(dir) {
                    for digest in work {
                        hash.update(b"\0work\0").update(digest);
                    }
                }
                let fingerprint =
                    u64::from_le_bytes(hash.finalize().as_bytes()[..8].try_into().unwrap());
                (dir, (module, fingerprint))
            })
            .collect::<BTreeMap<_, _>>();

        #[derive(Default)]
        struct PkgBucket {
            regular: Vec<FileId>,
            test_overlay: Vec<FileId>,
            blackbox_test: Vec<FileId>,
        }
        let mut by_pkg_dir: BTreeMap<String, (u64, PkgBucket)> = BTreeMap::new();

        for (fid, entry) in files.sources() {
            let p = entry.path.as_str();
            if !matches_go_filename_constraints(p, profile) {
                continue;
            }
            let src = entry.text.as_deref().unwrap_or("");
            if !parse_go_build_directives(src, profile) {
                continue;
            }
            let dir = p.rsplit_once('/').map_or("", |(d, _)| d);
            let is_test_file = constraints::file_stem(p).ends_with("_test");
            let pkg_name = go_package_name(src).unwrap_or("");
            let mut prefix = dir;
            let (canonical, hash) = loop {
                if let Some((module, hash)) = modules.get(prefix) {
                    let suffix = dir[prefix.len()..].trim_start_matches('/');
                    let name = if let Some(vendored) = suffix.strip_prefix("vendor/") {
                        vendored.to_owned()
                    } else if suffix.is_empty() {
                        module.clone()
                    } else {
                        format!("{module}/{suffix}")
                    };
                    break (name, *hash);
                }
                if prefix.is_empty() {
                    break (
                        dir.strip_prefix("vendor/").unwrap_or(dir).to_owned(),
                        profile_hash,
                    );
                }
                prefix = prefix.rsplit_once('/').map_or("", |(p, _)| p);
            };
            let (_, bucket) = by_pkg_dir
                .entry(canonical)
                .or_insert_with(|| (hash, PkgBucket::default()));
            if is_test_file && pkg_name.ends_with("_test") {
                bucket.blackbox_test.push(fid);
            } else if is_test_file {
                bucket.test_overlay.push(fid);
            } else {
                bucket.regular.push(fid);
            }
        }

        for (dir, (hash, mut bucket)) in by_pkg_dir {
            bucket.regular.sort();
            bucket.test_overlay.sort();
            bucket.blackbox_test.sort();
            if let Some(&first) = bucket
                .regular
                .first()
                .or_else(|| bucket.test_overlay.first())
            {
                let unit = units.add(
                    dir.clone(),
                    vfs.entry(first).unwrap().root_kind,
                    bucket.regular,
                );
                unit.overlay_files = bucket.test_overlay.into();
                unit.unit_layout_hash = hash;
            }
            if !bucket.blackbox_test.is_empty() {
                let unit = units.add(
                    format!("{dir}_test"),
                    RootKind::Workspace,
                    bucket.blackbox_test,
                );
                unit.unit_layout_hash = hash;
            }
        }
    }
}

#[cfg(test)]
mod tests;
