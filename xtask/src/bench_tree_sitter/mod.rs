//! Paired, syntax-only benchmarks for the bundled Rust AOT parsers and
//! Tree-sitter's native parsers. See `cargo bench-tree-sitter --help`.
mod edits;
mod fixture;
mod timing;

use crate::verify_tree_sitter::{self, Case};
use clap::Parser;
use lignin_std::{GeneratedParser, StaticSyntaxLanguage};
use lignin_syntax::{BoundaryReuseCtx, LigninFileTree, StaticTokenTextFn};
use serde::Serialize;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use tree_sitter::Parser as TsParser;

use edits::Edits;
use timing::{Measurement, Timings};

#[derive(Parser)]
#[command(
    bin_name = "cargo bench-tree-sitter",
    about = "Pair Lignin AOT and Tree-sitter on identical UTF-8 inputs"
)]
struct Options {
    /// Comma-separated language names. Defaults to all matching languages.
    #[arg(long = "language", value_delimiter = ',')]
    languages: Vec<String>,
    /// Approximate generated file sizes in KiB. Comma-separated.
    #[arg(long, default_value = "64", value_delimiter = ',', value_parser = clap::value_parser!(u32).range(1..=4096))]
    kib: Vec<u32>,
    /// Number of timed passes over each full-parse workload.
    #[arg(long, default_value_t = 31, value_parser = clap::value_parser!(u32).range(1..))]
    samples: u32,
    /// Number of timed forward/undo pairs per generated edit scenario.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..))]
    edit_pairs: u32,
    /// Measure full parses of clean files under DIR instead of generating fixtures.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["kib", "edit_pairs"])]
    sources: Option<PathBuf>,
    /// Measure clean test/corpus cases from tree-sitter-<language> checkouts in DIR.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["sources", "kib", "edit_pairs"])]
    corpus: Option<PathBuf>,
    /// Save metrics, per-sample timings and input fingerprints.
    #[arg(long, value_name = "FILE")]
    json: Option<PathBuf>,
}

struct Frontend {
    parser: &'static GeneratedParser,
    parse: fn(&str, Option<&BoundaryReuseCtx>) -> LigninFileTree,
    text: StaticTokenTextFn,
    extensions: &'static [&'static str],
    language: tree_sitter::Language,
}

impl Frontend {
    fn new<L: StaticSyntaxLanguage>(language: tree_sitter::Language) -> Self {
        Self {
            parser: L::PARSER,
            parse: L::parse_file,
            text: L::static_token_text,
            extensions: L::EXTENSIONS,
            language,
        }
    }

    fn clean(&self, tree: &LigninFileTree, source: &str) -> bool {
        tree.diagnostics.is_empty()
            && !tree.is_incomplete()
            && tree.live_root.text(self.text) == source
    }

    fn ts_parser(&self) -> TsParser {
        let mut parser = TsParser::new();
        parser
            .set_language(&self.language)
            .expect("compatible Tree-sitter grammar");
        parser
    }
}

fn frontends() -> [Frontend; 22] {
    [
        Frontend::new::<lignin_lang_go::GoLanguage>(tree_sitter_go::LANGUAGE.into()),
        Frontend::new::<lignin_lang_python::PythonLanguage>(tree_sitter_python::LANGUAGE.into()),
        Frontend::new::<lignin_lang_javascript::JavascriptLanguage>(
            tree_sitter_javascript::LANGUAGE.into(),
        ),
        Frontend::new::<lignin_lang_typescript::TypescriptLanguage>(
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        ),
        Frontend::new::<lignin_lang_tsx::TsxLanguage>(tree_sitter_typescript::LANGUAGE_TSX.into()),
        Frontend::new::<lignin_lang_c::CLanguage>(tree_sitter_c::LANGUAGE.into()),
        Frontend::new::<lignin_lang_cpp::CppLanguage>(tree_sitter_cpp::LANGUAGE.into()),
        Frontend::new::<lignin_lang_csharp::CsharpLanguage>(tree_sitter_c_sharp::LANGUAGE.into()),
        Frontend::new::<lignin_lang_java::JavaLanguage>(tree_sitter_java::LANGUAGE.into()),
        Frontend::new::<lignin_lang_rust::RustLanguage>(tree_sitter_rust::LANGUAGE.into()),
        Frontend::new::<lignin_lang_json::JsonLanguage>(tree_sitter_json::LANGUAGE.into()),
        Frontend::new::<lignin_lang_html::HtmlLanguage>(tree_sitter_html::LANGUAGE.into()),
        Frontend::new::<lignin_lang_css::CssLanguage>(tree_sitter_css::LANGUAGE.into()),
        Frontend::new::<lignin_lang_bash::BashLanguage>(tree_sitter_bash::LANGUAGE.into()),
        Frontend::new::<lignin_lang_ruby::RubyLanguage>(tree_sitter_ruby::LANGUAGE.into()),
        Frontend::new::<lignin_lang_php::PhpLanguage>(tree_sitter_php::LANGUAGE_PHP.into()),
        Frontend::new::<lignin_lang_julia::JuliaLanguage>(tree_sitter_julia::LANGUAGE.into()),
        Frontend::new::<lignin_lang_regex::RegexLanguage>(tree_sitter_regex::LANGUAGE.into()),
        Frontend::new::<lignin_lang_jsdoc::JsdocLanguage>(tree_sitter_jsdoc::LANGUAGE.into()),
        Frontend::new::<lignin_lang_embedded_template::EmbeddedTemplateLanguage>(
            tree_sitter_embedded_template::LANGUAGE.into(),
        ),
        Frontend::new::<lignin_lang_ql::QlLanguage>(tree_sitter_ql::LANGUAGE.into()),
        Frontend::new::<lignin_lang_ql_dbscheme::QlDbschemeLanguage>(
            tree_sitter_ql_dbscheme::LANGUAGE.into(),
        ),
    ]
}

