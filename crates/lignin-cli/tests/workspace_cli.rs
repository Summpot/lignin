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
(query (match ?r (py::ReturnStmt)) (emit-diagnostic :kind "py" :node ?r))"#,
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
    p.put("refs.ligq",r#"(query (resolves_to ?r ?d) (match ?d (py::ImportAlias)) (emit-diagnostic :kind "alias" :node ?r))"#);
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
        r#"(rewrite audit (when (match ?s (py::ReturnStmt))) (replace ?s "audit()
$?s"))"#,
    );
    p.ok(&["rewrite", "audit.ligq", "f.py", "--apply"]);
    assert_eq!(
        std::fs::read_to_string(p.0.join("f.py")).unwrap(),
        "def f(flag):\n    if flag:\n        audit()\n        return 1\n    audit()\n    return 2\n"
    );
}

#[test]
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
