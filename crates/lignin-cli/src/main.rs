use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use lignin_base::{BoundaryId, LanguageId, LineIndex, TextSize};
use lignin_db::{
    DiskCache, LanguageBundle, LigninConfig, RootKind, Vfs, Workspace,
};
use lignin_lang_go::{GoLanguage, ast as go_ast};
use lignin_lang_lig::{LigLanguage, ast as lig_ast};
use lignin_lang_python::{PythonLanguage, ast as py_ast};
use lignin_ql::{
    BoundaryInternTable, DatalogEngine, FactValue, NewlineFilterKind, RewriteContext,
    SessionAgnosticFactSink, SourceEncodingGuard, execute_rewrite_plan, load_slice_into_engine,
    plan_active_predicates, pred_key, project_cfg_facts,
};
use lignin_sem::{BodyCfg, CfgSyntaxKinds, SemanticBuildCtx, StaticSemanticLanguage, TableDrivenSemanticDriver};
use lignin_std::StaticSyntaxAdapter;
use lignin_syntax::LocalAstIdMap;

#[derive(Parser)]
#[command(name = "lignin", about = "Lignin multi-language frontend & static analysis CLI")]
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

fn go_cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        block_kinds: vec![go_ast::SyntaxKind::Block as u16],
        branch_kinds: vec![
            go_ast::SyntaxKind::IfStmt as u16,
            go_ast::SyntaxKind::SwitchStmt as u16,
        ],
        loop_kinds: vec![go_ast::SyntaxKind::ForStmt as u16],
        return_kinds: vec![go_ast::SyntaxKind::ReturnStmt as u16],
        jump_kinds: vec![go_ast::SyntaxKind::BranchStmt as u16],
        unconditional_cleanup_kinds: vec![go_ast::SyntaxKind::DeferStmt as u16],
        case_kinds: vec![go_ast::SyntaxKind::CaseClause as u16],
        fallthrough_token_kinds: vec![go_ast::SyntaxKind::KwFallthrough as u16],
        break_token_kinds: vec![go_ast::SyntaxKind::KwBreak as u16],
        continue_token_kinds: vec![go_ast::SyntaxKind::KwContinue as u16],
        stmt_kinds: vec![
            go_ast::SyntaxKind::SimpleStmt as u16,
            go_ast::SyntaxKind::VarDecl as u16,
            go_ast::SyntaxKind::CallExpr as u16,
        ],
        ..Default::default()
    }
}

fn py_cfg_kinds() -> CfgSyntaxKinds {
    CfgSyntaxKinds {
        block_kinds: vec![
            py_ast::SyntaxKind::BlockSuite as u16,
            py_ast::SyntaxKind::SingleLineSuite as u16,
        ],
        branch_kinds: vec![
            py_ast::SyntaxKind::IfStmt as u16,
            py_ast::SyntaxKind::MatchStmt as u16,
        ],
        loop_kinds: vec![
            py_ast::SyntaxKind::ForStmt as u16,
            py_ast::SyntaxKind::WhileStmt as u16,
        ],
        return_kinds: vec![
            py_ast::SyntaxKind::ReturnStmt as u16,
            py_ast::SyntaxKind::RaiseStmt as u16,
        ],
        scoped_cleanup_kinds: vec![py_ast::SyntaxKind::WithStmt as u16],
        exception_kinds: vec![py_ast::SyntaxKind::TryStmt as u16],
        else_kinds: vec![
            py_ast::SyntaxKind::ElifClause as u16,
            py_ast::SyntaxKind::ElseClause as u16,
        ],
        except_kinds: vec![py_ast::SyntaxKind::ExceptClause as u16],
        finally_kinds: vec![py_ast::SyntaxKind::FinallyClause as u16],
        case_kinds: vec![py_ast::SyntaxKind::CaseBlock as u16],
        break_kinds: vec![py_ast::SyntaxKind::BreakStmt as u16],
        continue_kinds: vec![py_ast::SyntaxKind::ContinueStmt as u16],
        stmt_kinds: vec![
            py_ast::SyntaxKind::SimpleOrAssignStmt as u16,
            py_ast::SyntaxKind::CallExpr as u16,
        ],
        ..Default::default()
    }
}

