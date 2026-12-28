#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use lignin_base::{LanguageId, LineIndex, TextSize};
use lignin_db::{DatalogSession, DiskCache, LigninConfig, RootKind, Vfs, Workspace};
use lignin_ffi::TargetFile;
use lignin_ql::FactValue;
mod plugins;

#[derive(Parser)]
#[command(
    name = "lignin",
    about = "Lignin multi-language frontend & static analysis CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Parse and check syntax diagnostics for a file or workspace directory
    Check {
        path: PathBuf,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
        #[arg(long)]
        probe_toolchain: bool,
    },
    /// Run a LigninQL (.ligq) query file against a target file or directory
    Query {
        query_file: PathBuf,
        target: PathBuf,
        #[arg(long)]
        cache_dir: Option<PathBuf>,
    },
    /// Run a LigninQL (.ligq) rewrite/codemod against a target file (dry-run diff by default)
    Rewrite {
        rewrite_file: PathBuf,
        target: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// Compile a .lig grammar file to pure Rust generated files or a standard .wasm module
    Compile {
        #[arg(long, default_value = "rust")]
        target: String,
        input: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
    },
}

fn make_workspace(cache_dir: Option<&Path>) -> Workspace {
    let mut ws = lignin_ffi::builtin_workspace();
    if let Some(dir) = cache_dir {
        let db_path = dir.join("cache.redb");
        let cache = DiskCache::open(&db_path)
            .unwrap_or_else(|e| fail(format!("{}: {e}", db_path.display())));
        ws.attach_disk_cache(Arc::new(cache));
    }
    ws
}

fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    std::process::exit(1)
}

fn read_program(path: &Path) -> lignin_ql::LigqProgram {
    let source =
        std::fs::read_to_string(path).unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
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
        Err(e) => fail(format!("{}: {e}", config_file.display())),
    };
    let mut extensions = BTreeMap::from([
        ("lig".to_string(), LanguageId(0)),
        ("py".to_string(), LanguageId(1)),
        ("pyi".to_string(), LanguageId(1)),
        ("go".to_string(), LanguageId(2)),
    ]);
    plugins::register(ws, root, &config.plugins, &mut extensions).unwrap_or_else(|e| fail(e));
    let mut paths = Vec::new();
    if target.is_dir() {
        let mut roots: Vec<_> = config.roots.iter().map(|r| root.join(r)).collect();
        if roots.is_empty() {
            roots.push(root.to_path_buf());
        }
        for dir in roots {
            paths.extend(
                Vfs::discover_paths(&dir, &config.ignore)
                    .unwrap_or_else(|e| fail(format!("{}: {e}", dir.display()))),
            );
        }
        paths.sort();
        paths.dedup();
    } else {
        paths.push(target.to_path_buf());
    }
    let mut manifests = vec!["go.mod", "go.work", "pyproject.toml", "setup.cfg"];
    if config
        .plugins
        .iter()
        .any(|p| p.hook.as_deref() == Some("project"))
    {
        manifests = plugins::PROJECT_MANIFESTS.to_vec();
        manifests.push("lignin.toml");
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
            metadata.push(std::fs::canonicalize(&path).unwrap_or_else(|e| fail(e)));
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
        .unwrap_or_else(|e| fail(format!("{}: {e}", target.display())));
    ws.discover_project(root, &metadata, &config.to_target_profile())
        .unwrap_or_else(|e| fail(e));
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
            .flat_map(|u| u.files.iter().chain(u.test_overlay_files.iter()).copied())
            .collect();
        drop(snap);
        let mut excluded = Vec::new();
        files.retain(|(file, _, lang)| {
            if lang.0 == 2 && !included.contains(file) {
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

fn probe_external_toolchain() {
    if let Ok(out) = Command::new("go")
        .args(["env", "GOROOT", "GOMODCACHE"])
        .output()
        && out.status.success()
    {
        let txt = String::from_utf8_lossy(&out.stdout);
        let mut lines = txt.lines();
        if let (Some(goroot), Some(modcache)) = (lines.next(), lines.next()) {
            println!("toolchain[go]: GOROOT={goroot} GOMODCACHE={modcache}");
        }
    }
    if let Ok(out) = Command::new("python")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        && out.status.success()
    {
        println!(
            "toolchain[python]: {}",
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Check {
            path,
            cache_dir,
            probe_toolchain,
        } => {
            if probe_toolchain {
                probe_external_toolchain();
            }
            let mut ws = make_workspace(cache_dir.as_deref());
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
                        .unwrap_or_else(|e| fail(format!("{}: {e:?}", os_path.display())));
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
                println!("OK: {} file(s) checked (0 errors)", files.len());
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
            load_target_files(&mut ws, &target);
            let snap = ws.snapshot();
            let session = DatalogSession::run_program(&snap, &prog)
                .unwrap_or_else(|e| fail(format!("datalog error: {e}")));
            let engine = &session.engine;
            let interns = &session.bridge.interns;
            let mut total_hits = 0usize;
            for q in &prog.queries {
                let hits = engine.relation(&q.rule.head.predicate);
                let mut cids = Vec::new();
                for h in &hits {
                    if let Some(FactValue::Ast(sid)) = h.0.first()
                        && let Some(cid) = interns.resolve_canonical(*sid)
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
                total_hits += hits.len();
            }
            println!(
                "Query OK on {} ({} queries evaluated, {} hits)",
                target.display(),
                prog.queries.len(),
                total_hits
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
                lignin_ffi::rewrite::plan(&mut ws, &files, &prog).unwrap_or_else(|e| fail(e));
            if apply {
                for change in &changes {
                    let path = &change.path;
                    let bytes = std::fs::read(path)
                        .unwrap_or_else(|e| fail(format!("{}: {e}", path.display())));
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
                        .unwrap_or_else(|e| fail(format!("{}: {e}", change.path.display())));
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
                println!("Compiled (rust) {} -> {}", input.display(), out.display());
            }
            "wasm" => {
                lignin_codegen::compile_codegen_wasm_to_file(&input, &out).unwrap_or_else(|e| {
                    eprintln!("compile error: {e}");
                    std::process::exit(1);
                });
                println!("Compiled (wasm) {} -> {}", input.display(), out.display());
            }
            other => {
                eprintln!("unsupported target `{other}` (supported: rust | wasm)");
                std::process::exit(1);
            }
        },
    }
}
