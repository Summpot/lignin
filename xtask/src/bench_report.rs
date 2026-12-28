//! Benchmarks for parser throughput, memory use and incremental analysis.

use std::hint::black_box;
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use crate::{ExpectIo, read_source};
use lignin_base::{LanguageId, TextRange, TextSize};
use lignin_db::{DatalogSession, DiskCache, LanguageBundle, RootKind, VfsPath, Workspace};
use lignin_lang_go::{GoLanguage, parse_go};
use lignin_lang_python::{PythonLanguage, parse_python};
use lignin_ql::{CanonicalPredicateSet, STDLIB_MAY_LEAK_LIGQ, active_predicate_names, parse_ligq};
use lignin_sem::{CfgSyntaxKinds, StaticSemanticLanguage, TableDrivenSemanticDriver};
use lignin_std::StaticSyntaxAdapter;
use lignin_syntax::GreenArena;
use lignin_wasm::{
    FuelInstrumentConfig, SandboxConfig, WasmtimeSandbox, instrument_wasm_fuel,
    run_instrumented_without_engine_fuel,
};
use std::path::{Path, PathBuf};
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
    a.allocated_bytes()
        + a.externals
            .iter()
            .map(|child| arena_bytes(&child.arena))
            .sum::<usize>()
}

fn ast_id_bytes(tree: &lignin_syntax::LigninFileTree) -> usize {
    std::iter::once(&tree.skeleton_ast_ids)
        .chain(tree.boundaries.entries.iter().map(|e| &e.ast_ids))
        .map(|ids| {
            (ids.node_to_local.len() + ids.local_to_node.len()) * 4
                + std::mem::size_of_val(ids.as_ref())
        })
        .sum()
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
    println!("=== Lignin benchmark report ===");

    // 1. Measure Go AOT throughput and arena size relative to the source.
    let go_real = build_go_realistic_corpus(200);
    let go_real_iters = 50usize;
    let t = Instant::now();
    let mut go_real_sz = 0usize;
    let mut go_real_ids_sz = 0usize;
    for _ in 0..go_real_iters {
        let tr = parse_go(black_box(&go_real));
        if go_real_sz == 0 {
            go_real_sz = arena_bytes(&tr.live_root.arena);
            go_real_ids_sz = ast_id_bytes(&tr);
        }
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
            "Go live + erased + IDs:     {:7.2}x",
            (go_real_sz + go_real_ids_sz + tr.erased_skeleton.arena.allocated_bytes()) as f64
                / go_real.len() as f64
        );
        println!("Go REALISTIC AOT:          {go_real_mb_s:7.2} MB/s  (target >= 30 MB/s)");
        println!(
            "Go REALISTIC GreenArena:   {go_real_inf:7.2}x      (target <= 5.5x) | Arena+AstId: {go_real_inf_ids:.2}x (target <= 6.5x)"
        );
        println!(
            "  Per KiB: nodes={:.0}, slots={:.0}, tokens={:.0}, trivia={:.0}, text={} B. Total: diagnostics={}, boundaries={}",
            a.nodes.len() as f64 / kb,
            a.slots.len() as f64 / kb,
            a.tokens.len() as f64 / kb,
            a.trivia.len() as f64 / kb,
            ((a.token_text.len() + a.trivia_text.len()) as f64 / kb) as usize,
            tr.diagnostics.len(),
            tr.boundaries.entries.len(),
        );
        if let Some(d) = tr.diagnostics.first() {
            println!("  First diagnostic: {d}");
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
        if py_real_sz == 0 {
            py_real_sz = arena_bytes(&tr.live_root.arena);
            py_real_ids_sz = ast_id_bytes(&tr);
        }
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
            "Python live + erased + IDs: {:7.2}x",
            (py_real_sz + py_real_ids_sz + tr.erased_skeleton.arena.allocated_bytes()) as f64
                / py_real.len() as f64
        );
        println!("Python REALISTIC AOT:      {py_real_mb_s:7.2} MB/s  (target >= 20 MB/s)");
        println!(
            "Python REALISTIC Arena:    {py_real_inf:7.2}x      (target <= 5.5x) | Arena+AstId: {py_real_inf_ids:.2}x (target <= 6.5x)"
        );
        println!(
            "  Per KiB: nodes={:.0}, slots={:.0}, tokens={:.0}, trivia={:.0}, text={} B. Total: diagnostics={}, boundaries={}",
            a.nodes.len() as f64 / kb,
            a.slots.len() as f64 / kb,
            a.tokens.len() as f64 / kb,
            a.trivia.len() as f64 / kb,
            ((a.token_text.len() + a.trivia_text.len()) as f64 / kb) as usize,
            tr.diagnostics.len(),
            tr.boundaries.entries.len(),
        );
        if let Some(d) = tr.diagnostics.first() {
            println!("  First diagnostic: {d}");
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
    let fid = ws.add_file(
        VfsPath::new("bench.go"),
        RootKind::Workspace,
        LanguageId(2),
        &big_go,
    );

    // Tier 1: edit inside the first function body (alternating same-length replacements after initial shrink)
    let marker = "retryCount > maxRetryLimit";
    let off = big_go.find(marker).expect("marker present");
    let mut cur_len = marker.len();
    let mut t1_samples = Vec::with_capacity(40);
    for step in 0..46 {
        let rep = if step % 2 == 0 {
            "retryCount > 4"
        } else {
            "retryCount > 5"
        };
        let range = TextRange::new(TextSize(off as u32), TextSize((off + cur_len) as u32));
        cur_len = rep.len();
        let s0 = Instant::now();
        ws.edit_file(fid, range, rep);
        if step >= 6 {
            t1_samples.push(s0.elapsed().as_nanos());
        }
    }
    let t1_p99 = percentile_ms(&mut t1_samples, 0.99);

    // Tier 2: insert a new function near the top of the file
    let insert_pos = big_go.find("// ProcessRequest_0").expect("header marker");
    let new_fn = "func AddedHeaderFn(a int) int {\n\treturn a + 1\n}\n\n";
    let mut t2_samples = Vec::with_capacity(20);
    for step in 0..20 {
        let s0 = Instant::now();
        if step % 2 == 0 {
            ws.edit_file(fid, TextRange::empty(TextSize(insert_pos as u32)), new_fn);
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
    let speedup = if t2_p99 > 0.0 { full_ms / t2_p99 } else { 0.0 };
    println!(
        "10k-line Go full parse:    {full_ms:7.3} ms    ({} lines, {} B)",
        big_go.lines().count(),
        big_go.len()
    );
    println!("Tier 1 in-body edit P99:   {t1_p99:7.3} ms    (target <= 0.5 ms)");
    println!("Tier 2 header insert P99:  {t2_p99:7.3} ms    (800x15L, speedup {speedup:.1}x)");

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
    let fid50 = ws50.add_file(
        VfsPath::new("bench50.go"),
        RootKind::Workspace,
        LanguageId(2),
        &big_go_50l,
    );
    let ins50 = big_go_50l.find("func HandleBatch_0").unwrap();
    let mut t2_50_samples = Vec::with_capacity(20);
    for step in 0..20 {
        let s0 = Instant::now();
        if step % 2 == 0 {
            ws50.edit_file(fid50, TextRange::empty(TextSize(ins50 as u32)), new_fn);
        } else {
            ws50.edit_file(
                fid50,
                TextRange::new(
                    TextSize(ins50 as u32),
                    TextSize((ins50 + new_fn.len()) as u32),
                ),
                "",
            );
        }
        t2_50_samples.push(s0.elapsed().as_nanos());
    }
    let t2_50_p99 = percentile_ms(&mut t2_50_samples, 0.99);
    println!(
        "Tier 2 (200x140L) P99:     {t2_50_p99:7.3} ms    (full={f50_ms:.2}ms, speedup {:.1}x, target <= 2.0ms / >= 15x)",
        if t2_50_p99 > 0.0 {
            f50_ms / t2_50_p99
        } else {
            0.0
        }
    );

    // 4c. Cranelift JIT vs AOT throughput ratio on lig.lig, Go, and Python
    let lig_src = read_source("grammars/lig/lig.lig");
    let lig_ir = lignin_codegen::decode_codegen(&lig_src).expect("decode lig.lig");
    let lig_low =
        lignin_grammar_lower::lower_grammar(lig_src.as_bytes(), &lig_ir).expect("lower lig.lig");
    let jit_lig = lignin_lir_cranelift::compile_lir_jit(&lig_low.lir, Some(&lig_low.compiled))
        .expect("jit compile lig");
    let lig_big = lig_src.repeat(10);
    let lig_iters = 20usize;
    let aot_t = Instant::now();
    for _ in 0..lig_iters {
        black_box(lignin_lang_lig::parse_lig(black_box(&lig_big)));
    }
    let aot_mb_s =
        (lig_big.len() * lig_iters) as f64 / (1024.0 * 1024.0) / aot_t.elapsed().as_secs_f64();
    let jit_t = Instant::now();
    for _ in 0..lig_iters {
        black_box(jit_lig.run(black_box(&lig_big), 10_000_000));
    }
    let jit_mb_s =
        (lig_big.len() * lig_iters) as f64 / (1024.0 * 1024.0) / jit_t.elapsed().as_secs_f64();
    println!(
        "Cranelift JIT (lig x10):   {jit_mb_s:7.2} MB/s  (AOT={aot_mb_s:.2} MB/s, ratio={:.2}x, target >= 20 MB/s / <= 1.5x)",
        if jit_mb_s > 0.0 {
            aot_mb_s / jit_mb_s
        } else {
            0.0
        }
    );

    let go_gsrc = read_source("grammars/go/go.lig");
    let go_ir = lignin_codegen::decode_codegen(&go_gsrc).expect("decode go.lig");
    let go_low =
        lignin_grammar_lower::lower_grammar(go_gsrc.as_bytes(), &go_ir).expect("lower go.lig");
    let jit_go = lignin_lir_cranelift::compile_lir_jit(&go_low.lir, Some(&go_low.compiled))
        .expect("jit compile go");
    let aot_go_ref = parse_go(&go_real);
    let jit_go_check = jit_go.run(&go_real, 50_000_000);
    assert!(
        jit_go_check.trap.is_none()
            && jit_go_check.tree.diagnostics.is_empty()
            && jit_go_check.tree.live_root.arena.structural_digest
                == aot_go_ref.live_root.arena.structural_digest,
        "Cranelift JIT Go must match AOT structural digest with 0 diags (trap={:?}, diags={})",
        jit_go_check.trap,
        jit_go_check.tree.diagnostics.len(),
    );
    let jit_go_iters = 20usize;
    let t_jgo = Instant::now();
    for _ in 0..jit_go_iters {
        black_box(jit_go.run(black_box(&go_real), 50_000_000));
    }
    let jit_go_mb_s =
        (go_real.len() * jit_go_iters) as f64 / (1024.0 * 1024.0) / t_jgo.elapsed().as_secs_f64();
    println!(
        "Cranelift JIT (Go real):   {jit_go_mb_s:7.2} MB/s  (AOT={go_real_mb_s:.2} MB/s, ratio={:.2}x, target >= 20 MB/s / <= 1.5x)",
        if jit_go_mb_s > 0.0 {
            go_real_mb_s / jit_go_mb_s
        } else {
            0.0
        }
    );

    let py_gsrc = read_source("grammars/python/python.lig");
    let py_ir = lignin_codegen::decode_codegen(&py_gsrc).expect("decode python.lig");
    let py_low =
        lignin_grammar_lower::lower_grammar(py_gsrc.as_bytes(), &py_ir).expect("lower python.lig");
    let jit_py = lignin_lir_cranelift::compile_lir_jit(&py_low.lir, Some(&py_low.compiled))
        .expect("jit compile py");
    let aot_py_ref = parse_python(&py_real);
    let jit_py_check = jit_py.run(&py_real, 50_000_000);
    assert!(
        jit_py_check.trap.is_none()
            && jit_py_check.tree.diagnostics.is_empty()
            && jit_py_check.tree.live_root.arena.structural_digest
                == aot_py_ref.live_root.arena.structural_digest,
        "Cranelift JIT Python must match AOT structural digest with 0 diags (trap={:?}, diags={})",
        jit_py_check.trap,
        jit_py_check.tree.diagnostics.len(),
    );
    let jit_py_iters = 20usize;
    let t_jpy = Instant::now();
    for _ in 0..jit_py_iters {
        black_box(jit_py.run(black_box(&py_real), 50_000_000));
    }
    let jit_py_mb_s =
        (py_real.len() * jit_py_iters) as f64 / (1024.0 * 1024.0) / t_jpy.elapsed().as_secs_f64();
    println!(
        "Cranelift JIT (Py real):   {jit_py_mb_s:7.2} MB/s  (AOT={py_real_mb_s:.2} MB/s, ratio={:.2}x, target >= 20 MB/s / <= 1.5x)",
        if jit_py_mb_s > 0.0 {
            py_real_mb_s / jit_py_mb_s
        } else {
            0.0
        }
    );

    // 4d. V8 SIMD primitive throughput and full wasm32 builtin parser throughput.
    {
        let tmp_wasm = std::env::temp_dir().join("lignin_bench_lig.wasm");
        lignin_codegen::compile_codegen_wasm_to_file(
            std::path::Path::new("grammars/lig/lig.lig"),
            &tmp_wasm,
        )
        .expect("compile lig.wasm");
        let node_script = format!(
            r#"
const fs = require('fs');
const bytes = fs.readFileSync({wasm_path:?});
const mod = new WebAssembly.Module(bytes);
const noop = () => {{}};
const zero = () => 0;
const imports = {{
  lignin_host: {{
    loop_head: () => -1n, trap: noop, peek_kind: zero, peek_text_eq: zero,
    bump: noop, emit_missing: noop, emit_empty: noop,
    start_node: zero, finish_node: noop, precede: zero,
    checkpoint: zero, rollback: noop, reshape_events: noop,
    src_byte: zero, src_slice_eq: zero, table_load: zero, scan_simd: zero,
    lex_mode_get: zero, lex_mode_set: noop, ctx_mask_get: zero, ctx_mask_set: noop,
    event_mark: zero, scan_cache_lookup: zero,
    layout_enter: zero, layout_check: zero, layout_exit: noop,
    peek_flag: zero, emit_virtual: noop, recovery_op: noop, recovery_contains: zero,
    try_reuse_boundary: zero, boundary_hook: noop, emit_diag: noop,
  }}
}};
const inst = new WebAssembly.Instance(mod, imports);
const mem = inst.exports.memory;
const basePages = mem.grow(20);
const base = basePages * 65536;
const fn_ws = inst.exports.simd_scan_ascii_ws;
const fn_id = inst.exports.simd_scan_ascii_ident;
const buf = new Uint8Array(mem.buffer, base, 1024 * 1024);
const N = 1024 * 1024;
for (let i = 0; i < N; i++) buf[i] = (i % 16 === 15) ? 32 : 97 + (i % 26);
for (let r = 0; r < 5; r++) {{
  let p = 0;
  while (p < N) {{ p = fn_id(base, N, p); p = fn_ws(base, N, p); if (p < N) p++; }}
}}
const t0 = performance.now();
const ITERS = 40;
let acc = 0;
for (let r = 0; r < ITERS; r++) {{
  let p = 0;
  while (p < N) {{ p = fn_id(base, N, p); p = fn_ws(base, N, p); if (p < N) p++; }}
  acc += p;
}}
const dt = (performance.now() - t0) / 1000.0;
const mb_s = (N * ITERS / (1024 * 1024)) / dt;
console.log(mb_s.toFixed(2) + " " + acc);
"#,
            wasm_path = tmp_wasm.to_string_lossy()
        );
        match Command::new("node").args(["-e", &node_script]).output() {
            Ok(out) if out.status.success() => {
                let txt = String::from_utf8_lossy(&out.stdout);
                let mb_s: f64 = txt
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0.0);
                println!("Node V8 Wasm SIMD128 scan: {mb_s:7.2} MB/s  (scanner only)");
            }
            Ok(out) => {
                eprintln!(
                    "Node V8 Wasm bench failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    lignin_base::diag::io_error("could not run Node.js", e)
                );
            }
        }
        let _ = std::fs::remove_file(&tmp_wasm);
    }

    if let Some(module) = std::env::var_os("LIGNIN_WASM_BINDGEN_MODULE") {
        use std::{io::Write, process::Stdio};
        let script = r#"
const api=require(require('node:path').resolve(process.argv[1]));
const language=process.argv[2];
const source=require("node:fs").readFileSync(0,"utf8");
const host = new api.LanguageHost();
host.load_language_pack(language,require("node:fs").readFileSync(process.argv[3]));
const builtin=()=>api.parse_summary(language,source);
const dynamic=()=>host.parse(language,source);
require("node:assert/strict").deepEqual(dynamic(),builtin());
for(const [kind,parse] of [["builtin",builtin],["language pack",dynamic]]) {
    for(let i=0;i<8;i++) parse();
    const start=performance.now(),iters=40;
    for(let i=0;i<iters;i++) {
        const [len,bodies,errors]=parse();
        if(len!==Buffer.byteLength(source) || bodies!==200 || errors!==0) throw new Error([len,bodies,errors]);
    }
    const mbps=Buffer.byteLength(source)*iters/1048576/((performance.now()-start)/1000);
    console.log("Node V8 wasm32 "+language+" full "+kind+" parse: "+mbps.toFixed(2)+" MB/s");
}
"#;
        for (language, source, ir) in [("go", &go_real, &go_low), ("python", &py_real, &py_low)] {
            let path =
                std::env::temp_dir().join(format!("lignin-{}-{language}.wasm", std::process::id()));
            let pack = lignin_lir_wasm::emit_wasm_module(&ir.lir, Some(&ir.compiled))
                .expect("compile language pack");
            std::fs::write(&path, pack).expect_io(path.display());
            let mut child = Command::new("node")
                .args(["-e", script])
                .arg(&module)
                .arg(language)
                .arg(&path)
                .stdin(Stdio::piped())
                .spawn()
                .expect_io("could not start the Node.js parser");
            child
                .stdin
                .take()
                .unwrap()
                .write_all(source.as_bytes())
                .expect_io("could not send source to Node.js");
            let status = child.wait().expect_io("could not wait for Node.js");
            std::fs::remove_file(&path).expect_io(path.display());
            assert!(status.success(), "Node full parse failed");
        }
    }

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
    let pfid = ws_py.add_file(
        VfsPath::new("bench.py"),
        RootKind::Workspace,
        LanguageId(1),
        &big_py,
    );
    let pmarker = "retry_limit > 5";
    let poff = big_py.find(pmarker).expect("py marker");
    let mut pt1_samples = Vec::with_capacity(20);
    for step in 0..26 {
        let rep = if step % 2 == 0 {
            "retry_limit > 4"
        } else {
            "retry_limit > 5"
        };
        let range = TextRange::new(TextSize(poff as u32), TextSize((poff + rep.len()) as u32));
        let s0 = Instant::now();
        ws_py.edit_file(pfid, range, rep);
        if step >= 6 {
            pt1_samples.push(s0.elapsed().as_nanos());
        }
    }
    println!(
        "Python Tier 1 edit P99:    {:7.3} ms    (target <= 0.5 ms)",
        percentile_ms(&mut pt1_samples, 0.99)
    );

    // 6. Tier B Wasmtime engine Fuel fuse latency
    let component = include_bytes!("../../crates/lignin-wasm/tests/fixtures/member-loop.wat");
    let inf_wasm = build_inf_wasm();
    let sandbox = WasmtimeSandbox::new(SandboxConfig {
        fuel_budget: 20_000,
        max_memory_bytes: 1024 * 1024,
    })
    .unwrap();
    let hook = sandbox.load_member_hook("inf", component, None).unwrap();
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

    // 8. Live mid-flight cooperative epoch cancel latency (target <= 2.0 ms)
    {
        let csb = WasmtimeSandbox::new(SandboxConfig {
            fuel_budget: 1_000_000_000,
            max_memory_bytes: 1024 * 1024,
        })
        .unwrap();
        let ch = csb.cancel_handle();
        let h_live = Arc::new(
            csb.load_member_hook("cancel", component, Some(ch.flag()))
                .unwrap(),
        );
        let ch2 = ch.clone();
        let t_cancel = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let t_cancel_w = Arc::clone(&t_cancel);
        let jh = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(5));
            *t_cancel_w.lock().unwrap() = Some(Instant::now());
            ch2.cancel();
        });
        let _ = lignin_sem::MemberResolutionHook::resolve_member(
            &*h_live,
            &view,
            &lignin_sem::TypeTerm::Dynamic,
            &[],
            "Foo",
        );
        let cancel_ms = t_cancel
            .lock()
            .unwrap()
            .map(|t| t.elapsed().as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        jh.join().unwrap();
        println!("Cooperative epoch cancel:  {cancel_ms:7.3} ms    (target <= 2.0 ms)");
    }

    // 9. Salsa + Datalog incremental single-function local edit P99 (target <= 15 ms)
    {
        let mut ws_inc = Workspace::new();
        ws_inc.register_language(LanguageBundle {
            language_id: LanguageId(2),
            syntax: Arc::new(StaticSyntaxAdapter::<GoLanguage>::default()),
            semantic: Some(Arc::new(
                TableDrivenSemanticDriver::new(
                    *GoLanguage::sem_fact_tables(),
                    GoLanguage::scope_config().clone(),
                )
                .with_static_token_text(lignin_lang_go::ast::static_token_text),
            )),
            facts: Some(Arc::new(lignin_lang_go::fact_projector())),
            cfg_kinds: CfgSyntaxKinds::from_sem_tables(GoLanguage::sem_fact_tables()),
        });
        let mut fids = Vec::new();
        for i in 0..40 {
            let src = build_go_realistic_corpus(10);
            fids.push(ws_inc.add_file(
                VfsPath::new(format!("pkg/f{i}.go")),
                RootKind::Workspace,
                LanguageId(2),
                &src,
            ));
        }
        let prog = parse_ligq(STDLIB_MAY_LEAK_LIGQ).unwrap();
        let pred_names = active_predicate_names(&prog);
        let active = CanonicalPredicateSet(pred_names.keys().copied().collect());
        let mut sess = DatalogSession::run_program(&ws_inc.snapshot(), &prog).unwrap();
        let sample_src = build_go_realistic_corpus(10);
        let m_off = sample_src.find("retryCount > maxRetryLimit").unwrap();
        let mut cur_len = "retryCount > maxRetryLimit".len();
        let mut inc_samples = Vec::with_capacity(20);
        for step in 0..20 {
            let rep = if step % 2 == 0 {
                "retryCount > 4"
            } else {
                "retryCount > 5"
            };
            let s0 = Instant::now();
            ws_inc.edit_file(
                fids[0],
                TextRange::new(TextSize(m_off as u32), TextSize((m_off + cur_len) as u32)),
                rep,
            );
            cur_len = rep.len();
            sess.sync_from_snapshot(&ws_inc.snapshot(), &pred_names, &active)
                .unwrap();
            inc_samples.push(s0.elapsed().as_nanos());
        }
        println!(
            "Salsa+Datalog inc edit P99:{:7.3} ms    (target <= 15.0 ms)",
            percentile_ms(&mut inc_samples, 0.99)
        );
    }

    bench_workspace();
}