fn make_workspace(cache_dir: Option<&Path>) -> Workspace {
    let mut ws = Workspace::new();
    if let Some(dir) = cache_dir {
        let db_path = dir.join("cache.redb");
        if let Ok(cache) = DiskCache::open(&db_path) {
            ws.attach_disk_cache(Arc::new(cache));
        }
    }
    ws.register_language(LanguageBundle {
        language_id: LanguageId(0),
        syntax: Arc::new(StaticSyntaxAdapter::<LigLanguage>::default()),
        semantic: Some(Arc::new(TableDrivenSemanticDriver::new(
            *LigLanguage::sem_fact_tables(),
            LigLanguage::scope_config().clone(),
        ))),
        facts: Some(Arc::new(lignin_lang_lig::fact_projector())),
        cfg_kinds: CfgSyntaxKinds::default(),
    });
    ws.register_language(LanguageBundle {
        language_id: LanguageId(1),
        syntax: Arc::new(StaticSyntaxAdapter::<PythonLanguage>::default()),
        semantic: Some(Arc::new(TableDrivenSemanticDriver::new(
            *PythonLanguage::sem_fact_tables(),
            PythonLanguage::scope_config().clone(),
        ))),
        facts: Some(Arc::new(lignin_lang_python::fact_projector())),
        cfg_kinds: py_cfg_kinds(),
    });
    ws.register_language(LanguageBundle {
        language_id: LanguageId(2),
        syntax: Arc::new(StaticSyntaxAdapter::<GoLanguage>::default()),
        semantic: Some(Arc::new(TableDrivenSemanticDriver::new(
            *GoLanguage::sem_fact_tables(),
            GoLanguage::scope_config().clone(),
        ))),
        facts: Some(Arc::new(lignin_lang_go::fact_projector())),
        cfg_kinds: go_cfg_kinds(),
    });
    ws
}

fn detect_lang(path: &Path) -> LanguageId {
    match path.extension().and_then(|s| s.to_str()) {
        Some("py" | "pyi") => LanguageId(1),
        Some("go") => LanguageId(2),
        _ => LanguageId(0),
    }
}

fn load_target_files(
    ws: &mut Workspace,
    target: &Path,
    extra_ignores: &[String],
) -> Vec<(lignin_base::FileId, PathBuf, LanguageId)> {
    let mut loaded = Vec::new();
    if target.is_dir() {
        let mut vfs = Vfs::new();
        if let Ok(ids) = vfs.load_directory(target, RootKind::Workspace, extra_ignores) {
            let snap = vfs.snapshot();
            for fid in ids {
                if let Some(entry) = snap.entry(fid)
                    && let Some(ref os_p) = entry.os_path
                {
                    let ext = os_p.extension().and_then(|s| s.to_str()).unwrap_or("");
                    if matches!(ext, "lig" | "py" | "pyi" | "go") {
                        let lang = detect_lang(os_p);
                        if let Ok(ws_fid) = ws.add_disk_file(os_p, RootKind::Workspace, lang) {
                            loaded.push((ws_fid, os_p.clone(), lang));
                        }
                    }
                }
            }
        }
    } else {
        let lang = detect_lang(target);
        match ws.add_disk_file(target, RootKind::Workspace, lang) {
            Ok(fid) => loaded.push((fid, target.to_path_buf(), lang)),
            Err(e) => {
                eprintln!("failed to read {}: {e}", target.display());
                std::process::exit(1);
            }
        }
    }
    loaded
}