#[derive(Default, Serialize)]
struct Coverage {
    inputs: usize,
    expected_errors: usize,
    lignin_errors: Vec<String>,
    tree_sitter_errors: Vec<String>,
}

#[derive(Serialize)]
struct ResultRow {
    language: &'static str,
    coverage: Coverage,
    inputs_timed: usize,
    bytes: usize,
    corpus_blake3: String,
    grammar_digest: String,
    full: Measurement,
    value: Option<Edits>,
    tail: Option<Edits>,
    item: Option<Edits>,
}

fn measure_full(
    f: &Frontend,
    ts: &mut TsParser,
    inputs: &[String],
    samples: u32,
    coverage: Coverage,
) -> Result<ResultRow, String> {
    let bytes = inputs.iter().map(String::len).sum::<usize>();
    if bytes == 0 {
        return Err(format!(
            "{}: no nonempty inputs accepted by both parsers out of {} inputs",
            f.parser.name, coverage.inputs
        ));
    }
    let mut hash = blake3::Hasher::new();
    for source in inputs {
        hash.update(&(source.len() as u64).to_le_bytes());
        hash.update(source.as_bytes());
    }
    // Parse and release each tree. The parser is warm, but neither side gets
    // a previous tree. No I/O, validation or tree traversal in these loops.
    let lignin = || {
        for src in inputs {
            black_box((f.parse)(black_box(src), None));
        }
    };
    let mut tree_sitter = || {
        for src in inputs {
            black_box(ts.parse(black_box(src.as_bytes()), None).unwrap());
        }
    };
    for _ in 0..3 {
        lignin();
        tree_sitter();
    }
    let mut timings = Timings::default();
    for _ in 0..samples {
        timings.pair(lignin, &mut tree_sitter);
    }
    Ok(ResultRow {
        language: f.parser.name,
        coverage,
        inputs_timed: inputs.len(),
        bytes,
        corpus_blake3: hash.finalize().to_string(),
        grammar_digest: format!("{:x}", f.parser.digest),
        full: timings.summarize(Some(bytes)),
        value: None,
        tail: None,
        item: None,
    })
}

fn generated(f: &Frontend, kib: u32, samples: u32, pairs: u32) -> Result<ResultRow, String> {
    let name = f.parser.name;
    let input = fixture::generate(name, kib as usize * 1024);
    let mut ts = f.ts_parser();
    let src = &input.source;
    let tree = (f.parse)(src, None);
    if !f.clean(&tree, src) {
        return Err(format!(
            "{name}: generated input failed Lignin validation: {:?}",
            tree.diagnostics.first()
        ));
    }
    drop(tree);
    if ts.parse(src, None).unwrap().root_node().has_error() {
        return Err(format!(
            "{name}: generated input failed Tree-sitter validation"
        ));
    }
    let mut row = measure_full(
        f,
        &mut ts,
        std::slice::from_ref(src),
        samples,
        Coverage {
            inputs: 1,
            ..Default::default()
        },
    )?;
    let mut time = |changes: &[fixture::Change]| {
        edits::measure(f, &mut ts, src, changes, pairs as usize).map(Some)
    };
    row.value = time(&input.values)?;
    row.tail = time(&input.tails)?;
    row.item = time(&[input.item])?;
    Ok(row)
}

