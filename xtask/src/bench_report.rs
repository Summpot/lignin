//! Spec 10 §1 Quantitative Benchmark & Memory Inflation Measurement Harness

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use lignin_base::{LanguageId, TextRange, TextSize};
use lignin_db::{LanguageBundle, RootKind, VfsPath, Workspace};
use lignin_lang_go::{GoLanguage, parse_go};
use lignin_lang_python::{PythonLanguage, parse_python};
use lignin_sem::CfgSyntaxKinds;
use lignin_std::StaticSyntaxAdapter;
use lignin_syntax::GreenArena;
use lignin_wasm::{
    FuelInstrumentConfig, SandboxConfig, WasmtimeSandbox, instrument_wasm_fuel,
    run_instrumented_without_engine_fuel,
};
use wasm_encoder::{
    BlockType, CodeSection, ExportKind, ExportSection, Function, FunctionSection, Instruction,
    Module, TypeSection, ValType,
};

fn build_go_micro_corpus(funcs: usize) -> String {
    let mut s = String::with_capacity(funcs * 120);
    s.push_str("package bench\n\n");
    for i in 0..funcs {
        s.push_str(&format!(
            "func fn_{i}(x int) int {{\n\tif x > 0 {{\n\t\treturn x + {i}\n\t}}\n\treturn 0\n}}\n\n"
        ));
    }
    s
}

/// Realistic-density Go corpus (~160 tokens/KB, doc comments, longer identifiers, string literals)
fn build_go_realistic_corpus(funcs: usize) -> String {
    let mut s = String::with_capacity(funcs * 640);
    s.push_str("package servicehandler\n\nimport (\n\t\"context\"\n\t\"errors\"\n\t\"fmt\"\n)\n\n");
    for i in 0..funcs {
        s.push_str(&format!(
            concat!(
                "// ProcessRequest_{i} validates incoming payload fields and formats a response message.\n",
                "func ProcessRequest_{i}(requestID string, payloadSize int, retryCount int) string {{\n",
                "\t// Reject invalid payload sizes before allocating response buffers.\n",
                "\tif payloadSize <= 0 {{\n",
                "\t\treturn \"invalid_payload_size_error_message\"\n",
                "\t}}\n",
                "\t// Cap retries to avoid cascading upstream timeout amplification.\n",
                "\tconst maxRetryLimit = 5\n",
                "\tvar formattedMessage = \"request_accepted_successfully\"\n",
                "\tif retryCount > maxRetryLimit {{\n",
                "\t\tformattedMessage = \"retry_limit_exceeded_fallback_response\"\n",
                "\t}}\n",
                "\t// Combine identifier prefix with normalized length counter.\n",
                "\treturn formattedMessage\n",
                "}}\n\n"
            ),
            i = i
        ));
    }
    s
}

fn build_python_micro_corpus(funcs: usize) -> String {
    let mut s = String::with_capacity(funcs * 100);
    for i in 0..funcs {
        s.push_str(&format!(
            "def fn_{i}(x: int) -> int:\n    if x > 0:\n        return x + {i}\n    return 0\n\n"
        ));
    }
    s
}

