#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod aot_cases;
mod audit;
mod bench_report;
#[cfg(feature = "tree-sitter")]
mod bench_tree_sitter;
mod bindings;
#[cfg(test)]
mod lexer;
#[cfg(test)]
mod list_edits;
mod stages;
mod verify_corpus;
mod verify_lir;
mod verify_tree_sitter;

use std::fmt::Display;
use std::path::{Path, PathBuf};

use lignin_bootstrap_stage0::{grammar_packages, grammar_paths};
use lignin_lang_lig::ast::static_token_text;
use sha2::{Digest, Sha256};

const HELP: &str = "\
Usage: cargo xtask [COMMAND]

Commands:
  verify-fixpoint  Check bootstrap and generated source consistency (default)
  verify-corpus    Check standard libraries, workspace Rust sources and malformed inputs
                   Limit the run with --go, --python, --rust or --fuzz
  verify-tree-sitter <root> [--all-targets] [--language name,...]
                   Check local Tree-sitter corpora
  verify-lir       Compare the Rust, Cranelift and WebAssembly parsers
  bootstrap        Generate the Stage 0 parser under target/bootstrap/stage0
  codegen          Regenerate the checked-in Rust sources for the bundled grammars
  bench-tree-sitter  Compare bundled parsers with Tree-sitter (cargo bench-tree-sitter --help)
  bench-report     Measure parser throughput, memory use and incremental analysis
  bench-audit      Run workspace benchmarks (see bench-audit --help)";

trait ExpectIo<T> {
    fn expect_io(self, context: impl Display) -> T;
}

impl<T> ExpectIo<T> for std::io::Result<T> {
    #[track_caller]
    fn expect_io(self, context: impl Display) -> T {
        match self {
            Ok(value) => value,
            Err(error) => panic!("{}", lignin_base::diag::io_error(context, error)),
        }
    }
}

fn read_source(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    std::fs::read_to_string(path).expect_io(path.display())
}

