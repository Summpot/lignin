//! Map workspace source files to modules without running Cargo or loading dependencies.
use std::collections::BTreeSet;

use crate::RustLanguage;
use lignin_db::{
    CanonicalUnitKey, CompilationUnit, Project, ProjectContext, ProjectFiles, ProjectLanguage,
    UnitBuilder, UnresolvedReason,
};

impl ProjectLanguage for RustLanguage {
    fn ignores(&self) -> &'static [&'static str] {
        &["target"]
    }

    fn prepare(&self, _: &ProjectContext<'_>) -> std::io::Result<Box<dyn Project>> {
        Ok(Box::new(*self))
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
        let current = &*origin.canonical_name.0;
        let root = origin.relative_base.as_deref().unwrap_or(current);
        let mut path = match name.split("::").next() {
            Some("crate") => root,
            // External paths retain their Rust spelling in dependency diagnostics.
            Some("std" | "core" | "alloc" | "proc_macro" | "") => {
                return Ok(CanonicalUnitKey(name.into()));
            }
            _ => current,
        };
        let mut tail = Vec::new();
        for part in name.split("::") {
            match part {
                "" | "self" | "crate" => {}
                "super" => {
                    if path == root || !tail.is_empty() {
                        return Err(UnresolvedReason::InvalidRelativeImport);
                    }
                    path = parent(path);
                    if path == parent(root) {
                        path = root;
                    }
                }
                segment => tail.push(segment.strip_prefix("r#").unwrap_or(segment)),
            }
        }
        let module = if tail.is_empty() {
            path.to_owned()
        } else {
            let base = if path == root { parent(root) } else { path };
            join(base, &tail.join("/"))
        };
        Ok(CanonicalUnitKey(module.into()))
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

impl Project for RustLanguage {
    fn discover(&self, files: &ProjectFiles<'_>, units: &mut UnitBuilder<'_>) {
        // foo.rs and foo/mod.rs are the two source layouts for module foo.
        let sources = files
            .sources()
            .filter_map(|(id, entry)| {
                let name = entry.path.as_str().strip_suffix(".rs")?;
                Some((
                    name.strip_suffix("/mod").unwrap_or(name),
                    entry.root_kind,
                    id,
                ))
            })
            .collect::<Vec<_>>();
        let names = sources
            .iter()
            .map(|&(name, _, _)| name)
            .collect::<BTreeSet<_>>();
        for (name, kind, file) in sources {
            let mut dir = parent(name);
            let root = loop {
                // Both binaries and libraries may live in the same source directory.
                if name == join(dir, "main") || name == join(dir, "lib") {
                    break name.to_owned();
                }
                if let Some(key) = ["lib", "main"]
                    .into_iter()
                    .map(|stem| join(dir, stem))
                    .find(|key| names.contains(key.as_str()))
                {
                    break key;
                }
                if dir == "src" || dir.ends_with("/src") {
                    break join(dir, "lib");
                }
                if dir.is_empty() {
                    // A standalone source can be the crate root without a lib.rs or main.rs.
                    break name.to_owned();
                }
                dir = parent(dir);
            };
            units.add(name, kind, [file]).relative_base = Some(root.into());
        }
    }
}
