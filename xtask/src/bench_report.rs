//! Spec 10 §1 Quantitative Benchmark & Memory Inflation Measurement Harness

use std::hint::black_box;
use std::time::Instant;

use lignin_lang_go::parse_go;
use lignin_lang_python::parse_python;
use lignin_syntax::GreenArena;
use lignin_wasm::{FuelInstrumentConfig, SandboxConfig, WasmtimeSandbox, instrument_wasm_fuel, run_instrumented_without_engine_fuel};
use wasm_encoder::{
    BlockType, CodeSection, ExportKind, ExportSection, Function, FunctionSection, Instruction,
    Module, TypeSection, ValType,
};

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

fn arena_bytes(a: &GreenArena) -> usize {
    a.nodes.len() * std::mem::size_of::<lignin_syntax::NodeHeader>()
        + a.slots.len() * std::mem::size_of::<lignin_syntax::TaggedSlot>()
        + a.tokens.len() * std::mem::size_of::<lignin_syntax::TokenData>()
        + a.trivia.len() * std::mem::size_of::<lignin_syntax::TriviaData>()
        + a.token_text.len()
        + a.trivia_text.len()
}

fn build_inf_wasm() -> Vec<u8> {
    let mut m = Module::new();
    let mut types = TypeSection::new();
    types.ty().function([ValType::I32, ValType::I32], [ValType::I32]);
    m.section(&types);
    let mut funcs = FunctionSection::new();
    funcs.function(0);
    m.section(&funcs);
    let mut exports = ExportSection::new();
    exports.export("resolve_member", ExportKind::Func, 0);
    m.section(&exports);
    let mut code = CodeSection::new();
    let mut f = Function::new([]);
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::I32Const(0));
    f.instruction(&Instruction::End);
    code.function(&f);
    m.section(&code);
    m.finish()
}

pub fn run_bench_report() {
    println!("=== Lignin Spec 10 §1 Quantitative Benchmark Report ===");

    // 1. Go AOT throughput & arena inflation
    let go_src = build_go_corpus(500);
    let go_iters = 50usize;
    let t0 = Instant::now();
    let mut go_arena_sz = 0usize;
    let mut go_ast_ids_sz = 0usize;
    for _ in 0..go_iters {
        let t = parse_go(black_box(&go_src));
        go_arena_sz = arena_bytes(&t.live_root.arena);
        go_ast_ids_sz = t.skeleton_ast_ids.node_to_local.len() * 4
            + t.skeleton_ast_ids.local_to_node.len() * 4;
        black_box(t.erased_skeleton.arena.structural_digest);
    }
    let go_elapsed = t0.elapsed().as_secs_f64();
    let go_mb_s = (go_src.len() * go_iters) as f64 / (1024.0 * 1024.0) / go_elapsed;
    let go_inf = go_arena_sz as f64 / go_src.len() as f64;
    let go_inf_with_ids = (go_arena_sz + go_ast_ids_sz) as f64 / go_src.len() as f64;
    println!("Go AOT throughput:         {go_mb_s:7.2} MB/s  (target >= 30 MB/s)");
    println!("Go GreenArena inflation:   {go_inf:7.2}x      (target <= 5.5x)");
    println!("Go Arena+AstId inflation:  {go_inf_with_ids:7.2}x      (target <= 6.5x)");

    // 2. Python AOT throughput & arena inflation
    let py_src = build_python_corpus(500);
    let py_iters = 50usize;
    let t1 = Instant::now();
    let mut py_arena_sz = 0usize;
    for _ in 0..py_iters {
        let t = parse_python(black_box(&py_src));
        py_arena_sz = arena_bytes(&t.live_root.arena);
        black_box(t.erased_skeleton.arena.structural_digest);
    }
    let py_elapsed = t1.elapsed().as_secs_f64();
    let py_mb_s = (py_src.len() * py_iters) as f64 / (1024.0 * 1024.0) / py_elapsed;
    let py_inf = py_arena_sz as f64 / py_src.len() as f64;
    println!("Python AOT throughput:     {py_mb_s:7.2} MB/s  (target >= 20 MB/s)");
    println!("Python GreenArena infl.:   {py_inf:7.2}x      (target <= 5.5x)");

    // 3. Tier B Wasmtime engine Fuel fuse latency
    let inf_wasm = build_inf_wasm();
    let sandbox = WasmtimeSandbox::new(SandboxConfig {
        fuel_budget: 20_000,
        max_memory_bytes: 1024 * 1024,
    })
    .unwrap();
    let hook = sandbox.load_member_hook("inf", &inf_wasm, None).unwrap();
    let sg = lignin_sem::ScopeGraph::new();
    let cfg = lignin_sem::ScopeLanguageConfig::go();
    let view = lignin_sem::LocalSemanticView {
        graph: &sg,
        cfg: &cfg,
    };
    let t2 = Instant::now();
    let _ = lignin_sem::MemberResolutionHook::resolve_member(
        &hook,
        &view,
        &lignin_sem::TypeTerm::Dynamic,
        &[],
        "Foo",
    );
    let fuse_ms = t2.elapsed().as_secs_f64() * 1000.0;
    println!("Wasmtime fuel fuse:        {fuse_ms:7.3} ms    (target <= 5.0 ms)");

    // 4. Static fuel-instrumented Wasm fuse latency (engine fuel OFF)
    let inst = instrument_wasm_fuel(
        &inf_wasm,
        FuelInstrumentConfig {
            fuel_budget: 2_000,
            trusted_uninstrumented: false,
        },
    )
    .unwrap();
    let t3 = Instant::now();
    let _ = run_instrumented_without_engine_fuel(&inst, "resolve_member");
    let static_fuse_ms = t3.elapsed().as_secs_f64() * 1000.0;
    println!("Static Wasm fuel fuse:     {static_fuse_ms:7.3} ms    (target <= 5.0 ms)");
}