fn target_dir(root: &std::path::Path) -> std::path::PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(|dir| root.join(dir))
        .unwrap_or_else(|| root.join("target"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn sha256_file(path: &Path) -> String {
    let bytes = std::fs::read(path).expect_io(path.display());
    let mut h = Sha256::new();
    h.update(&bytes);
    format!("{:x}", h.finalize())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("verify-fixpoint");
    let root = repo_root();
    let (grammar_path, generated_dir) = grammar_paths(&root, "lig");

    match cmd {
        "-h" | "--help" => println!("{HELP}"),
        "bootstrap" => {
            let out_dir = target_dir(&root).join("bootstrap/stage0");
            lignin_bootstrap_stage0::compile_stage0_to_dir(&grammar_path, &out_dir)
                .unwrap_or_else(|e| panic!("Stage 0 bootstrap failed: {e}"));
            println!("Stage 0 wrote Rust files to {}", out_dir.display());
        }
        "codegen" => {
            for name in grammar_packages(&root).expect_io("grammars") {
                let (source, out) = grammar_paths(&root, &name);
                lignin_codegen::compile_codegen_to_dir(&source, &out)
                    .unwrap_or_else(|e| panic!("codegen failed for {name}: {e}"));
                println!("Generated Rust files in {}", out.display());
            }
            bindings::declarations(&root, false).expect("generate host type declarations");
        }
        "verify-fixpoint" => {
            let s0_dir = target_dir(&root).join("bootstrap/stage0");
            let s1_dir = target_dir(&root).join("bootstrap/stage1");
            let s2_dir = target_dir(&root).join("bootstrap/stage2");

            // Stage 0 must reuse form decoding, DFA construction and FIRST/FOLLOW analysis.
            let stage0_src = read_source(root.join("crates/lignin-bootstrap-stage0/src/lib.rs"));
            for forbidden in [
                "CompiledDfa",
                "first_sets",
                "follow_sets",
                "lower_pratt",
                "LirStmt::",
            ] {
                if stage0_src.contains(forbidden) {
                    eprintln!(
                        "Stage 0 structural violation: found `{forbidden}` in lignin-bootstrap-stage0/src/lib.rs"
                    );
                    std::process::exit(1);
                }
            }
            println!(
                "Stage 0 structural purity (zero DFA/FIRST-FOLLOW/form-decoding duplication): OK"
            );

            lignin_bootstrap_stage0::compile_stage0_to_dir(&grammar_path, &s0_dir)
                .unwrap_or_else(|e| panic!("Stage 0 compilation failed: {e}"));
            stages::build(&root, 1, &s0_dir, &s1_dir, &grammar_path)
                .unwrap_or_else(|e| panic!("Stage 1 compilation failed: {e}"));
            stages::build(&root, 2, &s1_dir, &s2_dir, &grammar_path)
                .unwrap_or_else(|e| panic!("Stage 2 compilation failed: {e}"));

            let files = ["ast.rs", "parser_lir.rs", "sem_tables.rs"];
            let mut ok = true;
            for f in files {
                let h0 = sha256_file(&s0_dir.join(f));
                let h1 = sha256_file(&s1_dir.join(f));
                let h2 = sha256_file(&s2_dir.join(f));
                let hg = sha256_file(&generated_dir.join(f));
                println!("{f}:");
                println!("  stage0:    {h0}");
                println!("  stage1:    {h1}");
                println!("  stage2:    {h2}");
                println!("  generated: {hg}");
                if !(h0 == h1 && h1 == h2 && h2 == hg) {
                    eprintln!("MISMATCH in {f}");
                    ok = false;
                }
            }

            let packages = grammar_packages(&root).expect_io("grammars");
            let mut registered: Vec<_> = lignin_bundled::LANGUAGES
                .iter()
                .map(|lang| lang.name)
                .collect();
            registered.sort_unstable();
            assert_eq!(
                packages, registered,
                "grammar packages and bundled registry disagree"
            );
            for name in packages.iter().filter(|name| name.as_str() != "lig") {
                let (gpath, gdir) = grammar_paths(&root, name);
                let tmp_dir = target_dir(&root).join(format!("bootstrap/verify_{name}"));
                lignin_codegen::compile_codegen_to_dir(&gpath, &tmp_dir)
                    .unwrap_or_else(|e| panic!("codegen verify failed for {name}: {e}"));
                let mut matches = true;
                for f in files {
                    let h_fresh = sha256_file(&tmp_dir.join(f));
                    let h_checked = sha256_file(&gdir.join(f));
                    if h_fresh != h_checked {
                        eprintln!(
                            "MISMATCH in {name}/{f}: checked-in {h_checked} != fresh {h_fresh}"
                        );
                        matches = false;
                    }
                }
                if matches {
                    println!("Generated {name} sources match the checked-in files");
                }
                ok &= matches;
            }

            bindings::declarations(&root, true).expect("verify host type declarations");
            // 100% lossless round-trip & 0 diagnostics on grammars/lig/lig.lig
            let src = read_source(&grammar_path);
            let tree = lignin_lang_lig::parse_lig(&src);
            if !tree.diagnostics.is_empty() {
                eprintln!(
                    "lig.lig: {}",
                    lignin_base::diag::format_errors(&tree.diagnostics)
                );
                ok = false;
            }
            let rt = tree.live_root.text(static_token_text);
            if rt != src {
                eprintln!(
                    "lossless round-trip failed on lig.lig (len {} vs {})",
                    rt.len(),
                    src.len()
                );
                ok = false;
            }

            // Full-syntax parity check: Stage 0 vs Stage 1 on a rich stateless/layout `.lig` sample
            let sample = r#"
(grammar sample
  (asi :mode lexical :token SEMI :triggers (IDENT))
  (lexer
    (virtual-token INDENT DEDENT NEWLINE)
    (mode default
      (trivia WS #rx"[ \t]+" :kind space )
      (trivia PHYS_NL #rx"\r?\n" :kind newline :newline true)
      (token IDENT #rx"[a-zA-Z_][a-zA-Z0-9_]*")
      (token COLON ":")
      (token SEMI ";")
      (token LPAREN "(")
      (token RPAREN ")"))
    (mode inner :extends default
      (token INNER_ID #rx"[a-z]+")))
  (node BlockSuite
    (@layout-block :metric dual-tab8 :rule strict-greater :open INDENT :close DEDENT :on-misalign converge-top)
    (field stmts (+ IDENT)))
  (node FuncDef
    (@boundary :mode erased :target body :anchor name)
    (@contributes-interface)
    (field name IDENT) "(" (with-lex-mode inner IDENT) ")" ":" (field body BlockSuite))
  (pratt Expr
    (:ctx (restricted bool false) (multiline bool false))
    (:line-continuation multiline)
    (atom IDENT)
    (prec (infix 40 :assoc left :unless restricted AddOp "+")))
  (template stmt-end ()
    (alt ";" (virtual NEWLINE :anchor before-trivia :when (or (has-preceding-newline) (at-eof) (at-layout-close)))))
  (impl FunctionDecl :for FuncDef
    (fn name () :ret Identifier (. self name)))
  (scope default (export FuncDef name))
  (typing default (annotation FuncDef name)))
"#;
            let ir0 = lignin_bootstrap_stage0::decode_stage0(sample).expect("stage0 decode sample");
            let ir1 = lignin_codegen::decode_codegen(sample).expect("stage1 decode sample");
            if ir0 != ir1 {
                eprintln!(
                    "SurfaceGrammarIr mismatch between Stage 0 and Stage 1 on full-syntax sample!"
                );
                ok = false;
            } else {
                println!("Full-syntax parity (Stage 0 == Stage 1): OK");
            }

            // Check dependency direction separately from the unified workspace build.
            stages::check_dependency_boundaries(&root, &packages)
                .expect_io("dependency check failed");
            let check_all = std::process::Command::new("cargo")
                .args(["check", "--locked", "--workspace", "--all-features"])
                .current_dir(&root)
                .status()
                .expect_io("could not run cargo check --all-features");
            if !check_all.success() {
                eprintln!("cargo check --workspace --all-features failed");
                ok = false;
            }
            for name in packages {
                let pkg = format!("lignin-lang-{name}");
                let check_no_def = std::process::Command::new("cargo")
                    .args(["check", "--locked", "-p", &pkg, "--no-default-features"])
                    .current_dir(&root)
                    .status()
                    .expect_io("could not run cargo check --no-default-features");
                if !check_no_def.success() {
                    eprintln!("cargo check -p {pkg} --no-default-features failed");
                    ok = false;
                }
            }

            if !ok {
                std::process::exit(1);
            }
            println!(
                "Fixpoint verification PASSED (Stage 0 == Stage 1 == Stage 2 == src/generated/, 0 diagnostics, 100% lossless, feature gates OK)."
            );
        }
        "verify-tree-sitter" => {
            let Some(dir) = args.get(2) else {
                eprintln!("{HELP}");
                std::process::exit(2);
            };
            let mut all = false;
            let mut languages = None;
            let mut options = &args[3..];
            while !options.is_empty() {
                match options {
                    [flag, rest @ ..] if flag == "--all-targets" && !all => {
                        all = true;
                        options = rest;
                    }
                    [flag, names, rest @ ..] if flag == "--language" && languages.is_none() => {
                        languages = Some(names.as_str());
                        options = rest;
                    }
                    _ => {
                        eprintln!("{HELP}");
                        std::process::exit(2);
                    }
                }
            }
            if !verify_tree_sitter::run(Path::new(dir), all, languages) {
                std::process::exit(1);
            }
        }
        "verify-lir" => {
            if !verify_lir::run_verify_lir(&grammar_path) {
                std::process::exit(1);
            }
        }
        "verify-corpus" => {
            let filter = args.get(2).map(String::as_str);
            if !verify_corpus::run_verify_corpus(&root, filter) {
                std::process::exit(1);
            }
        }
        "audit-bindings" => audit::bindings(Path::new(&args[2])),
        "audit-scan" => audit::scan(
            Path::new(&args[2]),
            &args[3],
            args.get(4).map(|s| s.parse().unwrap()).unwrap_or_default(),
        ),
        "bench-tree-sitter" => {
            #[cfg(feature = "tree-sitter")]
            if let Err(message) = bench_tree_sitter::run(&args[1..]) {
                eprintln!("{message}");
                std::process::exit(1);
            }
            #[cfg(not(feature = "tree-sitter"))]
            {
                eprintln!(
                    "Run cargo bench-tree-sitter to enable the Tree-sitter dependencies and release optimizations."
                );
                std::process::exit(2);
            }
        }
        "bench-audit" => {
            let status = std::process::Command::new("python")
                .arg(repo_root().join("xtask/benchmarks/audit.py"))
                .arg(std::env::current_exe().expect_io("could not locate xtask"))
                .args(&args[2..])
                .status()
                .expect_io("could not run the Python audit benchmark");
            if !status.success() {
                std::process::exit(1);
            }
        }
        "bench-scan" => bench_report::bench_scan(std::path::Path::new(&args[2])),
        "bench-report" => {
            bench_report::run_bench_report();
        }
        other => {
            eprintln!("Unknown xtask command `{other}`\n\n{HELP}");
            std::process::exit(1);
        }
    }
}