struct CorpusDir(PathBuf);
impl Drop for CorpusDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn bench_workspace() {
    use crate::verify_corpus::{discover_valid_go_files, discover_valid_python_files};
    use std::io::Write;
    let root = crate::repo_root();
    let dir = std::env::temp_dir().join(format!("lignin-corpus-{}", std::process::id()));
    std::fs::create_dir(&dir).expect_io(dir.display());
    let corpus = CorpusDir(dir);
    let mut loc = 0usize;
    let mut bytes = 0;
    let mut hash = blake3::Hasher::new();
    let mut files = Vec::new();
    for (ext, mut paths) in [
        ("go", discover_valid_go_files(&root)),
        ("py", discover_valid_python_files(&root)),
    ] {
        paths.sort();
        let start = loc;
        for path in paths {
            let src = read_source(path);
            let copy = corpus.0.join(format!("{:05}.{ext}", files.len()));
            std::fs::write(&copy, &src).expect_io(copy.display());
            hash.update(ext.as_bytes());
            hash.update(blake3::hash(src.as_bytes()).as_bytes());
            files.push(copy);
            bytes += src.len();
            loc += src.lines().count();
            if loc - start >= 500_000 {
                break;
            }
        }
        assert!(
            loc - start >= 500_000,
            "insufficient validated {ext} standard library corpus"
        );
    }
    println!(
        "Workspace corpus: {loc} LOC, {:.2} MiB in {} files, blake3 {}",
        bytes as f64 / 1048576.0,
        files.len(),
        hash.finalize()
    );
    let scan = |label: &str, expected: usize| {
        let now = Instant::now();
        let out = Command::new(std::env::current_exe().expect_io("could not locate xtask"))
            .arg("bench-scan")
            .arg(&corpus.0)
            .output()
            .expect_io("could not run the benchmark scan");
        let seconds = now.elapsed().as_secs_f64();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result = String::from_utf8(out.stdout).unwrap();
        let (parsed, hits) = result
            .trim()
            .split_once(' ')
            .expect("benchmark child result");
        println!(
            "1M LOC {label} syntax queries: {seconds:.3} s, parsed={parsed}/{}, hits={hits}",
            files.len()
        );
        assert_eq!(parsed.parse::<usize>().unwrap(), expected);
        hits.to_owned()
    };
    let cold = scan("cold", files.len());
    let changed = files.len().div_ceil(100);
    for (i, path) in files.iter().step_by(100).enumerate() {
        let comment = if path.extension().unwrap() == "py" {
            "#"
        } else {
            "//"
        };
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect_io(path.display());
        writeln!(file, "\n{comment} benchmark edit {i}").expect_io(path.display());
    }
    let warm = scan("warm (1% edited)", changed);
    assert_eq!(cold, warm, "comment edits changed the query result");
}

