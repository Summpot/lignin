//! Compile the synthetic LIR programs as independent Rust modules. Compare every
//! event word, diagnostic, layout frame, lexer mode and trap across the three hosts.
use lignin_base::Diagnostic;
use lignin_grammar_ir::{CompiledGrammarIr, LirModule};
use lignin_lir_cranelift::JitRunOutput;
use lignin_syntax::HostRuntime;
use std::{fmt::Write as _, fs, io, path::Path, process::Command};

#[derive(Default)]
pub struct Cases {
    modules: String,
    calls: String,
    expected: Vec<(String, String)>,
}
impl Cases {
    pub fn push(
        &mut self,
        label: &str,
        lir: &LirModule,
        grammar: &CompiledGrammarIr,
        source: &str,
        fuel: u64,
        jit: &JitRunOutput,
        wasm: &HostRuntime,
        diags: &[Diagnostic],
    ) {
        let expected = format!(
            "{:?}",
            (
                &jit.events,
                jit.lex_mode,
                &jit.layout_stack,
                jit.trap,
                &jit.diags
            )
        );
        let other = format!(
            "{:?}",
            (
                &wasm.events,
                wasm.lex_mode,
                &wasm.layout_stack,
                wasm.trap,
                diags
            )
        );
        assert_same(label, "Wasm", &expected, &other);
        self.expected.push((label.to_owned(), expected));
        let _ = writeln!(
            self.modules,
            "mod {label} {{\n    mod ast {{ pub fn static_token_text(kind:u16)->Option<&'static str>{{match kind{{"
        );
        for token in &grammar.tokens {
            if let Some(text) = &token.static_text {
                let _ = writeln!(self.modules, "{} => Some({text:?}),", token.kind);
            }
        }
        self.modules.push_str("_=>None}}}\n    mod sem_tables {\n");
        self.modules
            .push_str(&lignin_schema_emit::emit_sem_tables(grammar));
        self.modules.push_str("\n}\n    pub mod parser {\n");
        self.modules
            .push_str(&lignin_lir_rust::emit_verification_module(lir, grammar));
        self.modules.push_str("\n}}\n");
        let _ = writeln!(
            self.calls,
            "    let (rt,diags)={label}::parser::probe({source:?},{fuel});"
        );
        self.calls.push_str(
            "    println!(\"{:?}\",(&rt.events,rt.lex_mode,&rt.layout_stack,rt.trap,&diags));\n",
        );
    }

    pub fn verify(&self, root: &Path) -> io::Result<()> {
        let dir = root.join("target/lir-aot");
        fs::create_dir_all(dir.join("src"))?;
        fs::write(
            dir.join("Cargo.toml"),
            r#"[workspace]
resolver = "3"
[package]
name = "lignin-aot-tests"
version = "0.0.0"
edition = "2024"
[dependencies]
lignin-base = { path = "../../crates/lignin-base" }
lignin-std = { path = "../../crates/lignin-std" }
lignin-syntax = { path = "../../crates/lignin-syntax" }
[profile.dev]
debug = 0
"#,
        )?;
        fs::write(
            dir.join("src/main.rs"),
            format!("{}\nfn main() {{\n{}\n}}\n", self.modules, self.calls),
        )?;
        let output = Command::new("cargo")
            .current_dir(dir)
            .args(["run", "--offline", "--quiet", "--target-dir", "out"])
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }
        let stdout = String::from_utf8(output.stdout).map_err(io::Error::other)?;
        let mut lines = stdout.lines();
        for (case, expected) in &self.expected {
            assert_same(
                case,
                "Rust AOT",
                expected,
                lines.next().expect("missing AOT result"),
            );
            println!("  [{case}] Rust AOT == Cranelift == Wasmtime: OK");
        }
        assert!(lines.next().is_none(), "unexpected AOT output");
        Ok(())
    }
}

fn assert_same(label: &str, backend: &str, expected: &str, actual: &str) {
    if expected == actual {
        return;
    }
    let at = expected
        .chars()
        .zip(actual.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let excerpt = |text: &str| {
        text.chars()
            .skip(at.saturating_sub(80))
            .take(220)
            .collect::<String>()
    };
    panic!(
        "verify-lir {label} differs at {at}\nCranelift: {}\n{backend}: {}",
        excerpt(expected),
        excerpt(actual)
    );
}