fn probe_external_toolchain() {
    if let Ok(out) = Command::new("go").args(["env", "GOROOT", "GOMODCACHE"]).output()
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
            let cfg_ignores = if path.is_dir() {
                std::fs::read_to_string(path.join("lignin.toml"))
                    .ok()
                    .and_then(|s| LigninConfig::from_toml(&s).ok())
                    .map(|c| c.ignore)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            let mut ws = make_workspace(cache_dir.as_deref());
            let files = load_target_files(&mut ws, &path, &cfg_ignores);
            let snap = ws.snapshot();
            let mut total_diags = 0usize;

            for (fid, os_path, _lang) in &files {
                let Some(tree) = snap.tree(*fid) else {
                    continue;
                };
                if !tree.diagnostics.is_empty() {
                    let text = snap.vfs.text(*fid).unwrap_or_else(|| "".into());
                    let idx = LineIndex::new(&text);
                    for d in tree.diagnostics.iter() {
                        let lc = idx.line_col_utf8(TextSize(d.range.start.0));
                        eprintln!(
                            "{}:{}:{}: error[{}]: {}",
                            os_path.display(),
                            lc.line + 1,
                            lc.col + 1,
                            d.code.0,
                            d.message
                        );
                        total_diags += 1;
                    }
                }
            }

            if total_diags == 0 {
                println!("OK: {} file(s) checked (0 diagnostics)", files.len());
            } else {
                std::process::exit(1);
            }
        }
        Commands::Query {
            query_file,
            target,
            cache_dir,
        } => {
            let qsrc = std::fs::read_to_string(&query_file).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {e}", query_file.display());
                std::process::exit(1);
            });
            let prog = lignin_ql::parse_ligq(&qsrc).unwrap_or_else(|e| {
                eprintln!("failed to parse .ligq: {e}");
                std::process::exit(1);
            });
            let active = plan_active_predicates(&prog);
            let mut pred_names: BTreeMap<lignin_base::CanonicalPredicateKey, (String, u16)> =
                BTreeMap::new();
            for r in prog.rules.iter().chain(prog.queries.iter().map(|q| &q.rule)) {
                for a in &r.positive_body {
                    let ar = a.terms.len() as u16;
                    pred_names.insert(pred_key(&a.predicate, ar), (a.predicate.clone(), ar));
                }
                for n in &r.negated_body {
                    if !n.is_ne_constraint {
                        let ar = n.terms.len() as u16;
                        pred_names.insert(pred_key(&n.predicate, ar), (n.predicate.clone(), ar));
                    }
                }
            }

            let mut ws = make_workspace(cache_dir.as_deref());
            let files = load_target_files(&mut ws, &target, &[]);
            let snap = ws.snapshot();

            let mut engine = DatalogEngine::new();
            for r in &prog.rules {
                engine.add_rule(r.clone());
            }
            for q in &prog.queries {
                engine.add_rule(q.rule.clone());
            }

            let mut interns = BoundaryInternTable::new();
            for (fid, _os_path, lang) in &files {
                let Some(tree) = snap.tree(*fid) else {
                    continue;
                };
                let ast_ids = LocalAstIdMap::build(BoundaryId::ROOT, &tree.live_root);
                let ctx = SemanticBuildCtx {
                    file_id: *fid,
                    boundary_id: BoundaryId::ROOT,
                    ast_ids: &ast_ids,
                    interner: &ws.shared().interner,
                };
                let mut sink = SessionAgnosticFactSink::default();
                let bundle_opt = ws.shared().languages.read().get(lang).cloned();
                if let Some(bundle) = bundle_opt {
                    if let Some(ref projector) = bundle.facts {
                        projector.project_boundary_facts(&ctx, &tree.live_root, &active, &mut sink);
                    }
                    let cfg = BodyCfg::build_from_green(
                        BoundaryId::ROOT,
                        &tree.live_root,
                        &ast_ids,
                        &bundle.cfg_kinds,
                    );
                    project_cfg_facts(&cfg, &active, &mut sink);
                }
                let finalized = sink.finalize();
                for (pk, slice) in finalized {
                    if let Some((pname, _)) = pred_names.get(&pk) {
                        load_slice_into_engine(
                            &mut engine,
                            &mut interns,
                            *fid,
                            BoundaryId::ROOT,
                            pname,
                            &slice,
                        );
                    }
                }
            }

            engine.evaluate_all().unwrap_or_else(|e| {
                eprintln!("datalog error: {e}");
                std::process::exit(1);
            });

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
                let spans = snap.resolve_spans(&cids);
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
            let rsrc = std::fs::read_to_string(&rewrite_file).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {e}", rewrite_file.display());
                std::process::exit(1);
            });
            let prog = lignin_ql::parse_ligq(&rsrc).unwrap_or_else(|e| {
                eprintln!("failed to parse .ligq: {e}");
                std::process::exit(1);
            });
            let mut ws = make_workspace(None);
            let files = load_target_files(&mut ws, &target, &[]);
            let snap = ws.snapshot();
            for (fid, os_path, lang) in files {
                if !snap.vfs.allows_rewrite(fid) {
                    eprintln!("refusing to rewrite non-UTF-8 or read-only file {}", os_path.display());
                    std::process::exit(1);
                }
                let Some(tree) = snap.tree(fid) else {
                    continue;
                };
                let static_text: fn(u16) -> Option<&'static str> = match lang.0 {
                    1 => py_ast::static_token_text,
                    2 => go_ast::static_token_text,
                    _ => lig_ast::static_token_text,
                };
                let newline_filter = match lang.0 {
                    1 => NewlineFilterKind::LayoutBlock,
                    2 => NewlineFilterKind::LexicalAsi,
                    _ => NewlineFilterKind::None,
                };
                let ast_ids = LocalAstIdMap::build(BoundaryId::ROOT, &tree.live_root);
                let active = plan_active_predicates(&prog);
                let mut pred_names: BTreeMap<lignin_base::CanonicalPredicateKey, String> =
                    BTreeMap::new();
                for r in prog
                    .rules
                    .iter()
                    .chain(prog.rewrites.iter().map(|rw| &rw.when_rule))
                {
                    for a in &r.positive_body {
                        let ar = a.terms.len() as u16;
                        pred_names.insert(pred_key(&a.predicate, ar), a.predicate.clone());
                    }
                    for n in &r.negated_body {
                        if !n.is_ne_constraint {
                            let ar = n.terms.len() as u16;
                            pred_names.insert(pred_key(&n.predicate, ar), n.predicate.clone());
                        }
                    }
                }

                let mut engine = DatalogEngine::new();
                for r in &prog.rules {
                    engine.add_rule(r.clone());
                }
                for rw in &prog.rewrites {
                    engine.add_rule(rw.when_rule.clone());
                }
                let mut interns = BoundaryInternTable::new();
                let mut sink = SessionAgnosticFactSink::default();
                let sem_ctx = SemanticBuildCtx {
                    file_id: fid,
                    boundary_id: BoundaryId::ROOT,
                    ast_ids: &ast_ids,
                    interner: &ws.shared().interner,
                };
                if let Some(bundle) = ws.shared().languages.read().get(&lang).cloned() {
                    if let Some(ref projector) = bundle.facts {
                        projector.project_boundary_facts(
                            &sem_ctx,
                            &tree.live_root,
                            &active,
                            &mut sink,
                        );
                    }
                    let cfg = BodyCfg::build_from_green(
                        BoundaryId::ROOT,
                        &tree.live_root,
                        &ast_ids,
                        &bundle.cfg_kinds,
                    );
                    project_cfg_facts(&cfg, &active, &mut sink);
                }
                for (pk, slice) in sink.finalize() {
                    if let Some(pname) = pred_names.get(&pk) {
                        load_slice_into_engine(
                            &mut engine,
                            &mut interns,
                            fid,
                            BoundaryId::ROOT,
                            pname,
                            &slice,
                        );
                    }
                }
                engine.evaluate_all().unwrap_or_else(|e| {
                    eprintln!("datalog error during rewrite: {e}");
                    std::process::exit(1);
                });

                let parse_snippet = |snippet: &str| -> lignin_syntax::GreenSubtree {
                    match lang.0 {
                        1 => lignin_lang_python::parse_python(snippet).live_root,
                        2 => lignin_lang_go::parse_go(snippet).live_root,
                        _ => lignin_lang_lig::parse_lig(snippet).live_root,
                    }
                };
                let plan = lignin_ql::build_rewrite_plan_from_engine(
                    &prog.rewrites,
                    &engine,
                    &interns,
                    &tree.live_root,
                    &ast_ids,
                    static_text,
                    &parse_snippet,
                )
                .unwrap_or_else(|e| {
                    eprintln!("rewrite plan error: {e}");
                    std::process::exit(1);
                });

                let ctx = RewriteContext {
                    file_id: fid,
                    boundary_id: BoundaryId::ROOT,
                    file_path: &os_path.to_string_lossy(),
                    root: &tree.live_root,
                    ast_ids: &ast_ids,
                    static_text,
                    encoding: SourceEncodingGuard::Utf8,
                    newline_filter,
                    target_indent: None,
                    slot_metas: BTreeMap::new(),
                    node_bps: BTreeMap::new(),
                    expansion_map: None,
                    hygiene_verifier: None,
                    raw_lex_probe: None,
                };
                let res = execute_rewrite_plan(&ctx, &plan).unwrap_or_else(|e| {
                    eprintln!("rewrite error: {e}");
                    std::process::exit(1);
                });
                if !res.unified_diff.is_empty() {
                    print!("{}", res.unified_diff);
                    if apply {
                        std::fs::write(&os_path, &res.new_source).unwrap_or_else(|e| {
                            eprintln!("failed to write {}: {e}", os_path.display());
                            std::process::exit(1);
                        });
                    }
                } else {
                    println!(
                        "Rewrite OK: {} ({} rule(s) loaded, no edits)",
                        os_path.display(),
                        prog.rewrites.len()
                    );
                }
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
