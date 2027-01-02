//! Gate 2 (`cargo xtask verify-corpus`) checks lossless parsing on standard library sources.
//!
//! - All files accepted by `go/parser` under `GOROOT/src` must parse without diagnostics.
//! - At least 99.95% of Python 3 library files accepted by `ast.parse` must parse cleanly.
//! - Parse this workspace’s Rust sources, including the generated frontends.
//! - Fuzz truncated and corrupted inputs to check that parsing terminates without panics and
//!   preserves every byte.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rayon::prelude::*;

use crate::{ExpectIo, read_source};

pub(crate) fn discover_valid_go_files(root: &Path) -> Vec<PathBuf> {
    let goroot_out = Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .expect_io("could not run `go env GOROOT`");
    let goroot = String::from_utf8_lossy(&goroot_out.stdout)
        .trim()
        .to_string();
    let src_dir = PathBuf::from(&goroot).join("src");
    assert!(
        src_dir.exists(),
        "GOROOT/src not found at {}",
        src_dir.display()
    );

    // Run a tiny temporary Go helper that validates every .go file under GOROOT/src with go/parser
    let helper_dir = crate::target_dir(root).join("go_corpus_filter");
    std::fs::create_dir_all(&helper_dir).expect_io(helper_dir.display());
    let helper_go = helper_dir.join("main.go");
    let helper_src = include_str!("../benchmarks/valid_go.go");
    std::fs::write(&helper_go, helper_src).expect_io(helper_go.display());
    let out = Command::new("go")
        .args([
            "run",
            helper_go.to_str().unwrap(),
            src_dir.to_str().unwrap(),
        ])
        .output()
        .expect_io("could not run the Go corpus filter");
    assert!(
        out.status.success(),
        "go/parser helper failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .collect()
}

pub(crate) fn discover_valid_python_files(_root: &Path) -> Vec<PathBuf> {
    let py_script = r#"
import ast, pathlib, sysconfig
lib = pathlib.Path(sysconfig.get_path("stdlib"))
for p in sorted(lib.rglob("*.py")):
    s = str(p)
    if "site-packages" in s or "badsyntax" in s or "bad_coding" in s or "lib2to3" in s:
        continue
    try:
        src = p.read_text(encoding="utf-8")
        ast.parse(src)
        print(s)
    except (SyntaxError, UnicodeError, ValueError):
        pass
"#;
    let out = Command::new("python")
        .args(["-X", "utf8", "-c", py_script])
        .output()
        .expect_io("could not run the Python corpus filter");
    assert!(
        out.status.success(),
        "python ast.parse helper failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .collect()
}

fn snippet_at(src: &str, byte_off: usize) -> (usize, String) {
    let off = src.floor_char_boundary(byte_off.min(src.len()));
    let line_no = src[..off].bytes().filter(|&b| b == b'\n').count() + 1;
    let line_start = src[..off].rfind('\n').map_or(0, |i| i + 1);
    let line_end = src[off..].find('\n').map_or(src.len(), |i| off + i);
    let line = src.get(line_start..line_end).unwrap_or("").trim();
    (line_no, line.chars().take(120).collect())
}

fn verify_go_corpus(root: &Path) -> bool {
    let files = discover_valid_go_files(root);
    let t0 = Instant::now();
    let total_bytes = AtomicUsize::new(0);
    let lossless_fail = AtomicUsize::new(0);

    let failures: Vec<(PathBuf, usize, String, usize, String)> = files
        .par_iter()
        .filter_map(|path| {
            let src = read_source(path);
            total_bytes.fetch_add(src.len(), Ordering::Relaxed);
            let tree = lignin_lang_go::parse_go(&src);
            let rt = tree.live_root.text(lignin_lang_go::ast::static_token_text);
            if rt != src {
                lossless_fail.fetch_add(1, Ordering::Relaxed);
                let diff_pos = rt.bytes().zip(src.bytes()).position(|(a, b)| a != b).unwrap_or(rt.len().min(src.len()));
                let (ln, _) = snippet_at(&src, diff_pos);
                let got_snip: String = rt.get(diff_pos.saturating_sub(10)..).unwrap_or("").chars().take(40).collect();
                let exp_snip: String = src.get(diff_pos.saturating_sub(10)..).unwrap_or("").chars().take(40).collect();
                return Some((
                    path.clone(),
                    0,
                    format!("LOSSLESS MISMATCH len {} vs {} at byte {diff_pos} (got={got_snip:?} exp={exp_snip:?})", rt.len(), src.len()),
                    ln,
                    String::new(),
                ));
            }
            if tree.diagnostics.is_empty() && tree.is_incomplete(){
                return Some((path.clone(),0,"incomplete syntax without a diagnostic".into(),0,String::new()));
            }
            if !tree.diagnostics.is_empty() {
                let d0 = &tree.diagnostics[0];
                let s0 = d0.range.start().0 as usize;
                let e0 = d0.range.end().0 as usize;
                let tok_txt = src.get(s0..e0).unwrap_or("");
                let (line_no, line_txt) = snippet_at(&src, s0);
                return Some((
                    path.clone(),
                    tree.diagnostics.len(),
                    format!("{} @{s0}..{e0}={tok_txt:?}", d0.message),
                    line_no,
                    line_txt,
                ));
            }
            None
        })
        .collect();

    let elapsed = t0.elapsed().as_secs_f64();
    let bytes = total_bytes.load(Ordering::Relaxed);
    let total = files.len();
    let passed = total.saturating_sub(failures.len());
    let rate = if total == 0 {
        0.0
    } else {
        (passed as f64 / total as f64) * 100.0
    };
    let mb_s = (bytes as f64 / (1024.0 * 1024.0)) / elapsed.max(1e-6);
    println!(
        "[Gate 2: Go] {passed}/{total} files passed ({rate:.3}%), round-trip failures={}, {:.2} MiB in {:.2}s ({:.1} MiB/s parallel)",
        lossless_fail.load(Ordering::Relaxed),
        bytes as f64 / (1024.0 * 1024.0),
        elapsed,
        mb_s
    );
    for (p, _cnt, msg, line_no, _txt) in failures
        .iter()
        .filter(|f| f.2.starts_with("LOSSLESS MISMATCH"))
        .take(10)
    {
        eprintln!("  GO LOSSLESS FAIL: {}:{} ({msg})", p.display(), line_no);
    }
    for (p, cnt, msg, line_no, txt) in failures
        .iter()
        .filter(|f| !f.2.starts_with("LOSSLESS MISMATCH"))
        .take(25)
    {
        eprintln!(
            "  Go check failed at {}:{} (diagnostics={cnt}): {msg} => `{txt}`",
            p.display(),
            line_no
        );
    }
    lossless_fail.load(Ordering::Relaxed) == 0 && failures.is_empty() && total > 1000
}

fn verify_python_corpus(root: &Path) -> bool {
    let files = discover_valid_python_files(root);
    let t0 = Instant::now();
    let total_bytes = AtomicUsize::new(0);
    let lossless_fail = AtomicUsize::new(0);

    let failures: Vec<(PathBuf, usize, String, usize, String)> = files
        .par_iter()
        .filter_map(|path| {
            let src = read_source(path);
            total_bytes.fetch_add(src.len(), Ordering::Relaxed);
            let tree = lignin_lang_python::parse_python(&src);
            if tree
                .live_root
                .text(lignin_lang_python::ast::static_token_text)
                != src
            {
                lossless_fail.fetch_add(1, Ordering::Relaxed);
                return Some((
                    path.clone(),
                    0,
                    "LOSSLESS MISMATCH".into(),
                    0,
                    String::new(),
                ));
            }
            if tree.diagnostics.is_empty() && tree.is_incomplete() {
                return Some((
                    path.clone(),
                    0,
                    "incomplete syntax without a diagnostic".into(),
                    0,
                    String::new(),
                ));
            }
            if !tree.diagnostics.is_empty() {
                let d0 = &tree.diagnostics[0];
                let s0 = d0.range.start().0 as usize;
                let e0 = d0.range.end().0 as usize;
                let tok_txt = src.get(s0..e0).unwrap_or("");
                let (line_no, line_txt) = snippet_at(&src, s0);
                return Some((
                    path.clone(),
                    tree.diagnostics.len(),
                    format!("{} @{s0}..{e0}={tok_txt:?}", d0.message),
                    line_no,
                    line_txt,
                ));
            }
            None
        })
        .collect();

    let elapsed = t0.elapsed().as_secs_f64();
    let bytes = total_bytes.load(Ordering::Relaxed);
    let total = files.len();
    let passed = total.saturating_sub(failures.len());
    let rate = if total == 0 {
        0.0
    } else {
        (passed as f64 / total as f64) * 100.0
    };
    let mb_s = (bytes as f64 / (1024.0 * 1024.0)) / elapsed.max(1e-6);
    println!(
        "[Gate 2: Python] {passed}/{total} files passed ({rate:.3}%), round-trip failures={}, {:.2} MiB in {:.2}s ({:.1} MiB/s parallel)",
        lossless_fail.load(Ordering::Relaxed),
        bytes as f64 / (1024.0 * 1024.0),
        elapsed,
        mb_s
    );
    for (p, cnt, msg, line_no, txt) in failures.iter().take(25) {
        eprintln!(
            "  Python check failed at {}:{} (diagnostics={cnt}): {msg} => `{txt}`",
            p.display(),
            line_no
        );
    }
    lossless_fail.load(Ordering::Relaxed) == 0 && rate >= 99.95 && total > 1000
}

fn verify_rust_corpus(root: &Path) -> bool {
    let mut pending = vec![
        root.join("crates"),
        root.join("grammars"),
        root.join("xtask/src"),
    ];
    let mut files = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect_io(dir.display()) {
            let entry = entry.expect_io(dir.display());
            let kind = entry.file_type().expect_io(entry.path().display());
            let path = entry.path();
            if kind.is_dir() && entry.file_name() != "target" {
                pending.push(path);
            } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut passed = 0;
    for path in &files {
        let source = read_source(path);
        let tree = lignin_lang_rust::parse_rust(&source);
        let lossless = tree
            .live_root
            .text(lignin_lang_rust::ast::static_token_text)
            == source;
        if lossless && tree.diagnostics.is_empty() && !tree.is_incomplete() {
            passed += 1;
        } else {
            eprintln!(
                "{}: lossless={lossless}, incomplete={}, first diagnostic={:?}",
                path.display(),
                tree.is_incomplete(),
                tree.diagnostics.first()
            );
        }
    }
    println!(
        "[Gate 2: Rust] {passed}/{} workspace sources passed",
        files.len()
    );
    !files.is_empty() && passed == files.len()
}

fn verify_fuzzing() -> bool {
    let seeds_go = [
        "package p\nimport \"os\"\nfunc f(a, b int) (int, error) {\n\tfor k, v := range xs {\n\t\tdefer func() { _ = os.ErrClosed }()\n\t\tswitch k {\n\t\tcase 1: return v, nil\n\t\t}\n\t}\n\treturn 0, nil\n}\n",
        "package p\ntype Box[T ~int | ~string] struct { V []T `json:\"v\"` }\n",
    ];
    let seeds_py = [
        "class C:\n    def m(self, x: int = 1, /, *args, **kw) -> list[int]:\n        with open(x) as f:\n            return [i for i in args if i > 0]\n",
        "async def run(xs):\n    match xs:\n        case [a, *b]:\n            return f\"{a}: {b!r}\"\n        case _:\n            return None\n",
    ];
    type Parser = fn(&str) -> lignin_syntax::LigninFileTree;
    type Lookup = fn(u16) -> Option<&'static str>;
    let seeds: &[(&str, &str, Parser, Lookup)] = &[
        (
            "json",
            "[{\"id\": 1, \"text\": \"\u{1f34e}\"}, null, false]\n/* note */\n42",
            lignin_lang_json::parse_json,
            lignin_lang_json::ast::static_token_text,
        ),
        (
            "javascript",
            "export function view(\u{03bb}) { return <p>{/e/.test(\u{03bb}) ? `a-${\u{03bb}}` : \u{03bb} / 2}</p>; }",
            lignin_lang_javascript::parse_javascript,
            lignin_lang_javascript::ast::static_token_text,
        ),
        (
            "java",
            "package org.demo; record Pair<T>(T a, T b) { int f(int n) { return n >>> 2; } }",
            lignin_lang_java::parse_java,
            lignin_lang_java::ast::static_token_text,
        ),
        (
            "html",
            "<!doctype html><main><p id=\"a\">Hi &amp; welcome<br></p></main>",
            lignin_lang_html::parse_html,
            lignin_lang_html::ast::static_token_text,
        ),
        (
            "css",
            "a:hover { color: var(--color, #123); margin: 0 1em }",
            lignin_lang_css::parse_css,
            lignin_lang_css::ast::static_token_text,
        ),
        (
            "rust",
            "pub fn add<T: Copy>(a: T) -> T { /* nested /* comment */ */ a }",
            lignin_lang_rust::parse_rust,
            lignin_lang_rust::ast::static_token_text,
        ),
        (
            "typescript",
            "type Result<T> = T extends Promise<infer U> ? U : T;",
            lignin_lang_typescript::parse_typescript,
            lignin_lang_typescript::ast::static_token_text,
        ),
        (
            "tsx",
            "const View = <T,>(x: T) => <UI.Card><Row data={x}/></UI.Card>;",
            lignin_lang_tsx::parse_tsx,
            lignin_lang_tsx::ast::static_token_text,
        ),
        (
            "c",
            "typedef int T; void f(void) { T *p; { int T; T *x; } T *y; }",
            lignin_lang_c::parse_c,
            lignin_lang_c::ast::static_token_text,
        ),
        (
            "cpp",
            "template<class T> auto f(T x) { return fun<A<T>>(R\"tag(x)tag\", x); }",
            lignin_lang_cpp::parse_cpp,
            lignin_lang_cpp::ast::static_token_text,
        ),
        (
            "csharp",
            "class C { string Get(object x) => x switch { int i => $\"n={i}\", _ => \"\" }; }",
            lignin_lang_csharp::parse_csharp,
            lignin_lang_csharp::ast::static_token_text,
        ),
        (
            "bash",
            "#!/usr/bin/env bash\ngreet() {\n  local name=${1:-guest}\n  printf '%s\\n' \"$name\" | tr a-z A-Z\n}\ngreet \"$USER\"\n",
            lignin_lang_bash::parse_bash,
            lignin_lang_bash::ast::static_token_text,
        ),
        (
            "ruby",
            "module Store\n  class Cart\n    def total(items)\n      items.map { |item| item.price }.sum\n    end\n  end\nend",
            lignin_lang_ruby::parse_ruby,
            lignin_lang_ruby::ast::static_token_text,
        ),
        (
            "php",
            "<p><?= $user?->name ?? \"guest\" ?></p>\n<?php function greet(string $name): string { return \"Hello {$name}\"; }",
            lignin_lang_php::parse_php,
            lignin_lang_php::ast::static_token_text,
        ),
        (
            "julia",
            "function twice(x::T) where {T <: Number}\n    return 2x\nend\nvalues = [twice(x) for x in 1:4]",
            lignin_lang_julia::parse_julia,
            lignin_lang_julia::ast::static_token_text,
        ),
        (
            "regex",
            "^(?<id>[a-zA-Z_]\\w*)\\s+\\k<id>(?!\\w)$",
            lignin_lang_regex::parse_regex,
            lignin_lang_regex::ast::static_token_text,
        ),
        (
            "jsdoc",
            "/** Example {@link User}.\n * @param {{x: number}} [point] - Origin\n * @returns {number}\n */",
            lignin_lang_jsdoc::parse_jsdoc,
            lignin_lang_jsdoc::ast::static_token_text,
        ),
        (
            "embedded_template",
            "<div><% if user %><%= user.name -%><% end %></div>",
            lignin_lang_embedded_template::parse_embedded_template,
            lignin_lang_embedded_template::ast::static_token_text,
        ),
        (
            "ql",
            "import javascript\nfrom File f where f.getName() = \"app.js\" select f",
            lignin_lang_ql::parse_ql,
            lignin_lang_ql::ast::static_token_text,
        ),
        (
            "ql_dbscheme",
            "items(unique int id: @item, varchar(20) label: string ref);",
            lignin_lang_ql_dbscheme::parse_ql_dbscheme,
            lignin_lang_ql_dbscheme::ast::static_token_text,
        ),
    ];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_u64 = || -> u64 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut cases = 0usize;
    let t0 = Instant::now();
    for round in 0..600 {
        for &(language, seed, parse, lookup) in seeds {
            let cut = seed.floor_char_boundary(round % (seed.len() + 1));
            let mut input = seed[..cut].to_owned();
            let garbage = [
                "",
                "/*",
                "(",
                "\n\u{2028}}]",
                "\"",
                "{<",
                "\x01",
                "\u{0321}",
            ];
            input.push_str(garbage[round / (seed.len() + 1) % garbage.len()]);
            if parse(&input).live_root.text(lookup) != input {
                eprintln!("FUZZ FAIL {language} lossless on round {round}");
                return false;
            }
            cases += 1;
        }
        let base_go = seeds_go[round % seeds_go.len()];
        let cut = (next_u64() as usize) % (base_go.len() + 1);
        let mut s = base_go[..base_go.floor_char_boundary(cut)].to_string();
        if round % 3 == 0 {
            let garbage = [
                "{{{",
                ")))",
                ";;;",
                "\x01\x02",
                "/* unclosed",
                "`raw",
                "\"str",
            ];
            s.push_str(garbage[(next_u64() as usize) % garbage.len()]);
        }
        let tree = lignin_lang_go::parse_go(&s);
        if tree.live_root.text(lignin_lang_go::ast::static_token_text) != s {
            eprintln!("FUZZ FAIL Go lossless on round {round}");
            return false;
        }
        cases += 1;

        let base_py = seeds_py[round % seeds_py.len()];
        let cut_p = (next_u64() as usize) % (base_py.len() + 1);
        let mut sp = base_py[..base_py.floor_char_boundary(cut_p)].to_string();
        if round % 3 == 0 {
            let garbage = [
                "\n    \t  ",
                "(((",
                "'''unclosed",
                "def :\n  x",
                "\n\t\t\tpass",
            ];
            sp.push_str(garbage[(next_u64() as usize) % garbage.len()]);
        }
        let ptree = lignin_lang_python::parse_python(&sp);
        if ptree
            .live_root
            .text(lignin_lang_python::ast::static_token_text)
            != sp
        {
            eprintln!("FUZZ FAIL Python lossless on round {round}");
            return false;
        }
        cases += 1;

        let lig_s = "(grammar g (node A (field x INT)))";
        let cut_l = (next_u64() as usize) % (lig_s.len() + 1);
        let mut sl = lig_s[..lig_s.floor_char_boundary(cut_l)].to_string();
        if round % 3 == 0 {
            sl.push_str("))) \"unclosed #rx#\"abc");
        }
        let ltree = lignin_lang_lig::parse_lig(&sl);
        if ltree
            .live_root
            .text(lignin_lang_lig::ast::static_token_text)
            != sl
        {
            eprintln!("FUZZ FAIL .lig lossless on round {round}");
            return false;
        }
        cases += 1;
    }
    println!(
        "[Gate 2: Fuzz] {cases} truncation/garbage cases: 100% lossless, 0 panics in {:.2}s",
        t0.elapsed().as_secs_f64()
    );
    true
}

pub fn run_verify_corpus(root: &Path, filter: Option<&str>) -> bool {
    let mut ok = true;
    match filter {
        Some("--go") => ok &= verify_go_corpus(root),
        Some("--python") => ok &= verify_python_corpus(root),
        Some("--rust") => ok &= verify_rust_corpus(root),
        Some("--fuzz") => ok &= verify_fuzzing(),
        _ => {
            ok &= verify_go_corpus(root);
            ok &= verify_python_corpus(root);
            ok &= verify_rust_corpus(root);
            ok &= verify_fuzzing();
        }
    }
    if ok {
        println!("verify-corpus PASSED (Gate 2 satisfied).");
    }
    ok
}
