//! Python source roots, package-relative imports and PEP 561 precedence.
mod dependencies;
mod exports;

use crate::PythonLanguage;
use dependencies::Search;
use lignin_db::{
    CanonicalUnitKey, CompilationUnit, Dependency, EmbeddedModule, ExportList, Module, Project,
    ProjectContext, ProjectFiles, ProjectLanguage, RootKind, SourceEncoding, Toolchain,
    UnitBuilder, UnresolvedReason, VfsPath,
};
use serde::Deserialize;
use std::{collections::BTreeMap, io, path::Path};

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PythonConfig {
    pub venv: Option<String>,
    #[serde(default)]
    pub extra_paths: Vec<String>,
}

const ADJACENT: u8 = 0;
const DISTRIBUTION: u8 = 1;
const STDLIB: u8 = 2;

impl ProjectLanguage for PythonLanguage {
    fn manifests(&self) -> &'static [&'static str] {
        &["pyproject.toml", "setup.cfg"]
    }
    fn ignores(&self) -> &'static [&'static str] {
        &[
            "site-packages",
            "dist-packages",
            ".venv",
            "venv",
            "__pycache__",
        ]
    }

    fn classify(&self, path: &VfsPath, _: &[u8]) -> RootKind {
        if path.in_directory("site-packages") || path.in_directory("dist-packages") {
            RootKind::Library
        } else {
            RootKind::Workspace
        }
    }

    fn encoding(&self, bytes: &[u8]) -> SourceEncoding {
        if detect_non_utf8_coding_cookie(bytes).is_some() {
            SourceEncoding::Latin1
        } else {
            SourceEncoding::Utf8
        }
    }

    fn probe_toolchain(&self) -> Option<Toolchain> {
        let output = std::process::Command::new("python")
            .args(["-I", "-S", "-c", "import sys,sysconfig; print(sys.executable); print(sysconfig.get_path('purelib')); print(sysconfig.get_path('stdlib'))"])
            .output().ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut lines = text.lines();
        Some(Toolchain {
            description: format!("toolchain[python]: {}", lines.next()?),
            paths: lines
                .map(|path| ("PYTHONPATH".into(), path.into()))
                .collect(),
        })
    }

    fn stdlib(&self) -> &'static [EmbeddedModule] {
        static MODULES: std::sync::LazyLock<Vec<EmbeddedModule>> = std::sync::LazyLock::new(|| {
            crate::embedded_typeshed_stubs()
                .iter()
                .map(|&(path, source)| EmbeddedModule {
                    name: path
                        .trim_end_matches(".pyi")
                        .trim_end_matches("/__init__")
                        .replace('/', "."),
                    path: path.into(),
                    source,
                })
                .collect()
        });
        &MODULES
    }

    fn prepare(&self, ctx: &ProjectContext<'_>) -> io::Result<Box<dyn Project>> {
        Ok(Box::new(Search::new(ctx, &ctx.config.settings("python")?)))
    }

    fn import_name(
        &self,
        origin: &CompilationUnit,
        name: &str,
        level: u8,
    ) -> Result<CanonicalUnitKey, UnresolvedReason> {
        if level == 0 {
            return Ok(CanonicalUnitKey(name.into()));
        }
        let mut base = origin
            .relative_base
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or(UnresolvedReason::InvalidRelativeImport)?;
        for _ in 1..level {
            base = base
                .rsplit_once('.')
                .map(|p| p.0)
                .ok_or(UnresolvedReason::InvalidRelativeImport)?;
        }
        Ok(CanonicalUnitKey(if name.is_empty() {
            base.into()
        } else {
            format!("{base}.{name}").into()
        }))
    }

    fn parent_modules(&self, name: &str) -> Vec<String> {
        name.match_indices('.')
            .map(|(end, _)| name[..end].to_owned())
            .collect()
    }

    fn child_module(&self, module: &str, item: &str) -> Option<String> {
        Some(if module.is_empty() {
            item.to_owned()
        } else {
            format!("{module}.{item}")
        })
    }

    fn explicit_exports(&self, source: &str) -> Option<ExportList> {
        exports::extract_python_all(source)
    }

    fn is_exported(&self, name: &str, wildcard: bool, exports: Option<&[Box<str>]>) -> bool {
        !wildcard
            || exports.map_or_else(
                || !name.starts_with('_'),
                |items| items.iter().any(|s| s.as_ref() == name),
            )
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

impl Project for Search {
    fn alias(&self, path: &Path) -> Option<VfsPath> {
        self.paths
            .iter()
            .find_map(|(p, _)| path.strip_prefix(p).ok())
            .map(|p| VfsPath::new(p.to_string_lossy()))
    }

    fn dependencies(&self, module: &str, _: Option<&Module>) -> Vec<Dependency> {
        self.find(module)
    }

    fn load_embedded(&self, known: Option<&Module>) -> bool {
        !known.is_some_and(|m| m.interfaces.keys().any(|&rank| rank < STDLIB))
    }

    fn discover(&self, files: &ProjectFiles<'_>, units: &mut UnitBuilder<'_>) {
        let vfs = files.vfs;
        // Detect `src/` layouts from `pyproject.toml` and `setup.cfg`.
        let mut has_src_layout = files
            .sources()
            .any(|(_, e)| e.path.as_str().starts_with("src/"));
        for (_, entry) in vfs.files() {
            let p = entry.path.as_str();
            if p.ends_with("pyproject.toml")
                && let Some(text) = &entry.text
            {
                if let Ok(doc) = toml::from_str::<toml::Value>(text) {
                    if let Some(tool) = doc.get("tool")
                        && ["poetry", "uv", "hatch"]
                            .iter()
                            .any(|t| tool.get(t).is_some_and(|v| v.to_string().contains("src")))
                    {
                        has_src_layout = true;
                    }
                    let find_where = doc
                        .get("tool")
                        .and_then(|t| t.get("setuptools"))
                        .and_then(|s| s.get("packages"))
                        .and_then(|p| p.get("find"))
                        .and_then(|f| f.get("where"));
                    if let Some(w) = find_where
                        && w.to_string().contains("src")
                    {
                        has_src_layout = true;
                    }
                    if let Some(pd) = doc
                        .get("tool")
                        .and_then(|t| t.get("setuptools"))
                        .and_then(|s| s.get("package-dir"))
                        && pd.to_string().contains("src")
                    {
                        has_src_layout = true;
                    }
                } else if text.contains("src") {
                    has_src_layout = true;
                }
            } else if p.ends_with("setup.cfg")
                && let Some(text) = &entry.text
                && text.contains("= src")
            {
                has_src_layout = true;
            }
        }
        let mut namespaces = BTreeMap::new();
        for (file, entry) in files.sources() {
            let p = entry.path.as_str();
            let is_pyi = p.ends_with(".pyi");
            let stripped = if has_src_layout && !entry.root_kind.is_external() {
                p.strip_prefix("src/").unwrap_or(p)
            } else {
                p
            };
            let is_stubs_pkg = stripped.contains("-stubs/");
            // File ownership has already been resolved, including plugin extensions.
            let module_path = stripped
                .rsplit_once('.')
                .filter(|(_, ext)| !ext.contains('/'))
                .map_or(stripped, |(stem, _)| stem);
            let stem = module_path.replace("-stubs/", "/").replace('/', ".");
            let mod_name = stem.trim_end_matches(".__init__");
            for (end, _) in mod_name.match_indices('.') {
                namespaces
                    .entry(CanonicalUnitKey(mod_name[..end].into()))
                    .or_insert(entry.root_kind);
            }
            let unit = if is_pyi {
                let rank = if entry.root_kind == RootKind::Stdlib {
                    STDLIB
                } else if is_stubs_pkg {
                    DISTRIBUTION
                } else {
                    ADJACENT
                };
                units.add_interface(mod_name, entry.root_kind, [file], rank)
            } else {
                units.add(mod_name, entry.root_kind, [file])
            };
            unit.unit_layout_hash = self.hash;
            unit.relative_base = if stem.ends_with(".__init__") {
                Some(mod_name.into())
            } else {
                mod_name.rsplit_once('.').map(|(base, _)| base.into())
            };
        }
        // PEP 420 namespace portions exist even without a package initializer.
        for (name, root_kind) in namespaces {
            if !units.contains(&name.0) {
                let unit = units.add(name.0, root_kind, []);
                unit.unit_layout_hash = self.hash;
            }
        }
    }
}

#[cfg(test)]
mod tests;
