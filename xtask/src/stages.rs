//! Build the grammar compiler against the generated sources of the preceding
//! stage in an independent Cargo workspace. The checked-in frontend is never
//! on a staged compiler's dependency path.
use std::{fs, io, path::Path, process::Command};

const DRIVER: &str = r#"
fn main(){
    let mut args=std::env::args_os().skip(1);
    let path=std::path::PathBuf::from(args.next().unwrap());
    let out=std::path::PathBuf::from(args.next().unwrap());
    let source=std::fs::read_to_string(&path).unwrap();
    let tree=lignin_lang_lig::parse_lig(&source);
    assert!(tree.diagnostics.is_empty(),"{:?}",tree.diagnostics);
    assert_eq!(tree.live_root.text(lignin_lang_lig::ast::static_token_text),source);
    lignin_codegen::compile_codegen_to_dir(&path,&out).unwrap();
}
"#;

pub fn build(
    root: &Path,
    stage: u8,
    previous: &Path,
    output: &Path,
    grammar: &Path,
) -> io::Result<()> {
    let work = crate::target_dir(root).join(format!("bootstrap/compiler{stage}"));
    let generated = work.join("grammars/lig/src/generated");
    fs::create_dir_all(&generated)?;
    fs::create_dir_all(work.join("src"))?;
    fs::create_dir_all(work.join("crates/lignin-codegen/src"))?;
    for file in ["parser_lir.rs", "sem_tables.rs", "ast.rs"] {
        fs::copy(previous.join(file), generated.join(file))?;
    }
    for file in [
        "crates/lignin-codegen/Cargo.toml",
        "crates/lignin-codegen/src/lib.rs",
        "grammars/lig/Cargo.toml",
        "grammars/lig/src/lib.rs",
        "grammars/lig/src/generated/mod.rs",
        "Cargo.lock",
    ] {
        fs::copy(root.join(file), work.join(file))?;
    }
    let source = fs::read_to_string(root.join("Cargo.toml"))?;
    let mut manifest = format!(
        r#"[workspace]
resolver = "3"
members = ["crates/lignin-codegen", "grammars/lig"]
[package]
name = "lig-stage-{stage}"
version.workspace = true
edition.workspace = true
[dependencies]
lignin-lang-lig.workspace = true
lignin-codegen.workspace = true
[profile.dev]
debug = 0
"#
    );
    let packages = [
        fs::read_to_string(work.join("crates/lignin-codegen/Cargo.toml"))?,
        fs::read_to_string(work.join("grammars/lig/Cargo.toml"))?,
    ];
    let mut dependencies = false;
    for line in source
        .lines()
        .skip_while(|l| l.trim() != "[workspace.package]")
        .take_while(|l| !l.starts_with("[profile."))
    {
        if line == "[workspace.dependencies]" {
            dependencies = true;
        }
        if dependencies
            && let Some((name, _)) = line.split_once(" = ")
            && name != "lignin-codegen"
            && !packages.iter().any(|pkg| {
                pkg.lines().any(|dep| {
                    dep.strip_prefix(name).is_some_and(|tail| {
                        tail.starts_with(".workspace") || tail.starts_with(" = { workspace")
                    })
                })
            })
        {
            continue;
        }
        if line.starts_with("lignin-lang-lig =") || line.starts_with("lignin-codegen =") {
            manifest.push_str(line);
        } else {
            let crates = root.join("crates").to_string_lossy().replace('\\', "/");
            manifest.push_str(&line.replace("path = \"crates/", &format!("path = \"{crates}/")));
        }
        manifest.push('\n');
    }
    fs::write(work.join("Cargo.toml"), manifest)?;
    fs::write(work.join("src/main.rs"), DRIVER)?;
    let status = Command::new("cargo")
        .current_dir(&work)
        .args(["run", "--offline", "--quiet", "--"])
        .arg(grammar)
        .arg(output)
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "stage {stage} exited with {status}"
        )));
    }
    println!("Stage {stage} rebuilt and parsed lig.lig losslessly with zero diagnostics");
    Ok(())
}

fn check_dependencies(
    root: &Path,
    package: &str,
    features: &[&str],
    forbidden: impl Fn(&str) -> bool,
) -> io::Result<()> {
    let tree = Command::new("cargo")
        .current_dir(root)
        .args([
            "tree",
            "--locked",
            "-p",
            package,
            "--prefix",
            "none",
            "--edges",
            "normal,build",
        ])
        .args(features)
        .output()?;
    if !tree.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&tree.stderr).to_string(),
        ));
    }
    let deps = String::from_utf8_lossy(&tree.stdout);
    for name in deps
        .lines()
        .filter_map(|line| line.split_whitespace().next())
    {
        if name != package && forbidden(name) {
            return Err(io::Error::other(format!(
                "unexpected dependency of {package} {features:?}: {name}"
            )));
        }
    }
    Ok(())
}

pub fn check_dependency_boundaries(root: &Path, languages: &[String]) -> io::Result<()> {
    check_dependencies(root, "lignin-cli", &[], |name| {
        matches!(
            name,
            "mimalloc" | "libmimalloc-sys" | "lignin-wasm" | "lignin-lir-cranelift" | "lignin-ffi"
        ) || name.starts_with("wasmtime")
            || name.starts_with("cranelift-")
    })?;
    let frontend = |name: &str| name == "lignin-bundled" || name.starts_with("lignin-lang-");
    check_dependencies(root, "lignin-db", &["--all-features"], frontend)?;
    for language in languages {
        let package = format!("lignin-lang-{language}");
        check_dependencies(root, &package, &["--no-default-features"], |name| {
            frontend(name) || matches!(name, "lignin-db" | "lignin-ql" | "lignin-sem")
        })?;
        check_dependencies(root, &package, &["--features", "workspace"], frontend)?;
    }
    println!("Verified default CLI, core and frontend dependency boundaries");
    Ok(())
}
