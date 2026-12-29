#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use lignin_base::diag::io_error;
use lignin_base::{LineIndex, TextSize};
use lignin_db::rewrite::TargetFile;
use lignin_db::{DatalogSession, DiskCache, LigninConfig, RootKind, Vfs, Workspace};
use lignin_ql::FactValue;
mod plugins;

#[derive(Parser)]
#[command(
    name = "lignin",
    about = "Check, query and rewrite source code with Lignin"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check a file or workspace for syntax errors
    Check {
        /// Source file or workspace directory
        path: PathBuf,
        /// Store the analysis cache in this directory
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        /// Probe registered language toolchains before checking
        #[arg(long)]
        probe_toolchain: bool,
    },
    /// Run LigninQL queries and report matching source locations
    Query {
        /// LigninQL query file (.ligq)
        query_file: PathBuf,
        /// Source file or workspace directory
        target: PathBuf,
        /// Store the analysis cache in this directory
        #[arg(long)]
        cache_dir: Option<PathBuf>,
    },
    /// Preview LigninQL rewrites as a unified diff
    Rewrite {
        /// LigninQL rewrite file (.ligq)
        rewrite_file: PathBuf,
        /// Source file or workspace directory
        target: PathBuf,
        /// Write the changes to the source files as well as printing the diff
        #[arg(long)]
        apply: bool,
    },
    /// Compile a grammar to Rust source files or a WebAssembly module
    Compile {
        /// Output format (rust or wasm)
        #[arg(long, default_value = "rust")]
        target: String,
        /// Lignin grammar file (.lig)
        input: PathBuf,
        /// Output directory for Rust or .wasm file for WebAssembly
        #[arg(short, long)]
        out: PathBuf,
    },
}

fn make_workspace(cache_dir: Option<&Path>) -> Workspace {
    let mut ws = lignin_bundled::workspace();
    if let Some(dir) = cache_dir {
        let db_path = dir.join("cache.redb");
        let cache = DiskCache::open_shared(&db_path)
            .unwrap_or_else(|e| fail(io_error(db_path.display(), e)));
        ws.attach_disk_cache(cache);
    }
    ws
}

fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    std::process::exit(1)
}

fn count(n: usize, singular: &str, plural: &str) -> String {
    let noun = if n == 1 { singular } else { plural };
    format!("{n} {noun}")
}

fn read_program(path: &Path) -> lignin_ql::LigqProgram {
    let source =
        std::fs::read_to_string(path).unwrap_or_else(|e| fail(io_error(path.display(), e)));
    let root = path.parent().unwrap_or(Path::new("."));
    lignin_ql::parse_ligq_with_resolver(&source, &|name| {
        let p = root.join(name);
        std::fs::read_to_string(if p.extension().is_none() {
            p.with_extension("ligq")
        } else {
            p
        })
        .ok()
    })
    .unwrap_or_else(|e| fail(format!("{}: {e}", path.display())))
}