pub fn bench_scan(dir: &Path) {
    let mut ws = Workspace::new();
    let mut paths = Vec::new();
    for file in std::fs::read_dir(dir).expect_io(dir.display()) {
        let path = file.expect_io(dir.display()).path();
        let lang = match path.extension().and_then(|e| e.to_str()) {
            Some("go") => LanguageId(2),
            Some("py") => LanguageId(1),
            _ => continue,
        };
        paths.push((path, lang));
    }
    paths.sort();
    ws.register_language(LanguageBundle {
        language_id: LanguageId(2),
        syntax: Arc::new(StaticSyntaxAdapter::<GoLanguage>::default()),
        semantic: Some(Arc::new(
            TableDrivenSemanticDriver::new(
                *GoLanguage::sem_fact_tables(),
                GoLanguage::scope_config().clone(),
            )
            .with_static_token_text(lignin_lang_go::ast::static_token_text),
        )),
        facts: Some(Arc::new(lignin_lang_go::fact_projector())),
        cfg_kinds: CfgSyntaxKinds::from_sem_tables(GoLanguage::sem_fact_tables()),
    });
    ws.register_language(LanguageBundle {
        language_id: LanguageId(1),
        syntax: Arc::new(StaticSyntaxAdapter::<PythonLanguage>::default()),
        semantic: Some(Arc::new(
            TableDrivenSemanticDriver::new(
                *PythonLanguage::sem_fact_tables(),
                PythonLanguage::scope_config().clone(),
            )
            .with_static_token_text(lignin_lang_python::ast::static_token_text),
        )),
        facts: Some(Arc::new(lignin_lang_python::fact_projector())),
        cfg_kinds: CfgSyntaxKinds::from_sem_tables(PythonLanguage::sem_fact_tables()),
    });
    let cache = dir.join("cache.redb");
    ws.attach_disk_cache(DiskCache::open_shared(&cache).expect_io(cache.display()));
    ws.add_disk_files(&paths, RootKind::Workspace)
        .expect_io(dir.display());
    let prog = parse_ligq(
        r#"
(query (match ?n (CallExpr)) (emit-diagnostic :kind "call" :node ?n))
(query (match ?n (FunctionDecl)) (emit-diagnostic :kind "function" :node ?n))
"#,
    )
    .unwrap();
    let session = DatalogSession::run_program(&ws.snapshot(), &prog).unwrap();
    let rows = prog
        .queries
        .iter()
        .map(|q| session.engine.relation(&q.rule.head.predicate).len())
        .collect::<Vec<_>>();
    assert!(rows.iter().all(|n| *n > 0));
    println!("{} {:?}", ws.parse_count(), rows);
}
