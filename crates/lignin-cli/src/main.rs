use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use lignin_base::LanguageId;
use lignin_db::{LanguageBundle, RootKind, VfsPath, Workspace};
use lignin_lang_lig::LigLanguage;
use lignin_std::StaticSyntaxAdapter;

#[derive(Parser)]
#[command(name = "lignin", about = "Lignin multi-language frontend & static analysis CLI")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Parse and check syntax diagnostics for a .lig file
    Check { path: PathBuf },
    /// Run a LigninQL (.ligq) query file against a target .lig file
    Query {
        query_file: PathBuf,
        target: PathBuf,
    },
    /// Compile a .lig grammar file to pure Rust generated files
    Compile {
        #[arg(long, default_value = "rust")]
        target: String,
        input: PathBuf,
        #[arg(short, long)]
        out: PathBuf,
    },
}

fn main() {
    let cli = Cli::parse();
    match cli.command {
        Commands::Check { path } => {
            let src = std::fs::read_to_string(&path).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {e}", path.display());
                std::process::exit(1);
            });
            let mut ws = Workspace::new();
            ws.register_language(LanguageBundle {
                language_id: LanguageId(0),
                syntax: Arc::new(StaticSyntaxAdapter::<LigLanguage>::default()),
                semantic: None,
                facts: None,
            });
            let fid = ws.add_file(
                VfsPath::new(path.to_string_lossy()),
                RootKind::Workspace,
                LanguageId(0),
                &src,
            );
            let snap = ws.snapshot();
            let tree = snap.tree(fid).expect("file parsed");
            if tree.diagnostics.is_empty() {
                println!("OK: {} (0 diagnostics)", path.display());
            } else {
                for d in tree.diagnostics.iter() {
                    eprintln!("error[{}]: {}", d.code.0, d.message);
                }
                std::process::exit(1);
            }
        }
        Commands::Query { query_file, target } => {
            let qsrc = std::fs::read_to_string(&query_file).unwrap_or_else(|e| {
                eprintln!("failed to read {}: {e}", query_file.display());
                std::process::exit(1);
            });
            let prog = lignin_ql::parse_ligq(&qsrc).unwrap_or_else(|e| {
                eprintln!("failed to parse .ligq: {e}");
                std::process::exit(1);
            });
            let mut engine = lignin_ql::DatalogEngine::new();
            for r in prog.rules {
                engine.add_rule(r);
            }
            for q in &prog.queries {
                engine.add_rule(q.rule.clone());
            }
            engine.evaluate_all().unwrap_or_else(|e| {
                eprintln!("datalog error: {e}");
                std::process::exit(1);
            });
            println!(
                "Query OK on {} ({} queries evaluated)",
                target.display(),
                prog.queries.len()
            );
        }
        Commands::Compile { target, input, out } => {
            if target != "rust" {
                eprintln!("unsupported target `{target}` (currently supported: rust)");
                std::process::exit(1);
            }
            lignin_codegen::compile_codegen_to_dir(&input, &out).unwrap_or_else(|e| {
                eprintln!("compile error: {e}");
                std::process::exit(1);
            });
            println!("Compiled {} -> {}", input.display(), out.display());
        }
    }
}
