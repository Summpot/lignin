//! Compiles `.lig` files with the Stage 0 reader, independently of the generated frontends.

use std::path::PathBuf;

const HELP: &str = "\
Compile a Lignin grammar to Rust with the Stage 0 reader.

Usage: lignin-bootstrap-stage0 <grammar.lig> <out-dir>
       lignin-bootstrap-stage0 --all

Options:
  --all       Regenerate the Rust sources for all bundled grammars
  -h, --help  Print help";

fn main() {
    if let Err(message) = run() {
        eprintln!("Stage 0 compilation failed: {message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 2 && matches!(args[1].as_str(), "-h" | "--help") {
        println!("{HELP}");
        return Ok(());
    }
    if args.len() == 2 && args[1] == "--all" {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root")
            .to_path_buf();
        for (gpath, gdir) in [
            ("grammars/lig/lig.lig", "crates/lignin-lang-lig/src/generated"),
            (
                "grammars/python/python.lig",
                "crates/lignin-lang-python/src/generated",
            ),
            ("grammars/go/go.lig", "crates/lignin-lang-go/src/generated"),
        ] {
            lignin_bootstrap_stage0::compile_stage0_to_dir(&root.join(gpath), &root.join(gdir))?;
            println!("Stage 0 wrote Rust files to {gdir}");
        }
        return Ok(());
    }
    if args.len() != 3 {
        eprintln!("{HELP}");
        std::process::exit(1);
    }
    lignin_bootstrap_stage0::compile_stage0_to_dir(
        &PathBuf::from(&args[1]),
        &PathBuf::from(&args[2]),
    )
}