/// Realistic-density Python corpus (~160 tokens/KB, comments, docstrings, longer identifiers)
fn build_python_realistic_corpus(funcs: usize) -> String {
    let mut s = String::with_capacity(funcs * 600);
    for i in 0..funcs {
        s.push_str(&format!(
            concat!(
                "# Compute normalized billing summary for customer account batch {i}.\n",
                "def process_billing_batch_{i}(account_identifier: str, item_quantity: int, retry_limit: int) -> str:\n",
                "    # Validate incoming batch size prior to running aggregation rules.\n",
                "    status_message = \"billing_batch_processed_successfully\"\n",
                "    if item_quantity <= 0:\n",
                "        status_message = \"invalid_item_quantity_rejected_by_validator\"\n",
                "    elif retry_limit > 5:\n",
                "        status_message = \"retry_limit_exceeded_fallback_response\"\n",
                "    # Return normalized status string for downstream telemetry collector.\n",
                "    return status_message\n\n"
            ),
            i = i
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
    types
        .ty()
        .function([ValType::I32, ValType::I32], [ValType::I32]);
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

fn percentile_ms(samples_ns: &mut [u128], p: f64) -> f64 {
    if samples_ns.is_empty() {
        return 0.0;
    }
    samples_ns.sort_unstable();
    let idx = ((samples_ns.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(samples_ns.len() - 1);
    samples_ns[idx] as f64 / 1_000_000.0
}

pub fn run_bench_report() {
    println!("=== Lignin Spec 10 §1 Quantitative Benchmark Report ===");

    // 1. Realistic-density Go AOT throughput & arena inflation (Spec 03 §1.1 baseline)
    let go_real = build_go_realistic_corpus(200);
    let go_real_iters = 50usize;
    let t = Instant::now();
    let mut go_real_sz = 0usize;
    let mut go_real_ids_sz = 0usize;
    for _ in 0..go_real_iters {
        let tr = parse_go(black_box(&go_real));
        go_real_sz = arena_bytes(&tr.live_root.arena);
        go_real_ids_sz = tr.skeleton_ast_ids.node_to_local.len() * 4
            + tr.skeleton_ast_ids.local_to_node.len() * 4;
        black_box(tr.erased_skeleton.arena.structural_digest);
    }
    let go_real_mb_s =
        (go_real.len() * go_real_iters) as f64 / (1024.0 * 1024.0) / t.elapsed().as_secs_f64();
    let go_real_inf = go_real_sz as f64 / go_real.len() as f64;
    let go_real_inf_ids = (go_real_sz + go_real_ids_sz) as f64 / go_real.len() as f64;
    {
        let tr = parse_go(&go_real);
        let a = &tr.live_root.arena;
        let kb = go_real.len() as f64 / 1024.0;
        println!(
            "Go REALISTIC AOT:          {go_real_mb_s:7.2} MB/s  (target >= 30 MB/s)"
        );
        println!(
            "Go REALISTIC GreenArena:   {go_real_inf:7.2}x      (target <= 5.5x) | Arena+AstId: {go_real_inf_ids:.2}x (target <= 6.5x)"
        );
        println!(
            "  [per KB: {:.0} nodes, {:.0} slots, {:.0} tok, {:.0} triv, {}B txt, {} diags, {} bounds]",
            a.nodes.len() as f64 / kb,
            a.slots.len() as f64 / kb,
            a.tokens.len() as f64 / kb,
            a.trivia.len() as f64 / kb,
            ((a.token_text.len() + a.trivia_text.len()) as f64 / kb) as usize,
            tr.diagnostics.len(),
            tr.boundaries.entries.len(),
        );
        if let Some(d) = tr.diagnostics.first() {
            println!("  [first diag] {:?}", d);
        }
    }

    // 2. Realistic-density Python AOT throughput & arena inflation
    let py_real = build_python_realistic_corpus(200);
    let py_real_iters = 50usize;
    let t = Instant::now();
    let mut py_real_sz = 0usize;
    let mut py_real_ids_sz = 0usize;
    for _ in 0..py_real_iters {
        let tr = parse_python(black_box(&py_real));
        py_real_sz = arena_bytes(&tr.live_root.arena);
        py_real_ids_sz = tr.skeleton_ast_ids.node_to_local.len() * 4
            + tr.skeleton_ast_ids.local_to_node.len() * 4;
        black_box(tr.erased_skeleton.arena.structural_digest);
    }
    let py_real_mb_s =
        (py_real.len() * py_real_iters) as f64 / (1024.0 * 1024.0) / t.elapsed().as_secs_f64();
    let py_real_inf = py_real_sz as f64 / py_real.len() as f64;
    let py_real_inf_ids = (py_real_sz + py_real_ids_sz) as f64 / py_real.len() as f64;
    {
        let tr = parse_python(&py_real);
        let a = &tr.live_root.arena;
        let kb = py_real.len() as f64 / 1024.0;
        println!(
            "Python REALISTIC AOT:      {py_real_mb_s:7.2} MB/s  (target >= 20 MB/s)"
        );
        println!(
            "Python REALISTIC Arena:    {py_real_inf:7.2}x      (target <= 5.5x) | Arena+AstId: {py_real_inf_ids:.2}x (target <= 6.5x)"
        );
        println!(
            "  [per KB: {:.0} nodes, {:.0} slots, {:.0} tok, {:.0} triv, {}B txt, {} diags, {} bounds]",
            a.nodes.len() as f64 / kb,
            a.slots.len() as f64 / kb,
            a.tokens.len() as f64 / kb,
            a.trivia.len() as f64 / kb,
            ((a.token_text.len() + a.trivia_text.len()) as f64 / kb) as usize,
            tr.diagnostics.len(),
            tr.boundaries.entries.len(),
        );
        if let Some(d) = tr.diagnostics.first() {
            println!("  [first diag] {:?}", d);
        }
    }

    // 3. Dense synthetic micro-stress (Go & Python)
    let go_src = build_go_micro_corpus(500);
    let go_iters = 50usize;
    let t0 = Instant::now();
    let mut go_arena_sz = 0usize;
    for _ in 0..go_iters {
        let tr = parse_go(black_box(&go_src));
        go_arena_sz = arena_bytes(&tr.live_root.arena);
        black_box(tr.erased_skeleton.arena.structural_digest);
    }
    let go_mb_s = (go_src.len() * go_iters) as f64 / (1024.0 * 1024.0) / t0.elapsed().as_secs_f64();
    println!(
        "Go MICRO-STRESS AOT:       {go_mb_s:7.2} MB/s  | GreenArena infl: {:.2}x",
        go_arena_sz as f64 / go_src.len() as f64
    );

    let py_src = build_python_micro_corpus(500);
    let py_iters = 50usize;
    let t1 = Instant::now();
    let mut py_arena_sz = 0usize;
    for _ in 0..py_iters {
        let tr = parse_python(black_box(&py_src));
        py_arena_sz = arena_bytes(&tr.live_root.arena);
        black_box(tr.erased_skeleton.arena.structural_digest);
    }
    let py_mb_s = (py_src.len() * py_iters) as f64 / (1024.0 * 1024.0) / t1.elapsed().as_secs_f64();
    println!(
        "Python MICRO-STRESS AOT:   {py_mb_s:7.2} MB/s  | GreenArena infl: {:.2}x",
        py_arena_sz as f64 / py_src.len() as f64
    );

    // 4. 10,000-line file Tier 1 incremental edit P99 & Tier 2 header-insert P99
    let big_go = build_go_realistic_corpus(800); // ~10,400 lines (short 15-line funcs)
    let full_t0 = Instant::now();
    let _ = parse_go(black_box(&big_go));
    let full_ms = full_t0.elapsed().as_secs_f64() * 1000.0;

    let mut ws = Workspace::new();
    ws.register_language(LanguageBundle {
        language_id: LanguageId(2),
        syntax: Arc::new(StaticSyntaxAdapter::<GoLanguage>::default()),
        semantic: None,
        facts: None,
        cfg_kinds: CfgSyntaxKinds::default(),
    });
    let fid = ws.add_file(VfsPath::new("bench.go"), RootKind::Workspace, LanguageId(2), &big_go);

    // Tier 1: edit inside the first function body (alternating same-length replacements after initial shrink)
    let marker = "retryCount > maxRetryLimit";
    let off = big_go.find(marker).expect("marker present");
    let mut cur_len = marker.len();
    let mut t1_samples = Vec::with_capacity(40);
    for step in 0..40 {
        let rep = if step % 2 == 0 {
            "retryCount > 4"
        } else {
            "retryCount > 5"
        };
        let range = TextRange::new(TextSize(off as u32), TextSize((off + cur_len) as u32));
        cur_len = rep.len();
        let s0 = Instant::now();
        ws.edit_file(fid, range, rep);
        t1_samples.push(s0.elapsed().as_nanos());
    }
    let t1_p99 = percentile_ms(&mut t1_samples, 0.99);

    // Tier 2: insert a new function near the top of the file
    let insert_pos = big_go.find("// ProcessRequest_0").expect("header marker");
    let new_fn = "func AddedHeaderFn(a int) int {\n\treturn a + 1\n}\n\n";
    let mut t2_samples = Vec::with_capacity(20);
    for step in 0..20 {
        let s0 = Instant::now();
        if step % 2 == 0 {
            ws.edit_file(
                fid,
                TextRange::empty(TextSize(insert_pos as u32)),
                new_fn,
            );
        } else {
            ws.edit_file(
                fid,
                TextRange::new(
                    TextSize(insert_pos as u32),
                    TextSize((insert_pos + new_fn.len()) as u32),
                ),
                "",
            );
        }
        t2_samples.push(s0.elapsed().as_nanos());
    }
    let t2_p99 = percentile_ms(&mut t2_samples, 0.99);
    let speedup = if t2_p99 > 0.0 {
        full_ms / t2_p99
    } else {
        0.0
    };
    println!(
        "10k-line Go full parse:    {full_ms:7.3} ms    ({} lines, {} B)",
        big_go.lines().count(),
        big_go.len()
    );
    println!(
        "Tier 1 in-body edit P99:   {t1_p99:7.3} ms    (target <= 0.5 ms)"
    );
    println!(
        "Tier 2 header insert P99:  {t2_p99:7.3} ms    (800x15L, speedup {speedup:.1}x)"
    );

    // 4b. Tier 2 on 200x50-line Go file (~10,000 lines, realistic function body ratio)
    let mut big_go_50l = String::from("package servicehandler\n\n");
    for i in 0..200 {
        big_go_50l.push_str(&format!("func HandleBatch_{i}(x int, y int) int {{\n"));
        for j in 0..46 {
            big_go_50l.push_str(&format!("\tif x > {j} {{\n\t\tx = x + y\n\t}}\n"));
        }
        big_go_50l.push_str("\treturn x\n}\n\n");
    }
    let f50_t0 = Instant::now();
    let _ = parse_go(black_box(&big_go_50l));
    let f50_ms = f50_t0.elapsed().as_secs_f64() * 1000.0;
    let mut ws50 = Workspace::new();
    ws50.register_language(LanguageBundle {
        language_id: LanguageId(2),
        syntax: Arc::new(StaticSyntaxAdapter::<GoLanguage>::default()),
        semantic: None,
        facts: None,
        cfg_kinds: CfgSyntaxKinds::default(),
    });
    let fid50 = ws50.add_file(VfsPath::new("bench50.go"), RootKind::Workspace, LanguageId(2), &big_go_50l);
    let ins50 = big_go_50l.find("func HandleBatch_0").unwrap();
    let mut t2_50_samples = Vec::with_capacity(20);
    for step in 0..20 {
        let s0 = Instant::now();
        if step % 2 == 0 {
            ws50.edit_file(fid50, TextRange::empty(TextSize(ins50 as u32)), new_fn);
        } else {
            ws50.edit_file(fid50, TextRange::new(TextSize(ins50 as u32), TextSize((ins50 + new_fn.len()) as u32)), "");
        }
        t2_50_samples.push(s0.elapsed().as_nanos());
    }
    let t2_50_p99 = percentile_ms(&mut t2_50_samples, 0.99);
    println!(
        "Tier 2 (200x140L) P99:     {t2_50_p99:7.3} ms    (full={f50_ms:.2}ms, speedup {:.1}x, target <= 2.0ms / >= 15x)",
        if t2_50_p99 > 0.0 { f50_ms / t2_50_p99 } else { 0.0 }
    );

    // 4c. Cranelift JIT vs AOT throughput ratio on lig.lig
    let lig_src = std::fs::read_to_string("grammars/lig/lig.lig").expect("read lig.lig");
    let lig_ir = lignin_codegen::decode_codegen(&lig_src).expect("decode lig.lig");
    let lig_low = lignin_grammar_lower::lower_grammar(lig_src.as_bytes(), &lig_ir).expect("lower lig.lig");
    let jit = lignin_lir_cranelift::compile_lir_jit(&lig_low.lir, Some(&lig_low.compiled)).expect("jit compile");
    let lig_big = lig_src.repeat(10);
    let lig_iters = 10usize;
    let aot_t = Instant::now();
    for _ in 0..lig_iters {
        black_box(lignin_lang_lig::parse_lig(black_box(&lig_big)));
    }
    let aot_mb_s = (lig_big.len() * lig_iters) as f64 / (1024.0 * 1024.0) / aot_t.elapsed().as_secs_f64();
    let jit_t = Instant::now();
    for _ in 0..lig_iters {
        black_box(jit.run(black_box(&lig_big), 10_000_000));
    }
    let jit_mb_s = (lig_big.len() * lig_iters) as f64 / (1024.0 * 1024.0) / jit_t.elapsed().as_secs_f64();
    println!(
        "Cranelift JIT (lig x10):   {jit_mb_s:7.2} MB/s  (AOT={aot_mb_s:.2} MB/s, ratio={:.2}x)",
        if jit_mb_s > 0.0 { aot_mb_s / jit_mb_s } else { 0.0 }
    );

    // 5. Tier 1 sanity check for Python
    let big_py = build_python_realistic_corpus(800);
    let mut ws_py = Workspace::new();
    ws_py.register_language(LanguageBundle {
        language_id: LanguageId(1),
        syntax: Arc::new(StaticSyntaxAdapter::<PythonLanguage>::default()),
        semantic: None,
        facts: None,
        cfg_kinds: CfgSyntaxKinds::default(),
    });
    let pfid = ws_py.add_file(VfsPath::new("bench.py"), RootKind::Workspace, LanguageId(1), &big_py);
    let pmarker = "retry_limit > 5";
    let poff = big_py.find(pmarker).expect("py marker");
    let mut pt1_samples = Vec::with_capacity(20);
    for step in 0..20 {
        let rep = if step % 2 == 0 {
            "retry_limit > 4"
        } else {
            "retry_limit > 5"
        };
        let range = TextRange::new(TextSize(poff as u32), TextSize((poff + rep.len()) as u32));
        let s0 = Instant::now();
        ws_py.edit_file(pfid, range, rep);
        pt1_samples.push(s0.elapsed().as_nanos());
    }
    println!(
        "Python Tier 1 edit P99:    {:7.3} ms    (target <= 0.5 ms)",
        percentile_ms(&mut pt1_samples, 0.99)
    );

    // 6. Tier B Wasmtime engine Fuel fuse latency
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

    // 7. Static fuel-instrumented Wasm fuse latency (engine fuel OFF)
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
