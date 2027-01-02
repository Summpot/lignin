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

fn parse_file(language: &str, label: &str, input: &str) -> Vec<Case> {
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
        let mut header = title.trim().lines();
        let title = header.next().expect("empty corpus title");
        let mut error = false;
        let mut restricted = false;
        let mut selected = false;
        for tag in header.map(str::trim) {
            if tag == ":error" {
                error = true;
            } else if let Some(name) = tag
                .strip_prefix(":language(")
                .and_then(|s| s.strip_suffix(')'))
            {
                restricted = true;
                selected |= name == language;
            } else if !tag.is_empty() {
                panic!("unsupported corpus header in {label}/{title}: {tag}");
            }
        }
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
            error || expected.contains('('),
            "missing expected tree in {label}/{title}"
        );
        if restricted && !selected {
            continue;
        }
        cases.push(Case {
            name: format!("{label}/{title}"),
            source,
            error: error || expected.contains("(ERROR") || expected.contains("(MISSING"),
        });
    }
    cases
}

pub(crate) fn cases(dir: &Path, language: &str) -> Vec<Case> {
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
            language,
            &file.file_name().unwrap().to_string_lossy(),
            &input,
        ));
    }
    assert!(
        !cases.is_empty(),
        "no cases for {language} in {}",
        dir.display()
    );
    cases
}

pub(crate) fn corpus_dir(root: &Path, language: &str) -> std::path::PathBuf {
    let repo = match language {
        "csharp" => "c-sharp",
        "tsx" => "typescript",
        "embedded_template" => "embedded-template",
        "ql_dbscheme" => "ql-dbscheme",
        _ => language,
    };
    root.join(format!("tree-sitter-{repo}/test/corpus"))
}

fn verify<L: StaticSyntaxLanguage>(
    root: &Path,
    events: fn(&str) -> Vec<lignin_syntax::FlatEvent>,
    all_targets: bool,
) -> bool {
    let name = L::PARSER.name;
    let cases = cases(&corpus_dir(root, name), name);
    let mut passed = 0;
    let mut unexpected_errors = 0;
    let mut missed_errors = 0;
    let mut lossless_failures = 0;
    for case in &cases {
        // Compare the same generated parser as the cross-backend check below.
        // In particular, C# must not select a configured preprocessor view.
        let tree = (L::PARSER.parse_file)(&case.source);
        let clean = tree.diagnostics.is_empty() && !tree.is_incomplete();
        let lossless = tree.live_root.text(L::static_token_text) == case.source;
        let expected_clean = !case.error;
        if clean == expected_clean && lossless {
            passed += 1;
        } else {
            unexpected_errors += usize::from(expected_clean && !clean);
            missed_errors += usize::from(case.error && clean);
            lossless_failures += usize::from(!lossless);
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
        "{name}: {passed}/{} passed ({} expected errors), mismatches={}, unexpected errors={unexpected_errors}, missed errors={missed_errors}, round-trip failures={lossless_failures}",
        cases.len(),
        cases.iter().filter(|c| c.error).count(),
        cases.len() - passed,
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

pub fn run(root: &Path, all_targets: bool, languages: Option<&str>) -> bool {
    macro_rules! check {
        ($frontend:ident, $language:ident) => {
            verify::<$frontend::$language>(
                root,
                $frontend::generated::parser_lir::parse_events,
                all_targets,
            )
        };
    }

    // The nightly acceptance check uses the pinned checkouts in CI.
    let mut ok = true;
    for name in languages
        .unwrap_or(
            "json,javascript,java,html,css,rust,typescript,c,cpp,\
                    bash,ruby,php,julia,regex,jsdoc,embedded_template,ql,ql_dbscheme",
        )
        .split(',')
    {
        ok &= match name {
            "json" => check!(lignin_lang_json, JsonLanguage),
            "javascript" => check!(lignin_lang_javascript, JavascriptLanguage),
            "java" => check!(lignin_lang_java, JavaLanguage),
            "html" => check!(lignin_lang_html, HtmlLanguage),
            "css" => check!(lignin_lang_css, CssLanguage),
            "rust" => check!(lignin_lang_rust, RustLanguage),
            "typescript" => check!(lignin_lang_typescript, TypescriptLanguage),
            "tsx" => check!(lignin_lang_tsx, TsxLanguage),
            "c" => check!(lignin_lang_c, CLanguage),
            "cpp" => check!(lignin_lang_cpp, CppLanguage),
            "csharp" => check!(lignin_lang_csharp, CsharpLanguage),
            "bash" => check!(lignin_lang_bash, BashLanguage),
            "ruby" => check!(lignin_lang_ruby, RubyLanguage),
            "php" => check!(lignin_lang_php, PhpLanguage),
            "julia" => check!(lignin_lang_julia, JuliaLanguage),
            "regex" => check!(lignin_lang_regex, RegexLanguage),
            "jsdoc" => check!(lignin_lang_jsdoc, JsdocLanguage),
            "embedded_template" => check!(lignin_lang_embedded_template, EmbeddedTemplateLanguage),
            "ql" => check!(lignin_lang_ql, QlLanguage),
            "ql_dbscheme" => check!(lignin_lang_ql_dbscheme, QlDbschemeLanguage),
            "ocaml" => check!(lignin_lang_ocaml, OcamlLanguage),
            "scala" => check!(lignin_lang_scala, ScalaLanguage),
            "haskell" => check!(lignin_lang_haskell, HaskellLanguage),
            "verilog" => check!(lignin_lang_verilog, VerilogLanguage),
            "agda" => check!(lignin_lang_agda, AgdaLanguage),
            "fluent" => check!(lignin_lang_fluent, FluentLanguage),
            _ => {
                eprintln!("unknown corpus language '{name}'");
                return false;
            }
        };
    }
    ok
}

#[test]
fn corpus_cases_preserve_source_and_detect_expected_recovery() {
    let cases = parse_file(
        "json",
        "fixture",
        "===\nok\n===\n\nx\n\n---\n(root)\n===\nbad\n===\na\n---\n(root (MISSING name))\n",
    );
    assert_eq!(cases.len(), 2);
    assert_eq!(cases[0].source, "\nx\n");
    assert!(!cases[0].error);
    assert!(cases[1].error);
    let flagged = parse_file("json", "fixture", "===\ninvalid\n:error\n===\nx\n---\n");
    assert_eq!(flagged[0].name, "fixture/invalid");
    assert!(flagged[0].error);
}

#[test]
fn shared_corpus_filters_dialect_markers() {
    let input = "===\ncommon\n===\nx\n---\n(root)\n\
        ===\nassertion\n:language(typescript)\n===\n<T>x\n---\n(root)\n\
        ===\njsx\n:language(tsx)\n:error\n===\n<X>\n---\n(root)\n";
    let ts = parse_file("typescript", "shared", input);
    let tsx = parse_file("tsx", "shared", input);
    assert_eq!(ts.len(), 2);
    assert_eq!(tsx.len(), 2);
    assert_eq!(ts[0].name, tsx[0].name);
    assert_eq!(ts[1].source, "<T>x");
    assert_eq!(tsx[1].source, "<X>");
    assert!(tsx[1].error);
}
