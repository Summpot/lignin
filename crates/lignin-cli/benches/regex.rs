//! Measure lexer construction separately from scanning with the generated DFAs.
use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use lignin_grammar_lower::regex_dfa::DfaBuilder;
use lignin_lang_go::generated::parser_lir::raw_tokens as go;
use lignin_lang_javascript::generated::parser_lir::raw_tokens as js;
use lignin_lang_json::generated::parser_lir::raw_tokens as json;
use lignin_lang_python::generated::parser_lir::raw_tokens as python;
use lignin_std::RawToken;

fn compile(c: &mut Criterion) {
    let keywords: Vec<_> = (0..128).map(|i| format!("keyword_{i}")).collect();
    let patterns = [
        r"[_\p{XID_Start}][_\p{XID_Continue}]*",
        r"[0-9]+(\.[0-9]+)?([eE][+-]?[0-9]+)?",
        r"//[^\r\n\u{2028}\u{2029}]*",
        r"/\*([^*]|\*+[^*/])*\*+/",
        r#""([^"\\\r\n]|\\.)*""#,
        r"[ \t\r\n]+",
    ];
    let mut group = c.benchmark_group("regex_compile");
    group.bench_function("dfa", |b| {
        b.iter(|| {
            let mut dfa = DfaBuilder::new();
            for (i, keyword) in keywords.iter().enumerate() {
                dfa.add_literal(keyword, i, i as u16 + 1);
            }
            for (i, pattern) in patterns.iter().enumerate() {
                let id = keywords.len() + i;
                dfa.add_regex(pattern, id, id as u16 + 1).unwrap();
            }
            dfa.build().unwrap()
        });
    });
    let word: String = (0x4e00..0x5000)
        .map(|n| char::from_u32(n).unwrap())
        .collect();
    group.bench_function("unicode_literal", |b| {
        b.iter(|| {
            let mut dfa = DfaBuilder::new();
            dfa.add_literal(black_box(&word), 0, 1);
            dfa.build().unwrap()
        });
    });
    let grammar = include_str!("../../../grammars/javascript/javascript.lig");
    group.bench_function("lower_javascript", |b| {
        b.iter(|| lignin_codegen::lower_source(black_box(grammar), None).unwrap());
    });
    group.finish();
}

fn checksum(tokens: impl Iterator<Item = RawToken>) -> usize {
    tokens.fold(0, |sum, t| sum.wrapping_add(t.kind as usize + t.range.end))
}

fn scan(c: &mut Criterion) {
    let mut group = c.benchmark_group("regex_scan");
    let mut case = |name: &str, source: String, run: fn(&str) -> usize| {
        group.throughput(Throughput::Bytes(source.len() as u64));
        group.bench_function(name, |b| b.iter(|| run(black_box(&source))));
    };
    case("go_header", "package lexer\n".into(), |s| checksum(go(s)));
    case(
        "go_source",
        include_str!("../../../xtask/benchmarks/valid_go.go").repeat(64),
        |s| checksum(go(s)),
    );
    case(
        "python_source",
        "def add(x: int, y: int = 2):\n    return x + y # sum\n\n".repeat(1024),
        |s| checksum(python(s)),
    );
    case(
        "js_source",
        "const value = data.items[i]?.name ?? 'unknown';\n".repeat(1024),
        |s| checksum(js(s)),
    );
    case(
        "json_source",
        r#"{"key":"sample","items":[1,12.5e-2,true,null]}"#.repeat(1024),
        |s| checksum(json(s)),
    );
    case(
        "identifiers",
        format!("{} ", "name_123".repeat(64)).repeat(128),
        |s| checksum(go(s)),
    );
    case(
        "unicode",
        "变量名_αλφα42 = 函数(参数)\n".repeat(2048),
        |s| checksum(python(s)),
    );
    case(
        "decimal",
        format!("{}.25e+12 ", "12345678".repeat(64)).repeat(128),
        |s| checksum(json(s)),
    );
    case(
        "line_comment",
        format!("//{}\r\n", "a comment ".repeat(128)).repeat(64),
        |s| checksum(go(s)),
    );
    case(
        "js_comment",
        format!("//{}\u{2028}", "a comment ".repeat(128)).repeat(64),
        |s| checksum(js(s)),
    );
    case(
        "js_unicode_comment",
        format!("//{}\u{2029}", "注释".repeat(256)).repeat(64),
        |s| checksum(js(s)),
    );
    case(
        "block_comment",
        format!("/*{}*/", "a comment ".repeat(128)).repeat(64),
        |s| checksum(go(s)),
    );
    case(
        "string",
        format!("\"{}\"", "abc中文".repeat(128)).repeat(64),
        |s| checksum(json(s)),
    );
    case(
        "escaped_string",
        format!("\"{}\"", r#"abcd\n"#.repeat(128)).repeat(64),
        |s| checksum(python(s)),
    );
    group.finish();
}

fn collect(c: &mut Criterion) {
    let mut group = c.benchmark_group("regex_collect");
    let scan = lignin_lang_go::generated::parser_lir::PARSER.raw_tokens;
    for (name, source) in [
        ("snippet", "f(x, y+1)".to_owned()),
        (
            "file",
            include_str!("../../../xtask/benchmarks/valid_go.go").repeat(64),
        ),
    ] {
        group.throughput(Throughput::Bytes(source.len() as u64));
        group.bench_function(name, |b| b.iter(|| scan(black_box(&source))));
    }
    group.finish();
}

criterion_group!(benches, compile, scan, collect);
criterion_main!(benches);
