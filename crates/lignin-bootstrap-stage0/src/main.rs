use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: lignin-bootstrap-stage0 <input.lig> <output_dir>");
        std::process::exit(1);
    }
    if let Err(err) = lignin_bootstrap_stage0::compile_stage0_to_dir(
        Path::new(&args[1]),
        Path::new(&args[2]),
    ) {
        eprintln!("stage0 error: {err}");
        std::process::exit(1);
    }
}