fn load_target_files(ws: &mut Workspace, target: &Path) -> Vec<TargetFile> {
    let root = if target.is_dir() {
        target
    } else {
        target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    };
    let config_file = root.join("lignin.toml");
    let config = match std::fs::read_to_string(&config_file) {
        Ok(src) => LigninConfig::from_toml(&src)
            .unwrap_or_else(|e| fail(format!("{}: {e}", config_file.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LigninConfig::default(),
        Err(e) => fail(io_error(config_file.display(), e)),
    };
    let mut extensions = lignin_bundled::extensions();
    plugins::register(ws, root, &config.plugins, &mut extensions).unwrap_or_else(|e| fail(e));
    let mut paths = Vec::new();
    if target.is_dir() {
        let mut roots: Vec<_> = config.roots.iter().map(|r| root.join(r)).collect();
        if roots.is_empty() {
            roots.push(root.to_path_buf());
        }
        let mut ignore = Vec::new();
        for project in ws.project_languages() {
            roots.extend(project.additional_roots(root));
            ignore.extend(project.ignores().iter().map(|name| name.to_string()));
        }
        ignore.extend(config.ignore.iter().cloned());
        for dir in roots {
            paths.extend(
                Vfs::discover_paths(&dir, &ignore)
                    .unwrap_or_else(|e| fail(io_error(dir.display(), e))),
            );
        }
        paths.sort();
        paths.dedup();
    } else {
        paths.push(target.to_path_buf());
    }
    let mut manifests = ws.manifests();
    if config
        .plugins
        .iter()
        .any(|p| p.hook.as_deref() == Some("project"))
    {
        manifests.extend(plugins::PROJECT_MANIFESTS.iter().copied());
    }
    let mut metadata: Vec<_> = paths
        .iter()
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| manifests.contains(&name))
        })
        .cloned()
        .collect();
    for file in manifests {
        let path = root.join(file);
        if path.is_file() {
            metadata.push(
                std::fs::canonicalize(&path).unwrap_or_else(|e| fail(io_error(path.display(), e))),
            );
        }
    }
    metadata.sort();
    metadata.dedup();
    let inputs: Vec<_> = paths
        .into_iter()
        .filter_map(|path| {
            let ext = path.extension()?.to_str()?;
            let lang = *extensions.get(ext)?;
            Some((path, lang))
        })
        .collect();
    if inputs.is_empty() && !target.is_dir() {
        fail(format!("unsupported source file: {}", target.display()));
    }
    let ids = ws
        .add_disk_files(&inputs, RootKind::Workspace)
        .unwrap_or_else(|e| fail(io_error(target.display(), e)));
    ws.discover_project(root, &metadata)
        .unwrap_or_else(|e| fail(io_error(root.display(), e)));
    let mut files: Vec<_> = ids
        .into_iter()
        .zip(inputs)
        .map(|(id, (p, lang))| (id, p, lang))
        .collect();
    if target.is_dir() {
        let snap = ws.snapshot();
        let included: std::collections::BTreeSet<_> = snap
            .layout()
            .unwrap()
            .units
            .values()
            .flat_map(|u| u.files.iter().chain(u.overlay_files.iter()).copied())
            .collect();
        drop(snap);
        let mut excluded = Vec::new();
        files.retain(|(file, _, _)| {
            if !included.contains(file) {
                excluded.push(*file);
                false
            } else {
                true
            }
        });
        if !excluded.is_empty() {
            ws.transaction(|txn| {
                for id in excluded {
                    txn.remove_file(id)
                }
            });
        }
    }
    files
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Check {
            path,
            cache_dir,
            probe_toolchain,
        } => {
            let mut ws = make_workspace(cache_dir.as_deref());
            if probe_toolchain {
                let mut paths = Vec::new();
                for probe in ws
                    .project_languages()
                    .filter_map(|project| project.probe_toolchain())
                {
                    println!("{}", probe.description);
                    paths.extend(probe.paths);
                }
                ws.set_toolchain_paths(paths);
            }
            let files = load_target_files(&mut ws, &path);
            let snap = ws.snapshot();
            let mut total_diags = 0usize;

            for (fid, os_path, _lang) in &files {
                let diagnostics = snap.diagnostics(*fid);
                if !snap.vfs.allows_rewrite(*fid) {
                    let reason = if snap
                        .vfs
                        .entry(*fid)
                        .is_some_and(|e| !e.encoding.allows_rewrite())
                    {
                        "non-UTF-8 input"
                    } else {
                        "preprocessed or library input"
                    };
                    eprintln!("{}: warning: {reason} is read-only", os_path.display());
                }
                if !diagnostics.is_empty() {
                    let text = snap
                        .vfs
                        .load_or_verify_text(*fid)
                        .unwrap_or_else(|e| fail(format!("{}: {e}", os_path.display())));
                    let idx = LineIndex::new(&text);
                    for d in diagnostics {
                        let lc = idx.line_col_utf8(TextSize(d.range.start.0));
                        eprintln!(
                            "{}:{}:{}: {:?}[{}]: {}",
                            os_path.display(),
                            lc.line + 1,
                            lc.col + 1,
                            d.severity,
                            d.code.0,
                            d.message
                        );
                        total_diags += usize::from(d.severity == lignin_base::Severity::Error);
                    }
                }
            }

            if total_diags == 0 {
                println!(
                    "OK: {} checked (0 errors)",
                    count(files.len(), "file", "files")
                );
            } else {
                std::process::exit(1);
            }
        }
        Commands::Query {
            query_file,
            target,
            cache_dir,
        } => {
            let prog = read_program(&query_file);
            let mut ws = make_workspace(cache_dir.as_deref());
            let files = load_target_files(&mut ws, &target);
            let selected: std::collections::BTreeSet<_> =
                files.iter().map(|(id, _, _)| *id).collect();
            let snap = ws.snapshot();
            let session = DatalogSession::run_program(&snap, &prog)
                .unwrap_or_else(|e| fail(format!("Datalog error: {e}")));
            let engine = &session.engine;
            let interns = &session.bridge.interns;
            let mut total_hits = 0usize;
            for q in &prog.queries {
                let hits = engine.relation(&q.rule.head.predicate);
                let mut cids = Vec::new();
                for h in &hits {
                    if let Some(FactValue::Ast(sid)) = h.0.first()
                        && let Some(cid) = interns.resolve_canonical(*sid)
                        && selected.contains(&cid.file)
                    {
                        cids.push(cid);
                    }
                }
                let mut spans = snap.resolve_spans(&cids);
                spans.sort_by_key(|s| (s.file, s.line_col.line, s.line_col.col));
                for sp in &spans {
                    println!(
                        "{}:{}:{}: [{}]",
                        sp.path.as_str(),
                        sp.line_col.line + 1,
                        sp.line_col.col + 1,
                        q.emit.kind
                    );
                }
                total_hits += cids.len()
                    + hits
                        .iter()
                        .filter(|h| !matches!(h.0.first(), Some(FactValue::Ast(_))))
                        .count();
            }
            println!(
                "Query OK on {} ({} evaluated, {})",
                target.display(),
                count(prog.queries.len(), "query", "queries"),
                count(total_hits, "hit", "hits")
            );
        }
        Commands::Rewrite {
            rewrite_file,
            target,
            apply,
        } => {
            let prog = read_program(&rewrite_file);
            let mut ws = make_workspace(None);
            let files = load_target_files(&mut ws, &target);
            let before = ws.snapshot().vfs;
            let changes =
                lignin_db::rewrite::plan(&mut ws, &files, &prog).unwrap_or_else(|e| fail(e));
            if apply {
                for change in &changes {
                    let path = &change.path;
                    if !before.allows_rewrite(change.file) {
                        fail(format!(
                            "refusing to write read-only file {}",
                            path.display()
                        ));
                    }
                    let bytes =
                        std::fs::read(path).unwrap_or_else(|e| fail(io_error(path.display(), e)));
                    before
                        .check_content_hash(change.file, &bytes)
                        .unwrap_or_else(|_| {
                            fail(format!("file changed during rewrite: {}", path.display()))
                        });
                }
            }
            for change in &changes {
                print!("{}", change.diff);
                if apply {
                    std::fs::write(&change.path, change.text.as_bytes())
                        .unwrap_or_else(|e| fail(io_error(change.path.display(), e)));
                }
            }
            if changes.is_empty() {
                println!("Rewrite OK (no edits)");
            }
        }
        Commands::Compile { target, input, out } => match target.as_str() {
            "rust" => {
                lignin_codegen::compile_codegen_to_dir(&input, &out).unwrap_or_else(|e| {
                    eprintln!("compile error: {e}");
                    std::process::exit(1);
                });
                println!("Compiled {} to Rust in {}", input.display(), out.display());
            }
            "wasm" => {
                lignin_codegen::compile_codegen_wasm_to_file(&input, &out).unwrap_or_else(|e| {
                    eprintln!("compile error: {e}");
                    std::process::exit(1);
                });
                println!(
                    "Compiled {} to WebAssembly in {}",
                    input.display(),
                    out.display()
                );
            }
            other => {
                eprintln!("unsupported target `{other}` (supported: rust | wasm)");
                std::process::exit(1);
            }
        },
    }
}
