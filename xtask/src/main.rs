use std::path::{Path, PathBuf};

use lignin_lang_lig::ast::static_token_text;
use sha2::{Digest, Sha256};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn sha256_file(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("failed reading {path:?}: {e}"));
    let mut h = Sha256::new();
    h.update(&bytes);
    format!("{:x}", h.finalize())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("verify-fixpoint");
    let root = repo_root();
    let grammar_path = root.join("grammars/lig/lig.lig");
    let generated_dir = root.join("crates/lignin-lang-lig/src/generated");

    match cmd {
        "bootstrap" => {
            let out_dir = root.join("target/bootstrap/stage0");
            lignin_bootstrap_stage0::compile_stage0_to_dir(&grammar_path, &out_dir)
                .expect("stage0 bootstrap failed");
            println!("Stage 0 generated into {}", out_dir.display());
        }
        "codegen" => {
            lignin_codegen::compile_codegen_to_dir(&grammar_path, &generated_dir)
                .expect("codegen failed");
            println!("Codegen updated {}", generated_dir.display());
        }
        "verify-fixpoint" => {
            let s0_dir = root.join("target/bootstrap/stage0");
            let s1_dir = root.join("target/bootstrap/stage1");
            let s2_dir = root.join("target/bootstrap/stage2");

            lignin_bootstrap_stage0::compile_stage0_to_dir(&grammar_path, &s0_dir)
                .expect("stage0 failed");
            lignin_codegen::compile_codegen_to_dir(&grammar_path, &s1_dir)
                .expect("stage1 failed");
            lignin_codegen::compile_codegen_to_dir(&grammar_path, &s2_dir)
                .expect("stage2 failed");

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

            // 100% lossless round-trip & 0 diagnostics on grammars/lig/lig.lig
            let src = std::fs::read_to_string(&grammar_path).expect("read lig.lig");
            let tree = lignin_lang_lig::parse_lig(&src);
            if !tree.diagnostics.is_empty() {
                eprintln!("diagnostics on lig.lig: {:?}", tree.diagnostics);
                ok = false;
            }
            let rt = tree.live_root.text(static_token_text);
            if rt != src {
                eprintln!("lossless round-trip failed on lig.lig (len {} vs {})", rt.len(), src.len());
                ok = false;
            }

            // Full-syntax parity check: Stage 0 vs Stage 1 on a rich Python/Go-style `.lig` sample
            let sample = r#"
(grammar sample
  (lexer
    (mode default
      (trivia WS #rx"[ \t\r\n]+")
      (token IDENT #rx"[a-zA-Z_][a-zA-Z0-9_]*")
      (token COLON ":")
      (token LPAREN "(")
      (token RPAREN ")")))
  (filter PythonIndent
    (state
      (indents (Stack IndentFrame) (list (IndentFrame :col-8 0 :col-1 0)))
      (at-line-start bool true))
    (demote :on NEWLINE :when at-line-start (as-trivia token))
    (default (emit token)))
  (node FuncDef
    (@boundary :mode erased :target body :anchor name)
    (@contributes-interface)
    (field name IDENT) "(" ")" ":" (field body IDENT))
  (pratt Expr
    (:ctx (no-struct-lit bool false))
    (atom IDENT)
    (prec (infix 40 :assoc left AddOp "+")))
  (template sep (Item Sep)
    :pub true
    Item (* Sep Item))
  (impl FunctionDecl :for FuncDef
    (fn name () :ret Identifier (. self name)))
  (scope default (export FuncDef.name))
  (typing default (rule default)))
"#;
            let ir0 = lignin_bootstrap_stage0::decode_stage0(sample).expect("stage0 decode sample");
            let ir1 = lignin_codegen::decode_codegen(sample).expect("stage1 decode sample");
            if ir0 != ir1 {
                eprintln!("SurfaceGrammarIr mismatch between Stage 0 and Stage 1 on full-syntax sample!");
                ok = false;
            } else {
                println!("Full-syntax parity (Stage 0 == Stage 1): OK");
            }

            if !ok {
                std::process::exit(1);
            }
            println!("Fixpoint verification PASSED (Stage 0 == Stage 1 == Stage 2 == src/generated/, 0 diagnostics, 100% lossless).");
        }
        other => {
            eprintln!("unknown xtask command `{other}`. expected: bootstrap | codegen | verify-fixpoint");
            std::process::exit(1);
        }
    }
}