fn source_paths(root: &Path, output: Option<&Path>) -> std::io::Result<Vec<PathBuf>> {
    let mut pending = vec![std::path::absolute(root)?];
    let exclude = output.map(std::path::absolute).transpose()?;
    let mut files = Vec::new();
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if ty.is_file() && Some(entry.path().as_path()) != exclude.as_deref() {
                files.push(entry.path());
            } else if ty.is_dir()
                && !entry.file_name().to_string_lossy().starts_with('.')
                && entry.file_name() != "target"
            {
                pending.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

fn source_cases<'a>(
    root: &'a Path,
    files: &'a [PathBuf],
    ext: &'static [&'static str],
) -> impl Iterator<Item = Result<Case, String>> + 'a {
    files
        .iter()
        .filter(|path| lignin_bundled::source_extension(path).is_some_and(|e| ext.contains(&e)))
        .map(move |path| {
            let source =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(Case {
                name: path
                    .strip_prefix(root)
                    .unwrap_or(path)
                    .display()
                    .to_string(),
                source,
                error: false,
            })
        })
}

fn measure_cases(
    f: &Frontend,
    cases: impl IntoIterator<Item = Result<Case, String>>,
    samples: u32,
) -> Result<Option<ResultRow>, String> {
    let mut ts = f.ts_parser();
    let mut inputs = Vec::new();
    let mut coverage = Coverage::default();
    for case in cases {
        let Case {
            source,
            name,
            error,
        } = case?;
        coverage.inputs += 1;
        if error {
            coverage.expected_errors += 1;
            continue;
        }
        let tree = (f.parse)(&source, None);
        if tree.live_root.text(f.text) != source {
            return Err(format!("{name}: Lignin did not preserve the source"));
        }
        let l_error = !tree.diagnostics.is_empty() || tree.is_incomplete();
        let ts_error = ts.parse(&source, None).unwrap().root_node().has_error();
        if l_error {
            coverage.lignin_errors.push(name.clone());
        }
        if ts_error {
            coverage.tree_sitter_errors.push(name);
        }
        if !l_error && !ts_error {
            inputs.push(source);
        }
    }
    if coverage.inputs == 0 {
        return Ok(None);
    }
    measure_full(f, &mut ts, &inputs, samples, coverage).map(Some)
}

fn display(row: &ResultRow) {
    let full = &row.full;
    println!(
        "{:<12} {:>9} B  {:>4}/{:<4} inputs   full {:>7.2} / {:>7.2} MiB/s   {:>6.2}x",
        row.language,
        row.bytes,
        row.inputs_timed,
        row.coverage.inputs,
        full.lignin.mib_per_second.unwrap(),
        full.tree_sitter.mib_per_second.unwrap(),
        full.tree_sitter_over_lignin_time
    );
    if row.inputs_timed != row.coverage.inputs {
        println!(
            "  Excluded {} expected errors. Other errors (may overlap): Lignin {}, Tree-sitter {}",
            row.coverage.expected_errors,
            row.coverage.lignin_errors.len(),
            row.coverage.tree_sitter_errors.len()
        );
    }
    for (label, scenario) in [
        ("value", &row.value),
        ("tail", &row.tail),
        ("item", &row.item),
    ] {
        if let Some(edits) = scenario {
            let times = &edits.timing;
            println!(
                "  {label:<6} p50 {:>8.2} / {:>8.2} us   p95 {:>8.2} / {:>8.2} us   {:>6.2}x   leaf {}  list {}  total {}",
                times.lignin.median_us,
                times.tree_sitter.median_us,
                times.lignin.p95_us,
                times.tree_sitter.p95_us,
                times.tree_sitter_over_lignin_time,
                edits.lignin_leaf_edits,
                edits.lignin_list_edits,
                times.lignin.samples_ns.len()
            );
        }
    }
}

