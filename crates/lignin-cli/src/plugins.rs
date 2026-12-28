use lignin_base::LanguageId;
use lignin_base::diag::io_error;
use lignin_db::{PluginConfig, Workspace};
use sha2::{Digest, Sha256};
#[cfg(feature = "plugins")]
use std::sync::Arc;
use std::{collections::BTreeMap, path::Path};

pub fn register(
    ws: &mut Workspace,
    root: &Path,
    plugins: &[PluginConfig],
    extensions: &mut BTreeMap<String, LanguageId>,
) -> Result<(), String> {
    #[cfg(feature = "plugins")]
    let mut binaries = Vec::new();
    #[cfg(not(feature = "jit"))]
    let _ = &extensions;
    #[cfg(not(any(feature = "plugins", feature = "jit")))]
    let _ = &ws;
    for (index, plugin) in plugins.iter().enumerate() {
        let path = root.join(&plugin.path);
        let bytes = std::fs::read(&path).map_err(|e| io_error(path.display(), e))?;
        if let Some(expected) = &plugin.digest {
            let actual = format!("{:x}", Sha256::digest(&bytes));
            if !expected.trim().eq_ignore_ascii_case(&actual) {
                return Err(format!(
                    "{}: digest mismatch, expected {expected}, got {actual}",
                    plugin.name
                ));
            }
        }
        #[cfg(not(feature = "jit"))]
        let _ = index;
        match plugin.kind.as_str() {
            #[cfg(not(feature = "jit"))]
            "tier_a" => {
                return Err(format!(
                    "{}: Tier A grammars require the 'jit' feature",
                    plugin.name
                ));
            }
            #[cfg(not(feature = "plugins"))]
            "tier_b" => {
                return Err(format!(
                    "{}: Tier B components require the 'plugins' feature",
                    plugin.name
                ));
            }
            #[cfg(feature = "jit")]
            "tier_a" => {
                if !ws.has_disk_cache() {
                    let cache = root.join(".lignin-cache/cache.redb");
                    if let Ok(cache) = lignin_db::DiskCache::open_shared(&cache) {
                        ws.attach_disk_cache(cache);
                    }
                }
                let id = LanguageId(
                    (index + 3)
                        .try_into()
                        .map_err(|_| "too many language plugins")?,
                );
                let source =
                    std::str::from_utf8(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                ws.register_dynamic_lig_source(id, source, Some(&path))
                    .map_err(|e| format!("{}: {e}", plugin.name))?;
                let names = if plugin.extensions.is_empty() {
                    std::slice::from_ref(&plugin.name)
                } else {
                    &plugin.extensions
                };
                for name in names {
                    let ext = name.trim_start_matches('.');
                    if ext.is_empty() || extensions.insert(ext.to_owned(), id).is_some() {
                        return Err(format!("invalid or duplicate extension {name}"));
                    }
                }
            }
            #[cfg(feature = "plugins")]
            "tier_b" => {
                let sandbox = lignin_wasm::WasmtimeSandbox::new(Default::default())
                    .map_err(|e| e.to_string())?;
                let name = plugin.name.as_str();
                let error = |e| format!("{name}: {e}");
                let hook = plugin.hook.as_deref().unwrap_or("member");
                match hook {
                    "project" => ws.register_project_hook(Arc::new(ProjectHook(
                        sandbox.load_project_hook(name, &bytes).map_err(error)?,
                    ))),
                    "member" => ws.register_member_hook(Arc::new(
                        sandbox.load_member_hook(name, &bytes).map_err(error)?,
                    )),
                    "type" => ws.register_type_hook(Arc::new(
                        sandbox.load_type_hook(name, &bytes).map_err(error)?,
                    )),
                    "macro" => ws.register_macro_hook(Arc::new(
                        sandbox.load_macro_hook(name, &bytes).map_err(error)?,
                    )),
                    "preprocess" => ws.register_preprocess_hook(Arc::new(
                        sandbox.load_preprocess_hook(name, &bytes).map_err(error)?,
                    )),
                    other => return Err(format!("unknown plugin hook {other}")),
                }
                binaries.extend([name.as_bytes().to_vec(), hook.as_bytes().to_vec(), bytes]);
            }
            other => return Err(format!("unknown plugin kind {other}")),
        }
    }
    #[cfg(feature = "plugins")]
    if !binaries.is_empty() {
        ws.set_tier_b_plugin_digest(lignin_wasm::compute_tier_b_plugin_digest(
            &binaries.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        ));
    }
    Ok(())
}

pub const PROJECT_MANIFESTS: &[&str] = &[
    "BUILD",
    "BUILD.bazel",
    "BUCK",
    "compile_commands.json",
    "go.mod",
    "go.work",
    "pyproject.toml",
    "setup.cfg",
];

#[cfg(feature = "plugins")]
struct ProjectHook(lignin_wasm::WasmtimeProjectHook);
#[cfg(feature = "plugins")]
impl lignin_db::ProjectDiscovererHook for ProjectHook {
    fn discover_project(
        &self,
        root: &str,
        config: &str,
        vfs: &lignin_db::VfsSnapshot,
    ) -> Result<lignin_db::ProjectMapping, String> {
        let mut manifests = Vec::new();
        let mut paths = Vec::new();
        for (&file, entry) in vfs.files() {
            if entry.root_kind.is_external() {
                continue;
            }
            let path = entry.path.as_str();
            let name = path.rsplit('/').next().unwrap_or(path);
            if PROJECT_MANIFESTS.contains(&name) {
                let text = vfs
                    .load_or_verify_text(file)
                    .map_err(|e| format!("{path}: {e}"))?;
                manifests.push((path.to_owned(), text.to_string()));
            } else if name != "lignin.toml" {
                paths.push(path.to_owned());
            }
        }
        paths.sort();
        manifests.sort();
        let (members, imports) = self.0.discover_project(root, config, &paths, &manifests)?;
        Ok(lignin_db::ProjectMapping { members, imports })
    }
}
