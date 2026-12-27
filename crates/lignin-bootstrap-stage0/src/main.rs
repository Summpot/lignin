//! Stage 0 CLI binary: compiles `.lig` files to a target directory without depending on `lignin-lang-*`.

use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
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
            lignin_bootstrap_stage0::compile_stage0_to_dir(&root.join(gpath), &root.join(gdir))
                .unwrap_or_else(|e| panic!("stage0 failed for {gpath}: {e}"));
            println!("Stage 0 generated {gdir}");
        }
        return;
    }
    if args.len() != 3 {
        eprintln!("Usage: lignin-bootstrap-stage0 <grammar.lig> <out-dir> | --all");
        std::process::exit(1);
    }
    lignin_bootstrap_stage0::compile_stage0_to_dir(
        &PathBuf::from(&args[1]),
        &PathBuf::from(&args[2]),
    )
    .expect("stage0 compile failed");
}
