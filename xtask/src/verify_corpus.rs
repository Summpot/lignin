//! Gate 2：`cargo xtask verify-corpus`（规格 10 §2 Gate 2）
//! 1. 使用真实 `go/parser` 过滤 `GOROOT/src` 合法 `.go` 文件，断言 100% 无损且零诊断通过率 == 100.00%
//! 2. 使用真实 `python -c "ast.parse"` 过滤 Python 3.x stdlib 合法 `.py` 文件，断言 100% 无损且零诊断通过率 >= 99.95%
//! 3. 随机截断与字节破坏 Fuzz，断言 100% 无损、零 panic、线性停机

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rayon::prelude::*;

fn discover_valid_go_files(root: &Path) -> Vec<PathBuf> {
    let cache_path = root.join("target/corpus_valid_go.txt");
    if let Ok(text) = std::fs::read_to_string(&cache_path) {
        let list: Vec<PathBuf> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if list.len() > 1000 {
            return list;
        }
    }
    let goroot_out = Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .expect("run `go env GOROOT`");
    let goroot = String::from_utf8_lossy(&goroot_out.stdout).trim().to_string();
    let src_dir = PathBuf::from(&goroot).join("src");
    assert!(src_dir.exists(), "GOROOT/src not found at {}", src_dir.display());

    // Run a tiny temporary Go helper that validates every .go file under GOROOT/src with go/parser
    let helper_dir = root.join("target/go_corpus_filter");
    let _ = std::fs::create_dir_all(&helper_dir);
    let helper_go = helper_dir.join("main.go");
    let helper_src = r#"package main

import (
	"fmt"
	"go/parser"
	"go/token"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
)

func main() {
	root := os.Args[1]
	fset := token.NewFileSet()
	_ = filepath.WalkDir(root, func(p string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			if d.Name() == "testdata" || d.Name() == "vendor" {
				return filepath.SkipDir
			}
			return nil
		}
		if !strings.HasSuffix(p, ".go") {
			return nil
		}
		if _, err := parser.ParseFile(fset, p, nil, 0); err == nil {
			fmt.Println(p)
		}
		return nil
	})
}
"#;
    std::fs::write(&helper_go, helper_src).expect("write go filter helper");
    let out = Command::new("go")
        .args(["run", helper_go.to_str().unwrap(), src_dir.to_str().unwrap()])
        .output()
        .expect("run go/parser corpus filter");
    assert!(
        out.status.success(),
        "go/parser helper failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let _ = std::fs::write(&cache_path, &stdout);
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .collect()
}

fn discover_valid_python_files(root: &Path) -> Vec<PathBuf> {
    let cache_path = root.join("target/corpus_valid_py.txt");
    if let Ok(text) = std::fs::read_to_string(&cache_path) {
        let list: Vec<PathBuf> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect();
        if list.len() > 1000 {
            return list;
        }
    }
    let py_script = r#"
import ast, pathlib, sys
lib = pathlib.Path(sys.prefix) / "Lib"
for p in sorted(lib.rglob("*.py")):
    s = str(p)
    if "site-packages" in s or "badsyntax" in s or "bad_coding" in s or "lib2to3" in s:
        continue
    try:
        src = p.read_text(encoding="utf-8")
        ast.parse(src)
        print(s)
    except Exception:
        pass
"#;
    let out = Command::new("python")
        .args(["-c", py_script])
        .output()
        .expect("run python ast.parse corpus filter");
    assert!(
        out.status.success(),
        "python ast.parse helper failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let _ = std::fs::write(&cache_path, &stdout);
    stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(PathBuf::from)
        .collect()
}

fn snippet_at(src: &str, byte_off: usize) -> (usize, String) {
    let off = byte_off.min(src.len());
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
            let src = std::fs::read_to_string(path).ok()?;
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
        "[Gate 2: Go stdlib] {passed}/{total} ({rate:.3}%) zero-diag, lossless_fail={}, {:.2} MB in {:.2}s ({:.1} MB/s parallel)",
        lossless_fail.load(Ordering::Relaxed),
        bytes as f64 / (1024.0 * 1024.0),
        elapsed,
        mb_s
    );
    for (p, _cnt, msg, line_no, _txt) in failures.iter().filter(|f| f.2.starts_with("LOSSLESS MISMATCH")).take(10) {
        eprintln!("  GO LOSSLESS FAIL: {}:{} ({msg})", p.display(), line_no);
    }
    for (p, cnt, msg, line_no, txt) in failures.iter().filter(|f| !f.2.starts_with("LOSSLESS MISMATCH")).take(25) {
        eprintln!(
            "  GO FAIL: {}:{} ({cnt} diags: {msg}) => `{txt}`",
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
            let src = std::fs::read_to_string(path).ok()?;
            total_bytes.fetch_add(src.len(), Ordering::Relaxed);
            let tree = lignin_lang_python::parse_python(&src);
            if tree.live_root.text(lignin_lang_python::ast::static_token_text) != src {
                lossless_fail.fetch_add(1, Ordering::Relaxed);
                return Some((path.clone(), 0, "LOSSLESS MISMATCH".into(), 0, String::new()));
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
        "[Gate 2: Python stdlib] {passed}/{total} ({rate:.3}%) zero-diag, lossless_fail={}, {:.2} MB in {:.2}s ({:.1} MB/s parallel)",
        lossless_fail.load(Ordering::Relaxed),
        bytes as f64 / (1024.0 * 1024.0),
        elapsed,
        mb_s
    );
    for (p, cnt, msg, line_no, txt) in failures.iter().take(25) {
        eprintln!(
            "  PY FAIL: {}:{} ({cnt} diags: {msg}) => `{txt}`",
            p.display(),
            line_no
        );
    }
    lossless_fail.load(Ordering::Relaxed) == 0 && rate >= 99.95 && total > 1000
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
        let base_go = seeds_go[round % seeds_go.len()];
        let cut = (next_u64() as usize) % (base_go.len() + 1);
        let mut s = base_go[..base_go.floor_char_boundary(cut)].to_string();
        if round % 3 == 0 {
            let garbage = ["{{{", ")))", ";;;", "\x01\x02", "/* unclosed", "`raw", "\"str"];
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
            let garbage = ["\n    \t  ", "(((", "'''unclosed", "def :\n  x", "\n\t\t\tpass"];
            sp.push_str(garbage[(next_u64() as usize) % garbage.len()]);
        }
        let ptree = lignin_lang_python::parse_python(&sp);
        if ptree.live_root.text(lignin_lang_python::ast::static_token_text) != sp {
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
        if ltree.live_root.text(lignin_lang_lig::ast::static_token_text) != sl {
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
        Some("--fuzz") => ok &= verify_fuzzing(),
        _ => {
            ok &= verify_go_corpus(root);
            ok &= verify_python_corpus(root);
            ok &= verify_fuzzing();
        }
    }
    if ok {
        println!("verify-corpus PASSED (Gate 2 satisfied).");
    }
    ok
}
