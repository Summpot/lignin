//! Offline compatibility check for Tree-sitter's text corpus format.
//! Expected trees are used for their error markers only. Lignin has its own AST.
use std::path::Path;

use lignin_std::StaticSyntaxLanguage;

use crate::{ExpectIo, read_source, repo_root, verify_lir};

pub(crate) struct Case {
    pub name: String,
    pub source: String,
    pub error: bool,
}

fn divider(line: &str, ch: char) -> bool {
    let line = line.trim_end();
    line.len() >= 3 && line.chars().all(|c| c == ch)
}

fn parse_file(label: &str, input: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut lines = input.split_inclusive('\n').peekable();
    while let Some(header) = lines.next() {
        if header.trim().is_empty() {
            continue;
        }
        assert!(divider(header, '='), "missing case header in {label}");
        let mut title = String::new();
        loop {
            let line = lines.next().expect("unterminated corpus header");
            if divider(line, '=') {
                break;
            }
            title.push_str(line);
        }
        let title = title.trim();
        let marker = title.strip_suffix("\n:error");
        let title = marker.unwrap_or(title).trim_end();
        assert!(
            !title.is_empty() && !title.contains('\n'),
            "unsupported corpus header in {label}: {title}"
        );
        let mut source = String::new();
        loop {
            let line = lines.next().expect("missing expected tree separator");
            if divider(line, '-') {
                break;
            }
            source.push_str(line);
        }
        if source.ends_with('\n') {
            source.pop();
        }
        let mut expected = String::new();
        while let Some(line) = lines.next_if(|line| !divider(line, '=')) {
            expected.push_str(line);
        }
        assert!(
            expected.contains('('),
            "missing expected tree in {label}/{title}"
        );
        cases.push(Case {
            name: format!("{label}/{title}"),
            source,
            error: marker.is_some() || expected.contains("(ERROR") || expected.contains("(MISSING"),
        });
    }
    assert!(!cases.is_empty(), "no cases in {label}");
    cases
}

pub(crate) fn cases(dir: &Path) -> Vec<Case> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .expect_io(dir.display())
        .map(|entry| entry.expect_io(dir.display()).path())
        .filter(|p| p.extension().is_some_and(|e| e == "txt"))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no corpus files in {}", dir.display());
    let mut cases = Vec::new();
    for file in files {
        let input = read_source(&file).replace("\r\n", "\n");
        cases.extend(parse_file(
            &file.file_name().unwrap().to_string_lossy(),
            &input,
        ));
    }
    cases
}

fn verify<L: StaticSyntaxLanguage>(
    root: &Path,
    name: &str,
    events: fn(&str) -> Vec<lignin_syntax::FlatEvent>,
    all_targets: bool,
) -> bool {
    let dir = root.join(format!("tree-sitter-{name}/test/corpus"));
    let cases = cases(&dir);
    let mut passed = 0;
    for case in &cases {
        let tree = L::parse_file(&case.source, None);
        let clean = tree.diagnostics.is_empty() && !tree.is_incomplete();
        let lossless = tree.live_root.text(L::static_token_text) == case.source;
        if clean != case.error && lossless {
            passed += 1;
        } else {
            eprintln!(
                "{name}/{}: expected error={}, incomplete={}, lossless={}, first diagnostic={:?}",
                case.name,
                case.error,
                tree.is_incomplete(),
                lossless,
                tree.diagnostics.first()
            );
        }
    }
    println!(
        "{name}: {passed}/{} passed ({} expected errors)",
        cases.len(),
        cases.iter().filter(|c| c.error).count()
    );
    let mut ok = passed == cases.len();
    if all_targets {
        let samples: Vec<_> = cases
            .iter()
            .map(|c| (c.name.as_str(), c.source.as_str()))
            .collect();
        ok &= verify_lir::verify_grammar_3targets(
            name,
            &repo_root().join(format!("grammars/{name}/{name}.lig")),
            L::PARSER.parse_file,
            events,
            L::static_token_text,
            &samples,
        );
    }
    ok
}

pub fn run(root: &Path, all_targets: bool) -> bool {
    let mut ok = true;
    ok &= verify::<lignin_lang_json::JsonLanguage>(
        root,
        "json",
        lignin_lang_json::generated::parser_lir::parse_events,
        all_targets,
    );
    ok &= verify::<lignin_lang_javascript::JavascriptLanguage>(
        root,
        "javascript",
        lignin_lang_javascript::generated::parser_lir::parse_events,
        all_targets,
    );
    ok &= verify::<lignin_lang_java::JavaLanguage>(
        root,
        "java",
        lignin_lang_java::generated::parser_lir::parse_events,
        all_targets,
    );
    ok &= verify::<lignin_lang_html::HtmlLanguage>(
        root,
        "html",
        lignin_lang_html::generated::parser_lir::parse_events,
        all_targets,
    );
    ok &= verify::<lignin_lang_css::CssLanguage>(
        root,
        "css",
        lignin_lang_css::generated::parser_lir::parse_events,
        all_targets,
    );
    ok &= verify::<lignin_lang_rust::RustLanguage>(
        root,
        "rust",
        lignin_lang_rust::generated::parser_lir::parse_events,
        all_targets,
    );
    ok
}

#[test]
fn corpus_cases_preserve_source_and_detect_expected_recovery() {
    let cases = parse_file(
        "fixture",
        "===\nok\n===\n\nx\n\n---\n(root)\n===\nbad\n===\na\n---\n(root (MISSING name))\n",
    );
    assert_eq!(cases.len(), 2);
    assert_eq!(cases[0].source, "\nx\n");
    assert!(!cases[0].error);
    assert!(cases[1].error);
    let flagged = parse_file("fixture", "===\ninvalid\n:error\n===\nx\n---\n(root)\n");
    assert_eq!(flagged[0].name, "fixture/invalid");
    assert!(flagged[0].error);
}
