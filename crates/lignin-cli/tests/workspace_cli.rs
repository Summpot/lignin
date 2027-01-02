use std::{
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "lignin-project-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn put(&self, file: &str, src: impl AsRef<[u8]>) {
        std::fs::write(self.0.join(file), src).unwrap();
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_lignin"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn io_errors_preserve_paths_and_use_english_on_every_host() {
    let p = Project::new();
    for args in [
        &["check", "café.py"][..],
        &["query", "missing.ligq", "."],
        &["rewrite", "missing.ligq", "."],
        &["compile", "missing.lig", "--out", "generated"],
        &[
            "compile",
            "missing.lig",
            "--target",
            "wasm",
            "--out",
            "out.wasm",
        ],
    ] {
        let out = p.run(args);
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8(out.stderr).unwrap();
        let expected = format!("{}: file or directory not found (os error ", args[1]);
        assert!(err.contains(&expected), "{err}");
    }

    p.put("cache", "");
    let out = p.run(&["check", ".", "--cache-dir", "cache"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("cache.redb: file or directory already exists (os error "),
        "{err}"
    );

    p.put(
        "lignin.toml",
        "[[plugins]]\nname='sample'\nkind='tier_a'\npath='missing.lig'\n",
    );
    let out = p.run(&["check", "."]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("missing.lig: file or directory not found"),
        "{err}"
    );
}

#[test]
fn check_summary_uses_the_file_count() {
    let p = Project::new();
    assert_eq!(
        p.ok(&["check", "."]).trim(),
        "OK: 0 files checked (0 errors)"
    );
    p.put("one.py", "x = 1\n");
    assert_eq!(
        p.ok(&["check", "."]).trim(),
        "OK: 1 file checked (0 errors)"
    );
    p.put("two.py", "y = 2\n");
    assert_eq!(
        p.ok(&["check", "."]).trim(),
        "OK: 2 files checked (0 errors)"
    );
}

#[test]
fn compile_reports_each_grammar_error_with_its_source_range() {
    let p = Project::new();
    p.put("bad.lig", "(unknown)\n(also-unknown)\n");
    let out = p.run(&["compile", "bad.lig", "--out", "generated"]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("bad.lig: decode error at "), "{err}");
    assert!(err.contains("unknown top-level form `unknown`"), "{err}");
    assert!(
        err.contains("unknown top-level form `also-unknown`"),
        "{err}"
    );
    assert_eq!(err.matches("decode error at ").count(), 2, "{err}");
}

#[test]
fn compile_reports_validation_errors_for_both_targets() {
    let p = Project::new();
    p.put("bad.lig", r#"(grammar sample (lexer (token EMPTY "")))"#);
    for target in ["rust", "wasm"] {
        let out = p.run(&["compile", "bad.lig", "--target", target, "--out", "out"]);
        assert_eq!(out.status.code(), Some(1));
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(
            err.contains("bad.lig: validation failed: [check 3: lexer-mode] token `EMPTY` matches an empty string"),
            "{err}"
        );
    }
}

#[test]
fn cached_query_and_pipeline_across_files_and_nested_blocks() {
    let p = Project::new();
    let py =
        "def wanted(x):\n    def inner(x):\n        return fn(x)  # note\n    return inner(x)\n";
    let go = "package p\nfunc wanted(x int) int {\n    return fn(x)\n}\n";
    p.put("a.py", py);
    p.put("b.go", go);
    p.put("ignore.go", "package ignored\nfunc wanted() {}\n");
    p.put("lignin.toml", "ignore = ['ignore.go']\n");
    p.put("calls.ligq",r#"(query (match ?n (CallExpr callee: "fn" args: (?x))) (emit-diagnostic :kind "call" :node ?n))"#);
    p.put(
        "query.ligq",
        r#"(import "calls")
(query (match ?f (FunctionDecl name: "wanted")) (emit-diagnostic :kind "function" :node ?f))
(query (match ?r (python::ReturnStmt)) (emit-diagnostic :kind "py" :node ?r))"#,
    );
    let args = ["query", "query.ligq", ".", "--cache-dir", ".lignin-cache"];
    let result = p.ok(&args);
    assert_eq!(result, p.ok(&args));
    assert!(result.contains("6 hits"), "{result}");
    for line in [
        "a.py:3:16: [call]",
        "b.go:3:12: [call]",
        "a.py:1:1: [function]",
        "b.go:2:1: [function]",
    ] {
        assert!(result.contains(line), "{result}");
    }
    p.put(
        "change.ligq",
        r#"
(rewrite first (when (match ?n (CallExpr callee: "fn" args: (?x)))) (replace ?n "fresh($?x)"))
(rewrite second (when (match ?n (CallExpr callee: "fresh" args: (?x)))) (replace ?n "done($?x)"))
(pipeline first (fixpoint :max 3 second))"#,
    );
    let diff = p.ok(&["rewrite", "change.ligq", "."]);
    assert_eq!(diff.matches("done(x)").count(), 2, "{diff}");
    assert_eq!(std::fs::read_to_string(p.0.join("a.py")).unwrap(), py);
    p.ok(&["rewrite", "change.ligq", ".", "--apply"]);
    for (name, src) in [("a.py", py), ("b.go", go)] {
        assert_eq!(
            std::fs::read_to_string(p.0.join(name)).unwrap(),
            src.replace("fn(x)", "done(x)")
        );
    }
    assert!(p.ok(&args).contains("4 hits"));
}

#[test]
fn may_leak_cross_language() {
    let p = Project::new();
    p.put("leak.ligq", r#"(import "std/may-leak")"#);
    let mut go = "package p\n".to_string();
    for (i, body) in [
        "defer f.Close()",
        "if cond { defer f.Close() }",
        "for {}",
        "if cond { f.Close() } else { f.Close() }",
        "return f",
        "use(f)",
        "switch x { case 1: fallthrough; default: f.Close() }",
    ]
    .iter()
    .enumerate()
    {
        go += &format!(
            "func f{i}() {{\n f, err := os.Open(path)\n if err != nil {{ return err }}\n {body}\n}}\n"
        );
    }
    p.put("m.go", go);
    p.put("m.py","def f():\n    f = open(x)\n    f.read()\n\ndef g():\n    f = open(x)\n    try:\n        return 2\n    finally:\n        f.close()\n\ndef h():\n    with open(x) as f:\n        f.read()\n\ndef j():\n    f = open(x)\n    if cond:\n        f.close()\n    else:\n        return f\n");
    let result = p.ok(&["query", "leak.ligq", "."]);
    assert!(result.contains("4 hits"), "{result}");
    for line in ["m.go:8:2", "m.go:13:2", "m.go:28:2", "m.py:2:5"] {
        assert!(
            result.contains(&format!("{line}: [resource-leak]")),
            "{result}"
        );
    }
}

#[test]
fn resource_operations_are_language_specific() {
    let p = Project::new();
    p.put("leak.ligq", r#"(import "std/may-leak")"#);
    p.put("m.go", "package p\nfunc f() {\n a := open(path)\n b, err := os.Open(path)\n if err != nil { return }\n b.close()\n}\n");
    p.put(
        "m.py",
        "def f():\n    a = os.Open(path)\n    b = open(path)\n    b.Close()\n",
    );
    let result = p.ok(&["query", "leak.ligq", "."]);
    assert!(result.contains("2 hits"), "{result}");
    for line in ["m.go:4:2", "m.py:3:5"] {
        assert!(
            result.contains(&format!("{line}: [resource-leak]")),
            "{result}"
        );
    }
}

#[test]
fn reject_lossy_or_invalid_rewrite_before_writes() {
    let p = Project::new();
    let src = "def a():\n    return fn()\n";
    p.put("a.py", src);
    p.put(
        "z.py",
        b"# coding: latin-1\n# \xe9\ndef b():\n    return fn()\n",
    );
    p.put(
        "fix.ligq",
        r#"(rewrite fix (when (match ?n (CallExpr callee: "fn"))) (replace ?n "other()"))"#,
    );
    let res = p.run(&["rewrite", "fix.ligq", ".", "--apply"]);
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("non-UTF-8"));
    assert_eq!(std::fs::read_to_string(p.0.join("a.py")).unwrap(), src);
    p.put(
        "fix.ligq",
        r#"(rewrite fix (when (match ?n (CallExpr callee: "fn"))) (replace ?n "other("))"#,
    );
    assert!(
        !p.run(&["rewrite", "fix.ligq", "a.py", "--apply"])
            .status
            .success()
    );
    assert_eq!(std::fs::read_to_string(p.0.join("a.py")).unwrap(), src);
}

#[test]
#[cfg(feature = "jit")]
fn config_loads_dynamic_language_and_rejects_digest_drift() {
    use sha2::{Digest, Sha256};
    let p = Project::new();
    let grammar =
        include_str!("../../../grammars/lig/lig.lig").replace("(grammar lig", "(grammar sample");
    p.put("sample.lig", &grammar);
    p.put("a.sample", "(first)\n(second)\n");
    p.put(
        "find.ligq",
        r#"(query (match ?b (Block)) (emit-diagnostic :kind "block" :node ?b))"#,
    );
    p.put(
        "lignin.toml",
        format!(
            "[[plugins]]\nname='sample'\nkind='tier_a'\npath='sample.lig'\ndigest='{:x}'\n",
            Sha256::digest(&grammar)
        ),
    );
    let args = ["query", "find.ligq", "a.sample"];
    let result = p.ok(&args);
    assert!(result.contains("2 hits"), "{result}");
    p.put(
        "rewrite.ligq",
        r#"(rewrite change (when (match ?b (Block))) (replace ?b "(next)"))"#,
    );
    let preview = p.ok(&["rewrite", "rewrite.ligq", "a.sample"]);
    assert_eq!(preview.matches("+(next)").count(), 2, "{preview}");
    assert_eq!(
        std::fs::read_to_string(p.0.join("a.sample")).unwrap(),
        "(first)\n(second)\n"
    );
    p.put("sample.lig", grammar + " ");
    let out = p.run(&args);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("digest mismatch"));
}

#[test]
fn project_profile_and_cross_file_resolution() {
    let p = Project::new();
    p.put("lignin.toml", "[go]\ngoos='linux'\ngoarch='amd64'\n");
    p.put("go.mod", "module example.org/p\n");
    p.put("common.go", "package p\nfunc Helper() {}\n");
    p.put("call_linux.go", "package p\nfunc use() { Helper() }\n");
    p.put("call_windows.go", "package p\nfunc other() { Helper() }\n");
    p.put(
        "disabled.go",
        "//go:build windows\n\npackage p\nfunc disabled() { Helper() }\n",
    );
    p.put("lookup.ligq",r#"(query (resolves_to ?ref ?d) (match ?d (FunctionDecl name: "Helper")) (emit-diagnostic :kind "resolved" :node ?ref))"#);
    let args = ["query", "lookup.ligq", ".", "--cache-dir", ".lignin-cache"];
    let result = p.ok(&args);
    assert!(
        result.contains("call_linux.go:2:14: [resolved]")
            && result.contains("(1 query evaluated, 1 hit)"),
        "{result}"
    );
    assert_eq!(p.ok(&args), result);
    p.put("common.go", "package p\nfunc Changed() {}\n");
    assert!(p.ok(&args).contains("0 hits"));
}

#[test]
fn grammar_rule_references_resolve_to_declarations_and_template_parameters() {
    let p = Project::new();
    p.put(
        "tiny.lig",
        r#"(grammar tiny
  (lexer (mode default (token ID #rx"[a-z]+")))
  (node SourceFile Name)
  (node Name (field Name ID))
  (template mark (ID) (field Name ID))
  (node Marked (mark Name))
  (node seq ID)
  (template typed ((arg Rule)) (seq (field seq arg) (? Name)))
  (predicate Same (:param original text) (same original))
  (node Pair (:param left text)
    (guard (matches Same left) ID))
  (node Capture (Pair (text))))"#,
    );
    p.put(
        "refs.ligq",
        r#"
        (query (match ?r (IdentifierRef)) (resolves_to ?r ?d) (match ?d (lig::RuleDecl))
               (emit-diagnostic :kind "rule" :node ?r))
        (query (resolves_to ?r ?d) (match ?d (lig::TokenDecl))
               (emit-diagnostic :kind "token" :node ?r))
        (query (resolves_to ?r ?d) (match ?d (lig::ParamName))
               (emit-diagnostic :kind "param" :node ?r))
        (query (resolves_to ?r ?d) (match ?d (lig::TemplateDecl))
               (emit-diagnostic :kind "template" :node ?r))
    "#,
    );
    let hits = p.ok(&["query", "refs.ligq", "tiny.lig"]);
    for (kind, lines) in [
        ("rule", &[3, 6, 8, 11, 12][..]),
        ("token", &[4, 7, 11]),
        ("param", &[5, 8, 9, 11]),
        ("template", &[6]),
    ] {
        let matches = hits
            .lines()
            .filter(|l| l.contains(&format!("[{kind}]")))
            .collect::<Vec<_>>();
        assert_eq!(matches.len(), lines.len(), "{hits}");
        for line in lines {
            assert!(
                matches
                    .iter()
                    .any(|l| l.contains(&format!("tiny.lig:{line}:"))),
                "{hits}"
            );
        }
    }
}

#[test]
fn universal_control_flow_includes_alternative_branches_loops_and_jumps() {
    let p = Project::new();
    p.put(
        "flow.ligq",
        r#"
        (query (match ?s (Branch)) (emit-diagnostic :kind "branch" :node ?s))
        (query (match ?s (Loop)) (emit-diagnostic :kind "loop" :node ?s))
        (query (match ?s (Jump)) (emit-diagnostic :kind "jump" :node ?s))
        (query (match ?s (ReturnLike)) (emit-diagnostic :kind "exit" :node ?s))
    "#,
    );
    p.put(
        "f.py",
        "def f(xs):
    for x in xs:
        if x:
            continue
        elif xs:
            break
    while xs:
        match xs:
            case 1:
                raise ValueError()
        return xs
",
    );
    p.put(
        "f.go",
        "package p
func f(x int) {
    for {
        if x == 0 { break }
        switch x {
        case 1: fallthrough
        default: continue
        }
        select { default: return }
    }
}
",
    );
    let body = "{ while (x) { if (x) break; else continue; } return x; }";
    p.put("f.c", format!("int f(int x) {body}"));
    p.put("f.cpp", format!("template<class T> T f(T x) {body}"));
    p.put("f.cs", format!("class C {{ bool F(bool x) {body} }}"));
    p.put("f.ts", format!("function f<T>(x: T) {body}"));
    p.put("f.tsx", format!("function f<T>(x: T) {body}"));
    for (name, counts) in [
        ("f.py", [3, 2, 2, 2]),
        ("f.go", [3, 1, 3, 1]),
        ("f.c", [1, 1, 2, 1]),
        ("f.cpp", [1, 1, 2, 1]),
        ("f.cs", [1, 1, 2, 1]),
        ("f.ts", [1, 1, 2, 1]),
        ("f.tsx", [1, 1, 2, 1]),
    ] {
        p.ok(&["check", name]);
        let hits = p.ok(&["query", "flow.ligq", name]);
        for (kind, count) in ["branch", "loop", "jump", "exit"].into_iter().zip(counts) {
            assert_eq!(hits.matches(&format!("[{kind}]")).count(), count, "{hits}");
        }
    }
}

#[test]
fn captures_obey_each_template_slots_precedence() {
    let p = Project::new();
    for (name, head, lang) in [
        ("f.py", "def f(a, b):\n    return ", "python"),
        ("f.go", "package p\nfunc f(a, b int) int { return ", "go"),
    ] {
        let tail = if lang == "go" { " }\n" } else { "\n" };
        for (input, template, expected) in [
            ("a + b", r#""$?x * 2""#, "(a + b) * 2"),
            (r#"a + "$?x""#, r#""$?x * 2""#, r#"(a + "$?x") * 2"#),
            ("a + b", r#""($?x) * 2""#, "(a + b) * 2"),
            ("a * b", r#""$?x + 2""#, "a * b + 2"),
            ("a - b", r#""$?x - $?x""#, "a - b - (a - b)"),
            (
                "a + b",
                r#":sigil ("@{" "}") "f(@{x}, 2 / @{x})""#,
                "f(a + b, 2 / (a + b))",
            ),
        ] {
            p.put(name, format!("{head}2 / twice({input}){tail}"));
            p.put(
                "inline.ligq",
                format!(
                    r#"(rewrite inline
                    (when (match ?n (CallExpr callee: "twice" args: (?x))))
                    (replace ?n ({lang}-expr {template})))"#
                ),
            );
            p.ok(&["rewrite", "inline.ligq", name, "--apply"]);
            let outer = if expected.starts_with("f(") {
                expected.to_owned()
            } else {
                format!("({expected})")
            };
            assert_eq!(
                std::fs::read_to_string(p.0.join(name)).unwrap(),
                format!("{head}2 / {outer}{tail}"),
                "{name} {input} {template}"
            );
        }
        p.put(name, format!("{head}twice(a + b){tail}"));
        p.put(
            "inline.ligq",
            format!(
                r#"(rewrite inline
                (when (match ?n ({lang}::ReturnStmt))
                      (match ?call (CallExpr callee: "twice" args: (?x))))
                (replace ?n ({lang}-stmt "return $?x * 2")))"#
            ),
        );
        p.ok(&["rewrite", "inline.ligq", name, "--apply"]);
        assert_eq!(
            std::fs::read_to_string(p.0.join(name)).unwrap(),
            format!("{head}(a + b) * 2{tail}"),
        );
    }
}

#[test]
fn captures_preserve_unary_tokens_lambdas_and_comparison_groups() {
    let p = Project::new();
    for (input, body, expected) in [
        ("lambda: x", "$?arg()", "(lambda: x)()"),
        ("a < b", "$?arg < 2", "(a < b) < 2"),
        ("a is b", "$?arg is None", "(a is b) is None"),
        ("a or b", "x is $?arg", "x is (a or b)"),
        ("a < b", "x not in $?arg", "x not in (a < b)"),
        (
            "a if b else c",
            "$?arg if test else 0",
            "(a if b else c) if test else 0",
        ),
        (
            "a if b else c",
            "0 if $?arg else 1",
            "0 if (a if b else c) else 1",
        ),
        ("3", "$?arg.bit_length()", "(3).bit_length()"),
        ("a ** b", "$?arg ** 2", "(a ** b) ** 2"),
        ("a ** b", "2 ** $?arg", "2 ** a ** b"),
    ] {
        p.put("g.py", format!("return_value = twice({input})\n"));
        p.put(
            "inline.ligq",
            format!(
                r#"(rewrite inline
            (when (match ?n (CallExpr callee: "twice" args: (?arg))))
            (replace ?n (python-expr "{body}")))"#
            ),
        );
        p.ok(&["rewrite", "inline.ligq", "g.py", "--apply"]);
        assert_eq!(
            std::fs::read_to_string(p.0.join("g.py")).unwrap(),
            format!("return_value = {expected}\n"),
        );
    }

    p.put("g.go", "package p\nfunc g(a int) int { return neg(-a) }\n");
    p.put(
        "inline.ligq",
        r#"(rewrite inline
        (when (match ?n (CallExpr callee: "neg" args: (?arg))))
        (replace ?n (go-expr "-$?arg")))"#,
    );
    p.ok(&["rewrite", "inline.ligq", "g.go", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("g.go")).unwrap(),
        "package p\nfunc g(a int) int { return -(-a) }\n",
    );
}

#[test]
fn rewrites_preserve_precedence_and_check_cross_file_bindings() {
    let p = Project::new();
    p.put("f.py", "def f(a, b):\n    return 3 * pair(a, b)\n");
    p.put("math.ligq",r#"(rewrite sum (when (match ?n (CallExpr callee: "pair" args: (?a ?b)))) (replace ?n "$?a + $?b"))"#);
    p.ok(&["rewrite", "math.ligq", "f.py", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("f.py")).unwrap(),
        "def f(a, b):\n    return 3 * (a + b)\n"
    );
    p.put("go.mod", "module example.org/p\n");
    let source = "package p\nfunc Helper() {}\nfunc Other() {}\n";
    p.put("a.go", source);
    p.put("b.go", "package p\nfunc use() { Helper() }\n");
    for (name, error) in [
        ("Renamed", "binding changed"),
        ("Other", "duplicate definition"),
    ] {
        p.put("bad.ligq",format!(r#"(rewrite unsafe (when (match ?f (FunctionDecl name: "Helper"))) (replace ?f "func {name}() {{}}"))"#));
        let out = p.run(&["rewrite", "bad.ligq", ".", "--apply"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && err.contains(error),
            "{err} {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(std::fs::read_to_string(p.0.join("a.go")).unwrap(), source);
    }
}

#[test]
fn cleanup_uses_import_bindings_and_preserves_side_effects() {
    let p = Project::new();
    let go = "package p\nimport output \"fmt\"\nimport \"strings\"\nimport _ \"net/http/pprof\"\nfunc use() { output.Println(1) }\n";
    let py = "import os.path as path\nimport sys\nimport os, json\ndef use():\n    return path.dirname(json.dumps(1))\n";
    p.put("f.go", go);
    p.put("f.py", py);
    p.put("clean.ligq", r#"(import "std/cleanup-unused-imports")"#);
    p.ok(&["rewrite", "clean.ligq", ".", "--apply"]);
    let after = std::fs::read_to_string(p.0.join("f.go")).unwrap();
    assert!(
        after.contains("import output") && after.contains("import _") && !after.contains("strings"),
        "{after}"
    );
    let after = std::fs::read_to_string(p.0.join("f.py")).unwrap();
    assert!(
        after.contains("import os.path as path")
            && after.contains("import os, json")
            && !after.contains("import sys"),
        "{after}"
    );
}

#[test]
fn python_relative_import_aliases_bind_individually() {
    let p = Project::new();
    p.put("f.py","from .helpers import (original as renamed, second)\ndef use():\n    return renamed(second())\n");
    p.put("refs.ligq",r#"(query (resolves_to ?r ?d) (match ?d (python::ImportAlias)) (emit-diagnostic :kind "alias" :node ?r))"#);
    let result = p.ok(&["query", "refs.ligq", "f.py"]);
    assert!(result.contains("2 hits"), "{result}");
}

#[test]
fn parameter_and_assignment_bindings_are_scoped_to_the_function() {
    let p = Project::new();
    p.put("x.py", "def f(name):\n    value = name\n    return value\n");
    p.put(
        "x.go",
        "package p\nfunc f(name int) int {\n    value := name\n    return value\n}\n",
    );
    p.put(
        "refs.ligq",
        r#"(query (resolves_to ?r ?d) (emit-diagnostic :kind "bound" :node ?r))
(query (resolves_to ?r ?p) (match ?p (ParamDecl)) (emit-diagnostic :kind "param" :node ?r))"#,
    );
    let result = p.ok(&["query", "refs.ligq", "."]);
    assert_eq!(result.matches("[bound]").count(), 4, "{result}");
    assert_eq!(result.matches("[param]").count(), 2, "{result}");
}

#[test]
#[ignore = "project validation requires Go and Python"]
fn rewritten_projects_build_vet_compile_and_run_their_tests() {
    let p = Project::new();
    p.put("go.mod", "module example.org/project\n\ngo 1.22\n");
    p.put(
        "convert.go",
        r#"package project
import "fmt"
import "strings"
func legacy(i int) int { return i + 1 }
func convert(i int) string { return fmt.Sprint(legacy(i)) }
"#,
    );
    p.put(
        "convert_test.go",
        r#"package project
import "testing"
func TestConvert(t *testing.T) {
    if convert(3) != "4" { t.Fatal("wrong value") }
}
"#,
    );
    p.put("sample.py","import math\ndef legacy(i):\n    return i + 1\ndef convert(i):\n    return legacy(i) * 2\n");
    p.put("test_sample.py","import unittest\nimport sample\nclass TestConvert(unittest.TestCase):\n    def test_convert(self):\n        self.assertEqual(sample.convert(3), 8)\n");
    p.put(
        "change.ligq",
        r#"(import "std/cleanup-unused-imports")
(rewrite inline (when (match ?n (CallExpr callee: "legacy" args: (?arg)))) (replace ?n "$?arg + 1"))
(pipeline inline cleanup-unused-imports)"#,
    );
    let result = p.ok(&["rewrite", "change.ligq", ".", "--apply"]);
    assert!(
        result.contains("fmt.Sprint(i + 1)") && result.contains("(i + 1) * 2"),
        "{result}"
    );
    for (tool, args) in [
        ("go", &["build", "./..."][..]),
        ("go", &["vet", "./..."]),
        ("go", &["test", "./..."]),
        (
            "python",
            &["-m", "py_compile", "sample.py", "test_sample.py"],
        ),
        ("python", &["-m", "unittest", "test_sample"]),
    ] {
        let output = Command::new(tool)
            .current_dir(&p.0)
            .args(args)
            .env("GOWORK", "off")
            .env("GOPROXY", "off")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{tool} {args:?}\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn import_references_in_type_signatures_and_python_methods() {
    let p = Project::new();
    p.put("x.go","package p\nimport \"testing\"\nimport \"io\"\ntype S struct { io.Reader }\nfunc TestIt(t *testing.T) {}\n");
    p.put(
        "x.py",
        "import sample\nclass C:\n    def sample(self):\n        return sample.convert(3)\n",
    );
    p.put("refs.ligq",r#"(query (import_binding ?imp ?d) (resolves_to ?r ?d) (emit-diagnostic :kind "used" :node ?r))"#);
    let result = p.ok(&["query", "refs.ligq", "."]);
    assert_eq!(result.matches("[used]").count(), 3, "{result}");
}

#[test]
fn cross_module_calls_and_recursive_argument_flow() {
    let p = Project::new();
    p.put("lib.py", "def consume(callback):\n    return callback()\n");
    p.put("main.py","import lib as service\nfrom lib import consume as direct\ndef producer() -> int:\n    return 1\ndef relay(f):\n    return service.consume(f)\ndef main():\n    direct(print)\n    return relay(producer)\n");
    p.put("go.mod", "module example.org/p\n");
    std::fs::create_dir(p.0.join("helper")).unwrap();
    p.put(
        "helper/export.go",
        "package helper\nfunc Process(i int) int { return i }\n",
    );
    p.put("caller.go","package p\nimport h \"example.org/p/helper\"\nfunc Main(i int) int { return h.Process(i) }\n");
    p.put("edges.ligq",r#"(query (call_target ?site ?fn) (match ?fn (FunctionDecl name: "consume")) (emit-diagnostic :kind "py-target" :node ?site))
(query (call_target ?site ?fn) (match ?fn (FunctionDecl name: "Process")) (emit-diagnostic :kind "go-target" :node ?site))"#);
    let args = ["query", "edges.ligq", ".", "--cache-dir", ".lignin-cache"];
    let result = p.ok(&args);
    assert_eq!(result.matches("[py-target]").count(), 2, "{result}");
    assert_eq!(result.matches("[go-target]").count(), 1, "{result}");
    assert_eq!(result, p.ok(&args));
    p.put("flow.ligq",r#"(import "std/flow-type")
(query (flow_type_of ?param ?t) (match ?param (ParamDecl)) (emit-diagnostic :kind "typed" :node ?param))"#);
    let flow = p.ok(&["query", "flow.ligq", "."]);
    assert_eq!(flow.matches("[typed]").count(), 2, "{flow}");
    p.put("lib.py", "def other(callback):\n    return callback()\n");
    let changed = p.ok(&args);
    assert!(
        !changed.contains("[py-target]") && changed.contains("[go-target]"),
        "{changed}"
    );
}

#[test]
fn multiline_rewrite_follows_each_targets_indentation() {
    let p = Project::new();
    p.put(
        "f.py",
        "def f(flag):\n    if flag:\n        return 1\n    return 2\n",
    );
    p.put(
        "audit.ligq",
        r#"(rewrite audit (when (match ?s (python::ReturnStmt))) (replace ?s "audit()
$?s"))"#,
    );
    p.ok(&["rewrite", "audit.ligq", "f.py", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("f.py")).unwrap(),
        "def f(flag):\n    if flag:\n        audit()\n        return 1\n    audit()\n    return 2\n"
    );
}

#[test]
#[cfg(feature = "plugins")]
fn project_component_assigns_units_and_redirects_imports() {
    let p = Project::new();
    p.put(
        "main.py",
        "import alias\ndef use():\n    return alias.project_function()\n",
    );
    p.put("lib.py", "def project_function():\n    return 32\n");
    p.put("BUILD", "exports = ['lib.py']\n");
    p.put("calls.ligq",r#"(query (call_target ?call ?fn) (match ?fn (FunctionDecl name: "project_function")) (emit-diagnostic :kind "target" :node ?call))"#);
    let args = ["query", "calls.ligq", ".", "--cache-dir", ".lignin-cache"];
    assert!(!p.ok(&args).contains("[target]"));
    p.put(
        "lignin.toml",
        "[[plugins]]\nname='build'\nkind='tier_b'\npath='build.wasm'\nhook='project'\n",
    );
    let component = r#"(component
      (core module $m
        (memory (export "memory") 1 1)
        (data (i32.const 128) "lib.py")
        (data (i32.const 144) "target")
        (data (i32.const 160) "main")
        (data (i32.const 176) "alias")
        (func (export "alloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
        (func (export "discover") (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)
          (if (i32.eqz (local.get 3)) (then unreachable))
          (if (i32.ne (local.get 5) (i32.const 2)) (then unreachable))
          (if (i32.ne (local.get 7) (i32.const 1)) (then unreachable))
          (i32.store (i32.const 0) (i32.const 32))
          (i32.store (i32.const 4) (i32.const 1))
          (i32.store (i32.const 8) (i32.const 64))
          (i32.store (i32.const 12) (i32.const 1))
          (i32.store (i32.const 32) (i32.const 128))
          (i32.store (i32.const 36) (i32.const 6))
          (i32.store (i32.const 40) (i32.const 144))
          (i32.store (i32.const 44) (i32.const 6))
          (i32.store (i32.const 64) (i32.const 160))
          (i32.store (i32.const 68) (i32.const 4))
          (i32.store (i32.const 72) (i32.const 176))
          (i32.store (i32.const 76) (i32.const 5))
          (i32.store (i32.const 80) (i32.const 144))
          (i32.store (i32.const 84) (i32.const 6))
          i32.const 0))
      (core instance $i (instantiate $m))
      (func (export "discover-project") (param "root" string) (param "config" string)
        (param "paths" (list string)) (param "manifests" (list (tuple string string)))
        (result (tuple (list (tuple string string)) (list (tuple string string string))))
        (canon lift (core func $i "discover") (memory (core memory $i "memory")) (realloc (core func $i "alloc")))))"#;
    p.put("build.wasm", component);
    let result = p.ok(&args);
    assert_eq!(result.matches("[target]").count(), 1, "{result}");
    assert_eq!(p.ok(&args), result);
    p.put("build.wasm", component.replace("lib.py", "bad.py"));
    let bad = p.run(&args);
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("unknown project path bad.py"));
}

#[test]
fn wrapping_a_declaration_preserves_its_parameters_but_changing_a_binding_fails() {
    let p = Project::new();
    let source = "template<typename T>\n/* keep once */ T identity(T x) {\n    return x;\n}\n";
    p.put("generic.cpp", source);
    let rewrite = |body: &str| {
        p.put(
            "wrap.ligq",
            format!(r#"(rewrite wrap (when (match ?f (cpp::FuncDecl))) (replace ?f "{body}"))"#),
        );
        p.run(&["rewrite", "wrap.ligq", "generic.cpp", "--apply"])
    };
    let bad = rewrite("constexpr T identity(T y) { return x; }");
    assert!(!bad.status.success(), "{bad:?}");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("binding changed for x"),
        "{bad:?}"
    );
    assert_eq!(
        std::fs::read_to_string(p.0.join("generic.cpp")).unwrap(),
        source
    );

    let result = rewrite("constexpr $?f");
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        std::fs::read_to_string(p.0.join("generic.cpp")).unwrap(),
        source.replace("T identity", "constexpr T identity")
    );
}

#[test]
fn rewrite_compares_origins_and_refuses_incomplete_output() {
    let p = Project::new();
    let src = "def choose(x, y):\n    return x\n";
    p.put("choose.py", src);
    for replacement in ["y", "1 +"] {
        p.put("change.ligq", format!(r#"(rewrite change (when (match ?r (IdentifierRef name: "x")) (resolves_to ?r ?d)) (replace ?r "{replacement}"))"#));
        let out = p.run(&["rewrite", "change.ligq", ".", "--apply"]);
        assert!(!out.status.success(), "accepted {replacement}");
        assert_eq!(std::fs::read_to_string(p.0.join("choose.py")).unwrap(), src);
    }
    p.put("change.ligq", r#"(rewrite change (when (match ?r (IdentifierRef name: "x"))) (replace :allow-rebind ?r "y"))"#);
    p.ok(&["rewrite", "change.ligq", ".", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("choose.py")).unwrap(),
        src.replace("return x", "return y")
    );
}

#[test]
fn rewrite_protects_discovered_and_explicit_library_paths() {
    let p = Project::new();
    p.put("lignin.toml", "[python]\nvenv = 'local-env'\n");
    p.put("go.mod", "module example.org/p\n");
    p.put("change.ligq", r#"(rewrite change (when (match ?c (CallExpr callee: "old"))) (replace :allow-rebind ?c "next()"))"#);
    for (name, src) in [
        (
            "vendor/example.org/lib/lib.go",
            "package lib\nfunc F(){ old() }\n",
        ),
        (
            "local-env/Lib/site-packages/dep.py",
            "def f():\n    old()\n",
        ),
        (
            ".venv/lib/python3.14/site-packages/dep.py",
            "def f():\n    old()\n",
        ),
        (
            "generated.pb.go",
            "// Code generated by protoc-gen-go. DO NOT EDIT.\npackage p\nfunc F(){ old() }\n",
        ),
    ] {
        std::fs::create_dir_all(p.0.join(name).parent().unwrap()).unwrap();
        p.put(name, src);
        for target in [".", name] {
            p.run(&["rewrite", "change.ligq", target, "--apply"]);
            assert_eq!(
                std::fs::read_to_string(p.0.join(name)).unwrap(),
                src,
                "{target}"
            );
        }
    }
}

#[test]
fn missing_right_operand_is_diagnosed() {
    let p = Project::new();
    for (file, src) in [
        ("broken.py", "def f():\n    return 1 +\n"),
        ("broken.go", "package p\nvar a = 1 +\n"),
    ] {
        p.put(file, src);
        assert!(!p.run(&["check", file]).status.success(), "{file}");
    }
}

#[test]
fn resource_field_transfer_requires_the_handle_itself() {
    let p = Project::new();
    p.put("leak.ligq", r#"(import "std/may-leak")"#);
    for (go, py, n) in [
        ("r.handle = f", "self.handle = f", 0),
        ("r.handle = (f)", "self.handle = (f)", 0),
        ("r.name = f.Name()", "self.name = f.name", 2),
        ("use(f)", "use(f)", 2),
    ] {
        p.put("r.go",format!("package p\nfunc (r *Reader) Open() {{\n f, err := os.Open(path)\n if err != nil {{ return }}\n {go}\n}}\n"));
        p.put(
            "r.py",
            format!(
                "class Reader:\n    def load(self, path):\n        f = open(path)\n        {py}\n"
            ),
        );
        let out = p.ok(&["query", "leak.ligq", "."]);
        assert_eq!(
            out.matches("[resource-leak]").count(),
            n,
            "{go}, {py}: {out}"
        );
    }
}

#[test]
fn guarded_members_are_scoped_and_invalidated_on_write() {
    let p = Project::new();
    p.put(
        "m.py",
        r#"class User:
    def save(self):
        pass
class File:
    def save(self):
        pass
def check(x, other):
    if isinstance(x, User):
        x.save()
        x = other
        x.save()
    else:
        x.save()
    x.save()
"#,
    );
    p.put("lookup.ligq",r#"(query (unresolved_member_access ?n ?recv ?name) (resolves_to ?n ?d) (emit-diagnostic :kind "overlap" :node ?n))"#);
    let lookup = p.ok(&["query", "lookup.ligq", "."]);
    assert!(lookup.contains("0 hits"), "{lookup}");
    for clause in [
        "(call_target ?n ?d)",
        "(flow_resolves_to ?n ?d)",
        "(match ?n (MemberAccess)) (resolves_to ?n ?d)",
    ] {
        p.put(
            "r.ligq",
            format!(
                r#"(import "std/flow-type")
(query {clause} (match ?d (FunctionDecl name: "save")) (emit-diagnostic :kind "hit" :node ?n))"#
            ),
        );
        for _ in 0..2 {
            let out = p.ok(&["query", "r.ligq", "."]);
            assert_eq!(out.matches("[hit]").count(), 1, "{clause}\n{out}");
            assert!(out.contains("m.py:9:"), "{clause}\n{out}");
        }
    }
}

#[test]
fn typed_parameters_resolve_only_members_of_their_receiver() {
    let p = Project::new();
    p.put("go.mod", "module example.org/p\n\ngo 1.26\n");
    p.put(
        "m.go",
        r#"package p
type User struct {}
type Image struct {}
func (u *User) Save() {}
func test(a,b *User, c *Image) {
    a.Save()
    b.Save()
    c.Save()
}
"#,
    );
    p.put("lookup.ligq",r#"(query (unresolved_member_access ?n ?recv ?name) (resolves_to ?n ?d) (emit-diagnostic :kind "overlap" :node ?n))"#);
    let lookup = p.ok(&["query", "lookup.ligq", "."]);
    assert!(lookup.contains("0 hits"), "{lookup}");
    for clause in [
        "(call_target ?n ?d)",
        "(flow_resolves_to ?n ?d)",
        "(match ?n (MemberAccess)) (resolves_to ?n ?d)",
    ] {
        p.put(
            "r.ligq",
            format!(
                r#"(import "std/flow-type")
(query {clause} (match ?d (FunctionDecl name: "Save")) (emit-diagnostic :kind "hit" :node ?n))"#
            ),
        );
        let out = p.ok(&["query", "r.ligq", "."]);
        assert_eq!(out.matches("[hit]").count(), 2, "{clause}\n{out}");
    }
}

#[test]
fn generic_substitution_reaches_chained_method_calls() {
    for (name, src, target) in [
        (
            "m.go",
            r#"package p
type User struct {}
func (u User) Save() {}
type Box[T any] struct { Value T }
func Identity[T any](x T) T { return x }
func test(b Box[User],u User) {
    b.Value.Save()
    Identity[User](u).Save()
    Identity(u).Save()
}
"#,
            "Save",
        ),
        (
            "m.py",
            r#"class User:
    def save(self):
        pass
class Box[T]:
    value: T
def identity[T](x: T) -> T:
    return x
def test(b: Box[User], u: User):
    b.value.save()
    identity[User](u).save()
    identity(u).save()
"#,
            "save",
        ),
    ] {
        let p = Project::new();
        if name.ends_with("go") {
            p.put("go.mod", "module example.org/p\n\ngo 1.26\n");
        }
        p.put(name, src);
        p.put("q.ligq",format!(r#"(import "std/flow-type")
(query (call_target ?n ?d) (match ?d (FunctionDecl name: "{target}")) (emit-diagnostic :kind "method" :node ?n))
(query (flow_resolves_to ?n ?d) (match ?d (FunctionDecl name: "{target}")) (emit-diagnostic :kind "flow" :node ?n))"#));
        for _ in 0..2 {
            let out = p.ok(&["query", "q.ligq", "."]);
            assert_eq!(out.matches("[method]").count(), 3, "{name}\n{out}");
            assert_eq!(out.matches("[flow]").count(), 3, "{name}\n{out}");
        }
    }
}

#[test]
fn go_type_switch_isolates_each_case() {
    let p = Project::new();
    p.put("go.mod", "module example.org/p\n\ngo 1.26\n");
    p.put(
        "m.go",
        r#"package p
type User struct {}
type Image struct {}
func (u *User) Save() {}
func test(x any) {
    switch v := x.(type) {
    case *User:
        v.Save()
    case *Image:
        v.Save()
    default:
        v.Save()
    }
}
"#,
    );
    p.ok(&["check", "."]);
    p.put("q.ligq",r#"(query (call_target ?n ?d) (match ?d (FunctionDecl name: "Save")) (emit-diagnostic :kind "method" :node ?n))"#);
    let out = p.ok(&["query", "q.ligq", "."]);
    assert_eq!(out.matches("[method]").count(), 1, "{out}");
    assert!(out.contains("m.go:8:"), "{out}");
}

#[test]
fn imported_types_include_properties_inherited_and_contributed_members() {
    let p = Project::new();
    p.put(
        "models.py",
        r#"class User:
    def save(self):
        pass
class Parent:
    @property
    def user(self) -> User:
        return User()
class Holder(Parent):
    def __init__(self):
        self.own = User()
"#,
    );
    p.put(
        "m.py",
        r#"from models import Holder as Container
import models as md
def use(h: Container, u: md.User):
    h.user.save()
    h.own.save()
    u.save()
"#,
    );
    p.put("q.ligq",r#"(import "std/flow-type")
(query (call_target ?n ?d) (match ?d (FunctionDecl name: "save")) (emit-diagnostic :kind "method" :node ?n))"#);
    for _ in 0..2 {
        let out = p.ok(&["query", "q.ligq", "."]);
        assert_eq!(out.matches("[method]").count(), 3, "{out}");
    }
}

#[test]
fn external_python_interfaces_follow_search_roots_without_executing_pth() {
    let p = Project::new();
    let lib = Project::new();
    lib.put("utilities.py", "def greet():\n    return hidden_call()\n");
    p.put(
        "m.py",
        "from utilities import greet\ndef caller():\n    return greet()\n",
    );
    p.put("q.ligq",r#"(query (call_target ?site ?fn) (match ?fn (FunctionDecl name: "greet")) (emit-diagnostic :kind "target" :node ?site))"#);
    let args = ["query", "q.ligq", ".", "--cache-dir", ".lignin-cache"];
    let result = Command::new(env!("CARGO_BIN_EXE_lignin"))
        .current_dir(&p.0)
        .env("PYTHONPATH", &lib.0)
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(
        String::from_utf8_lossy(&result.stdout).contains("[target]"),
        "{result:?}"
    );
    p.put(
        "lignin.toml",
        format!("[python]\nextra_paths=['{}']\n", lib.0.display()),
    );
    for _ in 0..2 {
        let out = p.ok(&args);
        assert!(out.contains("1 hit"), "{out}");
    }
    let site = p.0.join("env/Lib/site-packages");
    std::fs::create_dir_all(&site).unwrap();
    p.put("lignin.toml", "[python]\nvenv='env'\n");
    p.put(
        "env/Lib/site-packages/path.pth",
        format!(
            "import pathlib; pathlib.Path('ran').touch()\n{}\n",
            lib.0.display()
        ),
    );
    assert!(p.ok(&args).contains("1 hit"));
    assert!(!p.0.join("ran").exists());
    p.put(
        "m.py",
        "def caller():\n    from utilities import greet\n    return greet()\n",
    );
    let out = p.ok(&args);
    assert!(out.contains("1 hit"), "{out}");
}

#[test]
fn go_dependency_interfaces_resolve_vendor_and_replace() {
    let p = Project::new();
    let lib = Project::new();
    const SOURCE: &str = "package search\nfunc Find() string { return nested(\"}\") }\nfunc nested(x string) string { return x }\n";
    lib.put("lib.go", SOURCE);
    p.put("go.mod",format!("module host.test/main\ngo 1.26\nrequire example.org/search v1.0.0\nreplace example.org/search => {}\n",lib.0.display()));
    p.put(
        "main.go",
        "package main\nimport \"example.org/search\"\nfunc main(){ search.Find() }\n",
    );
    p.put("q.ligq",r#"(query (call_target ?site ?fn) (match ?fn (FunctionDecl name: "Find")) (emit-diagnostic :kind "target" :node ?site))"#);
    for _ in 0..2 {
        let out = p.ok(&["query", "q.ligq", ".", "--cache-dir", ".lignin-cache"]);
        assert!(out.contains("1 hit"), "{out}");
    }
    std::fs::create_dir_all(p.0.join("vendor/example.org/search")).unwrap();
    p.put(
        "vendor/modules.txt",
        "# example.org/search v1.0.0\nexample.org/search\n",
    );
    p.put("vendor/example.org/search/lib.go", SOURCE);
    lib.put("lib.go", "package search\nfunc Other() {}\n");
    let out = p.ok(&["query", "q.ligq", "."]);
    assert!(out.contains("1 hit"), "{out}");
}
#[test]
fn typeshed_and_missing_dependencies_have_distinct_results() {
    let p = Project::new();
    p.put(
        "m.py",
        "import os\nimport missing_module_123\ndef f():\n    return os.getcwd()\n",
    );
    let check = p.run(&["check", "."]);
    assert!(check.status.success());
    let info = String::from_utf8_lossy(&check.stderr);
    assert!(
        info.contains("2002") && info.contains("missing_module_123") && !info.contains("'os'"),
        "{info}"
    );
    p.put("r.ligq",r#"(query (call_target ?site ?fn) (match ?fn (FunctionDecl name: "getcwd")) (emit-diagnostic :kind "target" :node ?site))"#);
    let out = p.ok(&["query", "r.ligq", "."]);
    assert!(out.contains("1 hit"), "{out}");
}

#[test]
fn rewrites_parenthesize_go_condition_hazards_from_real_fragments() {
    let p = Project::new();
    for (expr, expected) in [
        ("T{}", "(T{})"),
        ("x == T{}", "(x == T{})"),
        ("T{}.Ok()", "(T{}.Ok())"),
        ("x == (T{})", "x == (T{})"),
        ("check(T{})", "check(T{})"),
    ] {
        p.put("f.go", "package p\nfunc f(){ if old() {} }\n");
        p.put("change.ligq",format!(r#"(rewrite change (when (match ?n (CallExpr callee: "old"))) (replace ?n "{expr}"))"#));
        p.ok(&["rewrite", "change.ligq", "f.go", "--apply"]);
        assert_eq!(
            std::fs::read_to_string(p.0.join("f.go")).unwrap(),
            format!("package p\nfunc f(){{ if {expected} {{}} }}\n")
        );
    }
}

#[test]
fn rewrites_coordinate_cross_file_renames_in_one_round() {
    let p = Project::new();
    p.put("go.mod", "module example.net/p\n");
    p.put("a.go", "package p\nfunc Helper() {}\n");
    p.put("b.go", "package p\nfunc use() { Helper() }\n");
    p.put("rename.ligq",r#"
(rewrite declaration (when (match ?decl (FunctionDecl name: "Helper"))) (replace ?decl "func Renamed() {}"))
(rewrite usage (when (match ?ref (IdentifierRef name: "Helper")) (resolves_to ?ref ?decl)) (replace ?ref "Renamed"))
"#);
    p.ok(&["rewrite", "rename.ligq", ".", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("a.go")).unwrap(),
        "package p\nfunc Renamed() {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.0.join("b.go")).unwrap(),
        "package p\nfunc use() { Renamed() }\n"
    );
}

#[test]
#[cfg(feature = "jit")]
fn imported_literal_and_member_typing_reach_query_results() {
    use sha2::{Digest, Sha256};
    let p = Project::new();
    p.put(
        "semantics.lig",
        r#"(grammar semantics (typing sample
            (literal Number int)
            (literal Word str)
            (member-type Access recv member)))"#,
    );
    let grammar = r#"(grammar sample
        (import "semantics" *)
        (lexer (mode default
            (trivia WS #rx"[ \t\r\n]+" :kind space)
            (token ID #rx"[a-z]+")
            (token N #rx"[0-9]+")
            (token DOT ".")))
        (node SourceFile Access Number Word)
        (node Access (field recv Number) "." (field member ID))
        (node Number N)
        (node Word ID))"#;
    p.put("sample.lig", grammar);
    p.put(
        "lignin.toml",
        format!(
            "[[plugins]]\nname='sample'\nkind='tier_a'\npath='sample.lig'\ndigest='{:x}'\n",
            Sha256::digest(grammar)
        ),
    );
    p.put("f.sample", "1.value\n2\nother\n");
    p.put(
        "check.ligq",
        r#"
        (query (local_type_of ?n ?ty) (emit-diagnostic :kind "typed" :node ?n))
        (query (unresolved_member_access ?m ?r "value")
               (local_type_of ?r ?ty) (local_type_of ?n ?ty)
               (emit-diagnostic :kind "integer" :node ?n))
    "#,
    );
    let hits = p.ok(&["query", "check.ligq", "f.sample"]);
    assert_eq!(hits.matches("[typed]").count(), 3, "{hits}");
    assert_eq!(hits.matches("[integer]").count(), 2, "{hits}");
    assert!(
        !hits
            .lines()
            .any(|l| l.contains("[integer]") && l.contains("f.sample:3:")),
        "{hits}"
    );
}

#[test]
#[cfg(feature = "jit")]
fn rewrites_dynamic_language_use_compiled_precedence_and_context() {
    use sha2::{Digest, Sha256};
    let p = Project::new();
    let grammar =
        include_str!("../../../grammars/go/go.lig").replace("(grammar go", "(grammar sample");
    p.put("sample.lig", &grammar);
    p.put(
        "lignin.toml",
        format!(
            "[[plugins]]\nname='sample'\nkind='tier_a'\npath='sample.lig'\ndigest='{:x}'\n",
            Sha256::digest(&grammar)
        ),
    );
    p.put(
        "f.sample",
        "package p\nfunc f(){ if old() {}; return 2 / twice(a + b) }\n",
    );
    p.put(
        "edit.ligq",
        r#"
(rewrite cond (when (match ?n (CallExpr callee: "old"))) (replace ?n "T{}.Ok()"))
(rewrite inline (when (match ?n (CallExpr callee: "twice" args: (?arg)))) (replace ?n "$?arg * 2"))
"#,
    );
    p.ok(&["rewrite", "edit.ligq", "f.sample", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("f.sample")).unwrap(),
        "package p\nfunc f(){ if (T{}.Ok()) {}; return 2 / ((a + b) * 2) }\n"
    );
}

#[test]
fn python_lexical_jumps_use_the_correct_enclosing_declaration() {
    let p = Project::new();
    for (directive, expected) in [("global x", 1), ("nonlocal x", 3), ("pass", 3)] {
        p.put("m.py",format!("x = 0\ndef outer():\n    x = 1\n    def inner():\n        {directive}\n        return x\n"));
        p.put("find.ligq",r#"(query (match ?r (IdentifierRef name: "x")) (resolves_to ?r ?d) (emit-diagnostic :kind "target" :node ?d))"#);
        for _ in 0..2 {
            let hits = p.ok(&["query", "find.ligq", "m.py"]);
            assert!(
                hits.contains(&format!("m.py:{expected}:"))
                    && hits.matches("[target]").count() == 1,
                "{directive} {hits}"
            );
        }
    }
    p.put("m.py","def outer(x):\n    def middle():\n        def inner():\n            nonlocal x\n            return x\n");
    let hits = p.ok(&["query", "find.ligq", "m.py"]);
    assert!(
        hits.contains("m.py:1:") && hits.matches("[target]").count() == 1,
        "{hits}"
    );
    p.put(
        "m.py",
        "def outer(values):\n    items = [(x := item) for item in values]\n    return x\n",
    );
    let hits = p.ok(&["query", "find.ligq", "m.py"]);
    assert!(
        hits.contains("m.py:2:") && hits.matches("[target]").count() == 1,
        "{hits}"
    );
}

#[test]
fn python_star_imports_obey_explicit_exports_and_shadowing() {
    let p = Project::new();
    p.put("items.py","__all__ = ['_visible', 'shared']\ndef _visible(): ...\ndef hidden(): ...\ndef shared(): ...\n");
    p.put(
        "other.py",
        "def shared(): ...\ndef _private(): ...\ndef visible(): ...\n",
    );
    p.put("app.py","from items import *\nfrom other import *\ndef run():\n    _visible()\n    hidden()\n    _private()\n    visible()\n    shared()\n");
    p.put(
        "find.ligq",
        r#"(query (call_target ?n ?d) (emit-diagnostic :kind "hit" :node ?n))"#,
    );
    for _ in 0..2 {
        let hits = p.ok(&["query", "find.ligq", "."]);
        assert!(
            hits.contains("app.py:4:")
                && hits.contains("app.py:7:")
                && hits.matches("[hit]").count() == 2,
            "{hits}"
        );
    }
    p.put("items.py","\"\"\"\n__all__ = ['_visible']\n\"\"\"\n__all__ = [\n    'hidden', # public\n    'shared',\n]\ndef _visible(): ...\ndef hidden(): ...\ndef shared(): ...\n");
    for _ in 0..2 {
        let hits = p.ok(&["query", "find.ligq", "."]);
        assert!(
            hits.contains("app.py:5:")
                && hits.contains("app.py:7:")
                && hits.matches("[hit]").count() == 2,
            "{hits}"
        );
    }
    p.put(
        "app.py",
        "from items import *\nfrom other import *\ndef shared(): ...\ndef run():\n    shared()\n",
    );
    p.put(
        "find.ligq",
        r#"(query (call_target ?n ?d) (emit-diagnostic :kind "target" :node ?d))"#,
    );
    let hits = p.ok(&["query", "find.ligq", "."]);
    assert!(
        hits.contains("app.py:3:") && hits.matches("[target]").count() == 1,
        "{hits}"
    );
}

#[test]
fn python_stub_types_keep_implementation_locations() {
    let p = Project::new();
    p.put(
        "lib.py",
        "def build():\n    return User()\nclass User:\n    def save(self): pass\n",
    );
    p.put(
        "lib.pyi",
        "class User:\n    def save(self) -> None: ...\ndef build() -> User: ...\n",
    );
    p.put(
        "app.py",
        "from lib import build, User\ndef f(u: User):\n    build()\n    u.save()\n",
    );
    p.put("q.ligq",r#"(query (call_target ?n ?d) (match ?d (FunctionDecl)) (emit-diagnostic :kind "target" :node ?d))"#);
    let args = ["query", "q.ligq", ".", "--cache-dir", ".lignin-cache"];
    for _ in 0..2 {
        let out = p.ok(&args);
        assert!(
            out.contains("lib.py:1:") && out.contains("lib.py:4:") && !out.contains("lib.pyi:"),
            "{out}"
        );
    }
    p.put("lib.py","def extra(): pass\ndef build():\n    return User()\nclass User:\n    def save(self): pass\n");
    let out = p.ok(&args);
    assert!(
        out.contains("lib.py:2:") && out.contains("lib.py:5:") && !out.contains("lib.py:1:"),
        "{out}"
    );
}

#[test]
fn python_namespace_packages_aggregate_search_roots() {
    let p = Project::new();
    let left = Project::new();
    let right = Project::new();
    for lib in [&left, &right] {
        std::fs::create_dir(lib.0.join("ns")).unwrap();
    }
    left.put("ns/a.py", "def one(): ...\n");
    right.put("ns/b.py", "def two(): ...\n");
    p.put(
        "lignin.toml",
        format!(
            "[python]\nextra_paths=['{}','{}']\n",
            left.0.display(),
            right.0.display()
        ),
    );
    p.put(
        "app.py",
        "from ns import a, b\ndef f():\n    a.one()\n    b.two()\n",
    );
    p.put("q.ligq",r#"(query (call_target ?n ?d) (match ?d (FunctionDecl)) (emit-diagnostic :kind "hit" :node ?n))"#);
    let args = ["query", "q.ligq", ".", "--cache-dir", ".lignin-cache"];
    for _ in 0..2 {
        let out = p.ok(&args);
        assert_eq!(out.matches("[hit]").count(), 2, "{out}");
    }
    let check = p.run(&["check", "."]);
    assert!(
        !String::from_utf8_lossy(&check.stderr).contains("dependency 'ns'"),
        "{check:?}"
    );
    p.put(
        "app.py",
        "import ns.a\nimport ns.b as b\ndef f():\n    ns.a.one()\n    b.two()\n",
    );
    let out = p.ok(&args);
    assert_eq!(out.matches("[hit]").count(), 2, "{out}");
    left.put("ns/__init__.py", "");
    p.put(
        "app.py",
        "from ns import a, b\ndef f():\n    a.one()\n    b.two()\n",
    );
    let out = p.ok(&args);
    assert_eq!(out.matches("[hit]").count(), 1, "{out}");
}

#[test]
fn rewrites_check_member_bindings_and_allow_simultaneous_swaps() {
    let p = Project::new();
    let source = "class Row:\n    def left(self): pass\n    def right(self): pass\ndef use(row: Row):\n    return row.left()\n";
    p.put("use.py", source);
    let change = r#"(rewrite change (when (match ?r (MemberAccess member: "left")) (resolves_to ?r ?d)) (replace ?r "row.right"))"#;
    p.put("r.ligq", change);
    let out = p.run(&["rewrite", "r.ligq", ".", "--apply"]);
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("binding changed for left"),
        "{out:?}"
    );
    assert_eq!(std::fs::read_to_string(p.0.join("use.py")).unwrap(), source);
    p.put(
        "r.ligq",
        change.replace("(replace ", "(replace :allow-rebind "),
    );
    p.ok(&["rewrite", "r.ligq", ".", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("use.py")).unwrap(),
        source.replace("row.left", "row.right")
    );
    p.put("use.py", "def f(a, b):\n    return a - b\n");
    p.put(
        "r.ligq",
        r#"
(rewrite pa (when (match ?r (ParamDecl name: "a"))) (replace ?r "b"))
(rewrite pb (when (match ?r (ParamDecl name: "b"))) (replace ?r "a"))
(rewrite ra (when (match ?r (IdentifierRef name: "a"))) (replace ?r "b"))
(rewrite rb (when (match ?r (IdentifierRef name: "b"))) (replace ?r "a"))
"#,
    );
    p.ok(&["rewrite", "r.ligq", ".", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("use.py")).unwrap(),
        "def f(b, a):\n    return b - a\n"
    );
}

#[test]
fn go_brackets_distinguish_instantiations_from_local_indexing() {
    let p = Project::new();
    p.put("go.mod", "module example.org/p\n\ngo 1.26\n");
    p.put(
        "defs.go",
        r#"package p
type T struct{}
type Box[A any] struct{ Item A }
func F[A any](x A) A { return x }
func Plain() {}
"#,
    );
    std::fs::create_dir(p.0.join("pkg")).unwrap();
    p.put(
        "pkg/defs.go",
        "package pkg\ntype U struct{}\nfunc Get[A any]() {}\n",
    );
    p.put(
        "m.go",
        r#"package p
import "example.org/p/pkg"
func test(a []int, i int) {
    _ = F[T]
    _ = F[*T]
    _ = F[pkg.U]
    _ = pkg.Get[T]
    _ = Box[T](Box[T]{})
    _ = a[i]
    _ = Plain[i]
}
func shadow(F []int, Box []int, i int) {
    _ = F[i]
    _ = Box[i]
}
"#,
    );
    p.put("q.ligq",r#"(query (match ?n (go::IndexOrTypeArgsExpr)) (resolves_to ?n ?d) (emit-diagnostic :kind "target" :node ?n))"#);
    for _ in 0..2 {
        let out = p.ok(&["query", "q.ligq", "."]);
        assert_eq!(out.matches("[target]").count(), 6, "{out}");
        for n in 4..=8 {
            assert!(out.contains(&format!("m.go:{n}:")), "{out}");
        }
        assert_eq!(out.matches("m.go:8:").count(), 2, "{out}");
    }
}

#[test]
fn typed_local_writes_use_expression_and_context_return_types() {
    let p = Project::new();
    p.put(
        "m.py",
        r#"class User:
    def save(self): ...
class Other:
    def close(self): ...
class Manager:
    def __enter__(self) -> User: ...
def make() -> User: ...
def f(source: Other):
    local: User
    local.save()
    tmp = make()
    tmp.save()
    with Manager() as active:
        active.save()
    copy = tmp
    copy.save()
    copy = source
    copy.close()
    if isinstance(source, User):
        source.save()
    source.close()
def union(value: User | Other):
    value.save()
"#,
    );
    p.put("q.ligq",r#"
(query (call_target ?n ?d) (match ?d (FunctionDecl name: "save")) (emit-diagnostic :kind "save" :node ?n))
(query (call_target ?n ?d) (match ?d (FunctionDecl name: "close")) (emit-diagnostic :kind "close" :node ?n))
"#);
    for _ in 0..2 {
        let out = p.ok(&["query", "q.ligq", "."]);
        assert_eq!(out.matches("[save]").count(), 5, "{out}");
        assert_eq!(out.matches("[close]").count(), 2, "{out}");
        for n in [10, 12, 14, 16, 18, 20, 21] {
            assert!(out.contains(&format!("m.py:{n}:")), "{out}");
        }
    }
    p.put("q.ligq",r#"(import "std/flow-type")
(query (match ?r (IdentifierRef name: "value")) (flow_type_of ?r ?ty) (type_nominal ?ty ?d) (emit-diagnostic :kind "candidate" :node ?d))"#);
    let out = p.ok(&["query", "q.ligq", "."]);
    assert!(
        out.contains("m.py:1:")
            && out.contains("m.py:3:")
            && out.matches("[candidate]").count() == 2,
        "{out}"
    );
}

#[test]
fn type_qualified_access_excludes_instance_fields_and_shadowed_types() {
    let p = Project::new();
    p.put("go.mod", "module example.org/p\n\ngo 1.26\n");
    p.put(
        "m.go",
        r#"package p
type User struct { Hidden int }
func (u User) Save() {}
func f(u User){
    User.Save(u)
    _ = User.Hidden
    _ = u.Hidden
}
func shadow(User int){ User.Save() }
"#,
    );
    p.put(
        "models.py",
        r#"class User:
    @classmethod
    def from_json(cls) -> "User":
        return cls()
    def save(self): ...
class Service:
    default: ClassVar[User] = User()
    client: User
"#,
    );
    p.put(
        "m.py",
        r#"from models import User, Service
def f():
    User.from_json().save()
    User.save(User())
    Service.default.save()
    Service.client.save()
def shadow(User):
    User.save()
"#,
    );
    p.put("q.ligq",r#"(query (match ?n (MemberAccess)) (resolves_to ?n ?d) (emit-diagnostic :kind "target" :node ?n))"#);
    for _ in 0..2 {
        let out = p.ok(&["query", "q.ligq", "."]);
        for want in ["m.go:5:", "m.go:7:", "m.py:3:", "m.py:4:", "m.py:5:"] {
            assert!(out.contains(want), "{out}");
        }
        for miss in ["m.go:6:", "m.go:9:", "m.py:6:", "m.py:8:"] {
            assert!(!out.contains(miss), "{out}");
        }
        assert_eq!(out.matches("[target]").count(), 7, "{out}");
    }
}

#[test]
fn java_imported_parameter_types_limit_member_resolution() {
    let p = Project::new();
    p.put(
        "User.java",
        "package core; public class User { public void save() {} }",
    );
    p.put("Job.java", "package app; import core.User; class Job { void run(User a, String b) { a.save(); b.save(); } }");
    for predicate in [
        "(call_target ?n ?d)",
        "(match ?n (MemberAccess)) (resolves_to ?n ?d)",
    ] {
        p.put(
            "calls.ligq",
            format!(
                r#"(import "std/flow-type")
            (query {predicate} (match ?d (FunctionDecl name: "save"))
                (emit-diagnostic :kind "target" :node ?n))"#
            ),
        );
        let out = p.ok(&["query", "calls.ligq", "."]);
        assert!(
            out.contains("Job.java:1:73:") && out.contains("1 hit)"),
            "{out}"
        );
    }
}

#[test]
fn jsx_import_aliases_and_json_rewrites_use_the_registered_grammars() {
    let p = Project::new();
    p.put("math.js", "export function twice(n) { return n * 2; }");
    p.put("main.jsx", "import {twice as fn} from './math.js';\nexport function render(x) { return <p>{fn(x)}</p> }");
    p.put("settings.json", r#"{"items": [true, 2, null], "count": 7}"#);
    p.put("refs.ligq",r#"(query (match ?n (IdentifierRef name: "fn")) (resolves_to ?n ?d) (emit-diagnostic :kind "bound" :node ?n))"#);
    let result = p.ok(&["query", "refs.ligq", "."]);
    assert!(
        result.contains("main.jsx") && result.contains("1 hit)"),
        "{result}"
    );
    p.put("call.ligq", r#"(rewrite inline (when (match ?n (CallExpr callee: "fn" args: (?arg)))) (replace ?n "twice($?arg)"))"#);
    let js = p.ok(&["rewrite", "call.ligq", "main.jsx"]);
    assert!(js.contains("<p>{twice(x)}</p>"), "{js}");
    p.put(
        "values.ligq",
        r#"(rewrite replace (when (match ?n (json::NumberValue))) (replace ?n "42"))"#,
    );
    let data = p.ok(&["rewrite", "values.ligq", "settings.json"]);
    assert!(
        data.contains(r#"+{"items": [true, 42, null], "count": 42}"#),
        "{data}"
    );
}

#[test]
fn check_reports_missing_nodes_in_all_three_frontends() {
    let p = Project::new();
    for (name, source) in [
        ("config.json", r#"{"x":[1,2,]}"#),
        ("broken.js", "let x = ;"),
        ("Broken.java", "class Broken { int x = ; }"),
    ] {
        p.put(name, source);
        let output = p.run(&["check", name]);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{name}");
        assert!(
            errors.contains("missing required syntax"),
            "{name} {errors}"
        );
    }
}

#[test]
#[cfg(feature = "jit")]
fn plugins_with_the_same_grammar_use_their_own_keys_and_extensions() {
    let p = Project::new();
    p.put(
        "language.lig",
        r#"(grammar sample (lexer (mode default (token A "a"))) (node File A))"#,
    );
    p.put("input.one", "a");
    p.put("input.two", "a");
    let plugin = |name: &str, extension: &str| {
        format!(
            "[[plugins]]\nname='{name}'\nkind='tier_a'\npath='language.lig'\nextensions=['{extension}']\n"
        )
    };
    let first = plugin("first", ".one");
    let second = plugin("second", "two");
    for config in [format!("{first}{second}"), format!("{second}{first}")] {
        p.put("lignin.toml", config);
        p.ok(&["check", "input.one"]);
        p.ok(&["check", "input.two"]);
    }
    for (extra, message) in [
        (
            plugin("first", "two"),
            "duplicate language key plugin:first",
        ),
        (plugin("second", "one"), "duplicate extension one"),
        (plugin("second", ".go"), "duplicate extension go"),
    ] {
        p.put("lignin.toml", format!("{first}{extra}"));
        let output = p.run(&["check", "input.one"]);
        assert!(!output.status.success());
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(err.contains(message), "{err}");
    }
}

#[test]
#[cfg(feature = "jit")]
fn cached_dialects_track_changes_to_the_base_lexer() {
    let p = Project::new();
    p.put(
        "lignin.toml",
        "[[plugins]]\nname='child'\nkind='tier_a'\npath='child.lig'\nextensions=['child']\n",
    );
    let base = r#"(grammar base (lexer (mode default (token A "a"))) (node File A))"#;
    p.put("base.lig", base);
    p.put("middle.lig", r#"(grammar middle (extends "base.lig"))"#);
    p.put("child.lig", r#"(grammar child (extends "middle.lig"))"#);
    p.put("input.child", "a");
    let args = ["check", "input.child", "--cache-dir", "cache"];
    p.ok(&args);
    p.ok(&args);
    p.put("base.lig", base.replace("\"a\"", "\"b\""));
    let out = p.run(&args);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("input.child"));
    p.put("input.child", "b");
    p.ok(&args);
}

#[test]
fn mixed_frontends_find_and_rewrite_calls_in_typed_expressions() {
    let p = Project::new();
    let files = [
        (
            "mod.ts",
            "export function run<T>(x: T) { return twice(x); }",
        ),
        (
            "view.tsx",
            "const View = <T,>(x: T) => <Box>{twice(x)}</Box>;",
        ),
        ("main.c", "typedef int T; T run(T x) { return twice(x); }"),
        (
            "lib.cpp",
            "template<class T> T run(T x) { return twice(x); }",
        ),
        ("Main.cs", "class C { int Run(int x) => twice(x); }"),
        ("Raw.cs", r####"var text = $$$"""{{{twice(x)}}}""";"####),
    ];
    for (name, source) in files {
        p.put(name, source);
    }
    p.ok(&["check", "."]);
    p.put(
        "q.ligq",
        r#"(query (match ?n (CallExpr callee: "twice")) (emit-diagnostic :kind "call" :node ?n))"#,
    );
    let out = p.ok(&["query", "q.ligq", "."]);
    for (name, _) in files {
        assert!(out.contains(name), "{name}: {out}");
    }
    p.put(
        "r.ligq",
        r#"(rewrite inline (when (match ?n (CallExpr callee: "twice" args: (?arg)))) (replace ?n "$?arg * 2"))"#,
    );
    for (name, source) in files {
        let diff = p.ok(&["rewrite", "r.ligq", name]);
        assert!(
            diff.contains(&source.replace("twice(x)", "x * 2")),
            "{name}: {diff}"
        );
    }
}

#[test]
fn rust_html_and_css_use_their_own_query_and_rewrite_entry_points() {
    let p = Project::new();
    p.put("index.html", "<main><span class='tag'>hello</span></main>");
    p.put("style.css", "a:hover { color: red; width: 10px; }");
    p.put("main.rs", "fn demo(x: i32) -> i32 { twice(x + 1) }");
    p.ok(&["check", "."]);
    for (file, pattern) in [
        ("index.html", r#"(html::StartTag name: "span")"#),
        ("style.css", r#"(css::Declaration name: "color")"#),
        ("main.rs", r#"(FunctionDecl name: "demo")"#),
    ] {
        p.put(
            "q.ligq",
            format!(r#"(query (match ?n {pattern}) (emit-diagnostic :kind "item" :node ?n))"#),
        );
        let out = p.ok(&["query", "q.ligq", "."]);
        assert!(out.contains(file) && out.contains("1 hit)"), "{out}");
    }
    for (path, rule, expected) in [
        (
            "index.html",
            r#"(rewrite link (when (match ?n (html::Text))) (replace ?n "welcome"))"#,
            "<span class='tag'>welcome</span>",
        ),
        (
            "style.css",
            r#"(rewrite recolor (when (match ?n (css::Declaration name: "color"))) (replace ?n "color: blue;"))"#,
            "color: blue; width: 10px;",
        ),
        (
            "main.rs",
            r#"(rewrite inline (when (match ?n (CallExpr callee: "twice" args: (?arg)))) (replace ?n "$?arg * 2"))"#,
            "(x + 1) * 2",
        ),
    ] {
        p.put("r.ligq", rule);
        let out = p.ok(&["rewrite", "r.ligq", path]);
        assert!(out.contains(expected), "{path}: {out}");
    }
}

#[test]
fn rust_imports_aliases_and_method_receivers_use_source_signatures() {
    let p = Project::new();
    p.put(
        "model.rs",
        "pub struct User; impl User { pub fn save(&self) {} }",
    );
    p.put("main.rs", "mod model;\nuse crate::model::User as Account;\nfn run(a: &Account, b: &str) { a.save(); b.save(); }");
    for predicate in [
        "(call_target ?n ?d)",
        "(match ?n (MemberAccess)) (resolves_to ?n ?d)",
    ] {
        p.put(
            "q.ligq",
            format!(
                r#"(import "std/flow-type")
            (query {predicate} (match ?d (FunctionDecl name: "save"))
                (emit-diagnostic :kind "target" :node ?n))"#
            ),
        );
        let out = p.ok(&["query", "q.ligq", "."]);
        assert!(
            out.contains("main.rs:3:") && out.contains("1 hit)"),
            "{predicate}: {out}"
        );
    }
}

#[test]
fn scripts_templates_and_codeql_queries_use_their_own_grammar_in_one_workspace() {
    let p = Project::new();
    let cases = [
        (
            ".bashrc",
            "greet() { echo hello; }",
            r#"(FunctionDecl name: "greet")"#,
            "greet() { echo hi; }",
        ),
        (
            "Rakefile",
            "task :build do\n  run(1)\nend",
            r#"(CallExpr callee: "run")"#,
            "run(2)",
        ),
        (
            "index.phtml",
            "<?php echo total(3); ?>",
            r#"(CallExpr callee: "total")"#,
            "total(4)",
        ),
        (
            "calc.jl",
            "x = twice(10)",
            r#"(CallExpr callee: "twice")"#,
            "twice(20)",
        ),
        ("word.regexp", "[a-z]+", "(regex::CharacterClass)", "[A-Z]"),
        (
            "docs.jsdoc",
            "/** @returns {int} */",
            "(jsdoc::TypeTag)",
            "@returns {number}",
        ),
        (
            "show.ejs",
            "<b><%= name %></b>",
            "(embedded_template::OutputDirective)",
            "<%= label %>",
        ),
        (
            "module.qll",
            "predicate valid(int i) { i > 0 }",
            "(ql::CompareExpr)",
            "i >= 0",
        ),
        (
            "catalog.dbscheme",
            "item(int id: @item);",
            r#"(ql_dbscheme::Table name: "item")"#,
            "item(unique int id: @item);",
        ),
    ];
    for (name, source, _, _) in cases {
        p.put(name, source);
    }
    p.ok(&["check", "."]);
    for (name, _, pattern, replacement) in cases {
        p.put(
            "q.ligq",
            format!(r#"(query (match ?n {pattern}) (emit-diagnostic :kind "item" :node ?n))"#),
        );
        let out = p.ok(&["query", "q.ligq", "."]);
        assert!(
            out.contains(name) && out.contains("1 hit)"),
            "{name}: {out}"
        );
        p.put(
            "r.ligq",
            format!(r#"(rewrite edit (when (match ?n {pattern})) (replace ?n "{replacement}"))"#),
        );
        let diff = p.ok(&["rewrite", "r.ligq", name]);
        assert!(diff.contains(replacement), "{name}: {diff}");
    }
}

#[test]
fn bundled_frontend_check_errors_include_the_source_path() {
    let p = Project::new();
    for (file, source) in [
        ("broken.rs", "fn broken() { let x = ; }"),
        ("broken.css", ".bad { color: ; }"),
        ("broken.htm", "<div>text</span>"),
        ("broken.ts", "interface I { p: ; }"),
        ("broken.tsx", "const x = <A.B></A.C>;"),
        ("broken.c", "int f(void) { return x + ; }"),
        ("broken.hpp", "template<class T> struct S { T value;"),
        ("broken.cs", "class C { int Add(int x) => x + ; }"),
        ("broken.sh", "if [[ -f $1 ]]; then echo \"$(cat \"$1\")\";"),
        ("broken.rb", "def greet(x)\n  \"Hi #{x}\"\n"),
        ("broken.php", "<?php function f(int $x) { return $x + ;"),
        ("broken.jl", "struct Point{T}\n    x::T\n"),
        ("broken.regex", "(?<word>[a-z]+"),
        ("broken.jsdoc", "/** @type {{x: number} */"),
        ("broken.erb", "<b><%= name"),
        ("broken.ql", "from int i where i = select i"),
        ("broken.dbscheme", "items(int id: );"),
    ] {
        p.put(file, source);
        let out = p.run(&["check", file]);
        let diagnostics = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success() && diagnostics.contains(file),
            "{diagnostics}"
        );
    }
}
