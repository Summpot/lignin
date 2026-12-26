use std::hint::black_box;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use lignin_lang_go::parse_go;
use lignin_lang_python::parse_python;

fn build_go_corpus(funcs: usize) -> String {
    let mut s = String::with_capacity(funcs * 120);
    s.push_str("package bench\n\n");
    for i in 0..funcs {
        s.push_str(&format!(
            "func fn_{i}(x int) int {{\n\tif x > 0 {{\n\t\treturn x + {i}\n\t}}\n\treturn 0\n}}\n\n"
        ));
    }
    s
}

fn build_python_corpus(funcs: usize) -> String {
    let mut s = String::with_capacity(funcs * 100);
    for i in 0..funcs {
        s.push_str(&format!(
            "def fn_{i}(x: int) -> int:\n    if x > 0:\n        return x + {i}\n    return 0\n\n"
        ));
    }
    s
}

fn bench_go_aot_parse(c: &mut Criterion) {
    let src = build_go_corpus(200);
    let mut g = c.benchmark_group("parse_throughput");
    g.throughput(Throughput::Bytes(src.len() as u64));
    g.bench_function("go_aot", |b| {
        b.iter(|| {
            let t = parse_go(black_box(&src));
            black_box(t.erased_skeleton.arena.structural_digest);
        });
    });
    g.finish();
}

fn bench_python_aot_parse(c: &mut Criterion) {
    let src = build_python_corpus(200);
    let mut g = c.benchmark_group("parse_throughput");
    g.throughput(Throughput::Bytes(src.len() as u64));
    g.bench_function("python_aot", |b| {
        b.iter(|| {
            let t = parse_python(black_box(&src));
            black_box(t.erased_skeleton.arena.structural_digest);
        });
    });
    g.finish();
}

criterion_group!(benches, bench_go_aot_parse, bench_python_aot_parse);
criterion_main!(benches);