pub fn run(args: &[String]) -> Result<(), String> {
    let opts = Options::parse_from(args);
    if cfg!(debug_assertions) {
        return Err("Use cargo bench-tree-sitter for a release build.".into());
    }
    let all = frontends();
    for name in &opts.languages {
        if !all.iter().any(|f| f.parser.name == name) {
            return Err(format!("no paired benchmark for {name}"));
        }
    }
    let sources = opts
        .sources
        .as_deref()
        .map(|root| {
            let files = source_paths(root, opts.json.as_deref())?;
            std::path::absolute(root).map(|p| (p, files))
        })
        .transpose()
        .map_err(|e| format!("reading source directory: {e}"))?;
    let mut rows = Vec::new();
    println!(
        "Lignin AOT / Tree-sitter, {} full passes. Ratio = Tree-sitter time / Lignin time (>1 favors Lignin).",
        opts.samples
    );
    for f in all {
        if !opts.languages.is_empty() && !opts.languages.iter().any(|n| n == f.parser.name) {
            continue;
        }
        let row = if let Some((root, files)) = &sources {
            measure_cases(&f, source_cases(root, files, f.extensions), opts.samples)?
        } else if let Some(root) = &opts.corpus {
            let dir = verify_tree_sitter::corpus_dir(root, f.parser.name);
            if dir.is_dir() {
                measure_cases(
                    &f,
                    verify_tree_sitter::cases(&dir, f.parser.name)
                        .into_iter()
                        .map(Ok),
                    opts.samples,
                )?
            } else {
                None
            }
        } else {
            for &kib in &opts.kib {
                let row = generated(&f, kib, opts.samples, opts.edit_pairs)?;
                display(&row);
                rows.push(row);
            }
            continue;
        };
        if let Some(row) = row {
            display(&row);
            rows.push(row);
        } else if !opts.languages.is_empty() {
            return Err(format!("no {} inputs found", f.parser.name));
        }
    }
    if rows.is_empty() {
        return Err("no supported files found".into());
    }
    if let Some(path) = opts.json {
        // Use the lockfile from this build even when the binary is run elsewhere.
        let lock = include_str!("../../../Cargo.lock");
        let manifest = toml::from_str::<toml::Table>(lock).expect("Cargo.lock is TOML");
        let versions: std::collections::BTreeMap<_, _> = manifest["package"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|package| {
                let name = package.get("name")?.as_str()?;
                if name != "tree-sitter" && !name.starts_with("tree-sitter-") {
                    return None;
                }
                let mut version = package.get("version")?.as_str()?.to_owned();
                // Unreleased Git fixes can share a version with a published crate.
                if let Some(source) = package.get("source").and_then(|v| v.as_str())
                    && source.starts_with("git+")
                    && let Some((_, rev)) = source.rsplit_once('#')
                {
                    version.push_str("+git.");
                    version.push_str(rev);
                }
                Some((name, version))
            })
            .collect();
        let output = serde_json::json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "workload": if sources.is_some() { "sources" } else if opts.corpus.is_some() { "corpus" } else { "generated" },
            "cargo_lock_blake3": blake3::hash(lock.as_bytes()).to_string(),
            "lignin_version": env!("CARGO_PKG_VERSION"),
            "tree_sitter_crates": versions,
            "samples": opts.samples,
            "edit_pairs": if sources.is_some() || opts.corpus.is_some() { 0 } else { opts.edit_pairs },
            "results": rows
        });
        let bytes = serde_json::to_vec_pretty(&output).map_err(|e| e.to_string())?;
        std::fs::write(&path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

#[test]
fn all_paired_parsers_accept_and_reverse_their_edits() {
    for f in frontends() {
        let row = generated(&f, 2, 2, 2).unwrap();
        assert_eq!(row.inputs_timed, 1);
        assert!(row.bytes >= 2048);
        let value = row.value.unwrap();
        assert_eq!(value.timing.lignin.samples_ns.len(), 4);
        assert_eq!(value.timing.tree_sitter.samples_ns.len(), 4);
        assert_eq!(row.tail.unwrap().timing.lignin.samples_ns.len(), 4);
        let item = row.item.unwrap();
        assert_eq!(item.lignin_leaf_edits, 0);
        assert_eq!(item.lignin_list_edits, 4, "{}", f.parser.name);
        if f.parser.name == "python" {
            assert_eq!(value.lignin_leaf_edits, 4);
        }
    }
}

#[test]
fn exclude_expected_errors_and_only_time_the_clean_intersection() {
    let parsers = frontends();
    let f = parsers.iter().find(|f| f.parser.name == "json").unwrap();
    let items = [
        ("ok", "[1]", false),
        ("bad", "{", false),
        ("negative", "true", true),
    ]
    .map(|(name, source, error)| {
        Ok(Case {
            name: name.into(),
            source: source.into(),
            error,
        })
    });
    let row = measure_cases(f, items, 2).unwrap().unwrap();
    assert_eq!(row.coverage.inputs, 3);
    assert_eq!(row.coverage.expected_errors, 1);
    assert_eq!(row.coverage.lignin_errors, ["bad"]);
    assert_eq!(row.coverage.tree_sitter_errors, ["bad"]);
    assert_eq!(row.inputs_timed, 1);
    assert_eq!(row.bytes, 3);
    assert!(row.value.is_none());
}

#[test]
fn benchmark_modes_and_sample_counts_are_checked() {
    for args in [
        &["bench", "--sources", "src", "--kib", "10"][..],
        &["bench", "--corpus", "corpus", "--edit-pairs", "1"],
        &["bench", "--sources", "src", "--corpus", "cases"],
        &["bench", "--samples", "0"],
        &["bench", "--edit-pairs", "0"],
    ] {
        assert!(Options::try_parse_from(args).is_err());
    }
    let opts =
        Options::try_parse_from(["bench", "--language", "go,rust", "--kib", "4,64"]).unwrap();
    assert_eq!(opts.kib, [4, 64]);
    assert_eq!(opts.languages, ["go", "rust"]);
}
