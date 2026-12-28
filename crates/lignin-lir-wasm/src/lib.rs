//! WebAssembly backend for parser LIR.
//!
//! `wasm-encoder` emits all 27 instructions with inline SIMD128 scans and `br_table` dispatch. A
//! compiled grammar supplies read-only `LGSM` v2 semantic tables.

use std::collections::BTreeMap;

use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledGrammarIr, CompiledScopeAction, CompiledTypingAction,
    LexModeAction, LirExpr, LirModule, LirStmt, LirType, LirVerifyError, PeekQuery, RecoveryAction,
    SimdScanOp, assert_lir_well_formed,
};
use lignin_std::{
    OwnedScopeAction, OwnedScopeRule, OwnedSemFactTables, OwnedTraitImpl, OwnedTraitMethod,
    OwnedTypingAction, OwnedTypingRule,
};
use thiserror::Error;
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, DataSection, EntityType, ExportKind, ExportSection,
    Function, FunctionSection, GlobalSection, GlobalType, ImportSection, Instruction, MemArg,
    MemorySection, MemoryType, Module, TypeSection, ValType,
};

#[derive(Debug, Error)]
pub enum WasmEmitError {
    #[error("LIR verification failed: {}", lignin_base::diag::format_errors(.0))]
    Verify(Vec<LirVerifyError>),
    #[error("missing root function `{0}`")]
    MissingRoot(String),
    #[error("invalid host tables {0}")]
    HostTables(String),
}

// The first two globals point at LGSM. Token kinds are u16 so -1 is always invalid.
const LOOKAHEAD_KIND: u32 = 2;
const CALL_DEPTH: u32 = 3;

fn leave_rule(func: &mut Function) {
    func.instruction(&Instruction::GlobalGet(CALL_DEPTH));
    func.instruction(&Instruction::I32Const(1));
    func.instruction(&Instruction::I32Sub);
    func.instruction(&Instruction::GlobalSet(CALL_DEPTH));
}

fn invalidate_kind(func: &mut Function) {
    func.instruction(&Instruction::I32Const(-1));
    func.instruction(&Instruction::GlobalSet(LOOKAHEAD_KIND));
}

fn val_ty(t: LirType) -> ValType {
    match t {
        LirType::U32 => ValType::I32,
        LirType::U64 => ValType::I64,
    }
}

fn max_loop_depth(stmts: &[LirStmt]) -> usize {
    let mut best = 0usize;
    for s in stmts {
        let d = match s {
            LirStmt::Loop { body, .. } => 1 + max_loop_depth(body),
            LirStmt::Block { body, .. } => max_loop_depth(body),
            LirStmt::If {
                then_body,
                else_body,
                ..
            } => max_loop_depth(then_body).max(max_loop_depth(else_body)),
            LirStmt::Switch { arms, default, .. } => arms
                .iter()
                .map(|(_, b)| max_loop_depth(b))
                .max()
                .unwrap_or(0)
                .max(max_loop_depth(default)),
            _ => 0,
        };
        best = best.max(d);
    }
    best
}

/// Emits Wasm with SIMD128 scans. Pass `compiled` to embed the full `LGSM` v2 tables.
pub fn emit_wasm_module(
    lir: &LirModule,
    compiled: Option<&CompiledGrammarIr>,
) -> Result<Vec<u8>, WasmEmitError> {
    assert_lir_well_formed(lir).map_err(WasmEmitError::Verify)?;
    if !lir.functions.iter().any(|f| f.name == lir.root_func) {
        return Err(WasmEmitError::MissingRoot(lir.root_func.clone()));
    }

    let mut module = Module::new();
    let mut types = TypeSection::new();
    let mut imports = ImportSection::new();
    let mut functions = FunctionSection::new();
    let mut memories = MemorySection::new();
    let mut globals = GlobalSection::new();
    let mut exports = ExportSection::new();
    let mut codes = CodeSection::new();
    let mut data = DataSection::new();

    // 1. Declare host import functions under module "lignin_host"
    let host_defs: &[(&str, &[ValType], &[ValType])] = &[
        ("loop_head", &[ValType::I64], &[ValType::I64]),
        ("trap", &[ValType::I32], &[]),
        ("peek_kind", &[ValType::I32], &[ValType::I32]),
        (
            "peek_text_eq",
            &[ValType::I32, ValType::I32],
            &[ValType::I32],
        ),
        ("bump", &[ValType::I32, ValType::I32], &[]),
        ("emit_missing", &[], &[]),
        ("emit_empty", &[], &[]),
        (
            "start_node",
            &[ValType::I32, ValType::I32, ValType::I32],
            &[ValType::I32],
        ),
        ("finish_node", &[], &[]),
        ("precede", &[ValType::I32, ValType::I32], &[ValType::I32]),
        ("checkpoint", &[], &[ValType::I32]),
        ("rollback", &[ValType::I32], &[]),
        ("reshape_events", &[ValType::I32, ValType::I32], &[]),
        ("src_byte", &[ValType::I32], &[ValType::I32]),
        (
            "src_slice_eq",
            &[ValType::I32, ValType::I32],
            &[ValType::I32],
        ),
        ("table_load", &[ValType::I32, ValType::I32], &[ValType::I32]),
        (
            "scan_simd",
            &[
                ValType::I32,
                ValType::I32,
                ValType::I32,
                ValType::I32,
                ValType::I32,
            ],
            &[ValType::I32],
        ),
        ("lex_mode_get", &[], &[ValType::I32]),
        ("lex_mode_set", &[ValType::I32], &[]),
        ("ctx_mask_get", &[], &[ValType::I32]),
        ("ctx_mask_set", &[ValType::I32], &[]),
        ("event_mark", &[], &[ValType::I32]),
        ("scan_cache_lookup", &[], &[ValType::I32]),
        (
            "layout_enter",
            &[ValType::I32, ValType::I32, ValType::I32],
            &[ValType::I32],
        ),
        (
            "layout_check",
            &[ValType::I32, ValType::I32, ValType::I32],
            &[ValType::I32],
        ),
        ("layout_exit", &[ValType::I32], &[]),
        ("peek_flag", &[ValType::I32, ValType::I32], &[ValType::I32]),
        (
            "emit_virtual",
            &[ValType::I32, ValType::I32, ValType::I32],
            &[],
        ),
        (
            "recovery_op",
            &[ValType::I32, ValType::I32, ValType::I32],
            &[],
        ),
        ("recovery_contains", &[ValType::I32], &[ValType::I32]),
        ("try_reuse_boundary", &[ValType::I32], &[ValType::I32]),
        ("boundary_hook", &[ValType::I32, ValType::I32], &[]),
        ("emit_diag", &[ValType::I32, ValType::I32], &[]),
    ];

    let mut host_idx: BTreeMap<&'static str, u32> = BTreeMap::new();
    let mut next_type_idx = 0u32;
    let mut next_func_idx = 0u32;
    for &(name, params, results) in host_defs {
        types
            .ty()
            .function(params.iter().copied(), results.iter().copied());
        imports.import("lignin_host", name, EntityType::Function(next_type_idx));
        host_idx.insert(name, next_func_idx);
        next_type_idx += 1;
        next_func_idx += 1;
    }

    // 2. Declare LIR functions & collect return/param signatures
    let mut lir_func_idx: BTreeMap<String, u32> = BTreeMap::new();
    let mut lir_func_rets: BTreeMap<String, Option<LirType>> = BTreeMap::new();
    let mut lir_func_params: BTreeMap<String, Vec<LirType>> = BTreeMap::new();
    for f in &lir.functions {
        let params: Vec<ValType> = f.params.iter().copied().map(val_ty).collect();
        let results: Vec<ValType> = f.ret.into_iter().map(val_ty).collect();
        types.ty().function(params, results);
        functions.function(next_type_idx);
        lir_func_idx.insert(f.name.clone(), next_func_idx);
        lir_func_rets.insert(f.name.clone(), f.ret);
        lir_func_params.insert(f.name.clone(), f.params.clone());
        exports.export(&f.name, ExportKind::Func, next_func_idx);
        next_type_idx += 1;
        next_func_idx += 1;
    }
    let root_fidx = lir_func_idx[&lir.root_func];
    // The exported entry resets instance-local state even after a previous Wasm trap.
    let entry_ty = next_type_idx;
    types.ty().function(
        lir_func_params[&lir.root_func].iter().copied().map(val_ty),
        lir_func_rets[&lir.root_func].into_iter().map(val_ty),
    );
    functions.function(entry_ty);
    exports.export("parse_root", ExportKind::Func, next_func_idx);
    next_type_idx += 1;
    next_func_idx += 1;

    types.ty().function([], []);
    functions.function(next_type_idx);
    let reset_fidx = next_func_idx;
    exports.export("reset_parser", ExportKind::Func, reset_fidx);
    next_type_idx += 1;
    next_func_idx += 1;

    // 3. Declare inlined Wasm SIMD128 (`v128`) scanner helper functions (exported for V8/Wasm32 direct use)
    let simd_ws_fidx = next_func_idx;
    types
        .ty()
        .function([ValType::I32, ValType::I32, ValType::I32], [ValType::I32]);
    functions.function(next_type_idx);
    exports.export("simd_scan_ascii_ws", ExportKind::Func, simd_ws_fidx);
    let simd_3arg_ty = next_type_idx;
    next_type_idx += 1;
    next_func_idx += 1;

    let simd_ident_fidx = next_func_idx;
    functions.function(simd_3arg_ty);
    exports.export("simd_scan_ascii_ident", ExportKind::Func, simd_ident_fidx);
    next_func_idx += 1;

    let simd_digits_fidx = next_func_idx;
    functions.function(simd_3arg_ty);
    exports.export("simd_scan_ascii_digits", ExportKind::Func, simd_digits_fidx);
    next_func_idx += 1;

    let simd_until_fidx = next_func_idx;
    types.ty().function(
        [ValType::I32, ValType::I32, ValType::I32, ValType::I32],
        [ValType::I32],
    );
    functions.function(next_type_idx);
    exports.export("simd_scan_until_byte", ExportKind::Func, simd_until_fidx);
    next_type_idx += 1;
    let _ = next_type_idx;
    let _ = next_func_idx;

    // 4. Memory + full LGSM v2 read-only sem_fact_tables data segment at offset 1024
    let sem_bytes = encode_sem_fact_tables(lir, compiled);
    let needed_bytes = 1024 + sem_bytes.len();
    let pages = ((needed_bytes + 65535) / 65536).max(2) as u64;
    memories.memory(MemoryType {
        minimum: pages,
        maximum: Some(pages.max(256)),
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    exports.export("memory", ExportKind::Memory, 0);

    globals.global(
        GlobalType {
            val_type: ValType::I32,
            mutable: false,
            shared: false,
        },
        &ConstExpr::i32_const(1024),
    );
    globals.global(
        GlobalType {
            val_type: ValType::I32,
            mutable: false,
            shared: false,
        },
        &ConstExpr::i32_const(sem_bytes.len() as i32),
    );
    exports.export("sem_fact_tables_ptr", ExportKind::Global, 0);
    exports.export("sem_fact_tables_len", ExportKind::Global, 1);

    globals.global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(-1),
    );
    globals.global(
        GlobalType {
            val_type: ValType::I32,
            mutable: true,
            shared: false,
        },
        &ConstExpr::i32_const(0),
    );
    data.active(0, &ConstExpr::i32_const(1024), sem_bytes);

    // 5. Emit LIR function bodies (with dedicated per-loop-depth progress locals)
    for f in &lir.functions {
        let loop_slots = max_loop_depth(&f.body).max(1);
        let mut locals: Vec<(u32, ValType)> = f.locals.iter().map(|&t| (1, val_ty(t))).collect();
        let base_extra = (f.params.len() + f.locals.len()) as u32;
        // A 48-bit (cursor, previous token) pair per lexical loop depth.
        locals.push((loop_slots as u32, ValType::I64));
        let scratch_i64_a = base_extra + loop_slots as u32;
        let scratch_i64_b = scratch_i64_a + 1;
        locals.push((2, ValType::I64));
        let scratch_i32_a = scratch_i64_b + 1;
        let scratch_i32_b = scratch_i32_a + 1;
        locals.push((2, ValType::I32));

        let mut func = Function::new(locals);

        let mut var_tys: Vec<LirType> = Vec::with_capacity(f.params.len() + f.locals.len());
        var_tys.extend_from_slice(&f.params);
        var_tys.extend_from_slice(&f.locals);

        func.instruction(&Instruction::GlobalGet(CALL_DEPTH));
        func.instruction(&Instruction::I32Const(
            lignin_syntax::MAX_PARSE_DEPTH as i32,
        ));
        func.instruction(&Instruction::I32GeU);
        func.instruction(&Instruction::If(BlockType::Empty));
        func.instruction(&Instruction::I32Const(1));
        func.instruction(&Instruction::Call(host_idx["trap"]));
        emit_default_ret_wasm(&mut func, f.ret);
        func.instruction(&Instruction::End);
        func.instruction(&Instruction::GlobalGet(CALL_DEPTH));
        func.instruction(&Instruction::I32Const(1));
        func.instruction(&Instruction::I32Add);
        func.instruction(&Instruction::GlobalSet(CALL_DEPTH));

        let mut em = WasmEmitter {
            func: &mut func,
            host: &host_idx,
            lir_funcs: &lir_func_idx,
            lir_func_rets: &lir_func_rets,
            lir_func_params: &lir_func_params,
            var_tys: &var_tys,
            ret_ty: f.ret,
            loop_base_local: base_extra,
            loop_depth: 0,
            scratch_i32_a,
            scratch_i32_b,
            scratch_i64_a,
            scratch_i64_b,
            block_depth: 0,
            labels: Vec::new(),
        };
        em.emit_stmt_slice(&f.body);
        leave_rule(em.func);
        emit_default_ret_wasm(em.func, f.ret);
        em.func.instruction(&Instruction::End);

        codes.function(&func);
    }

    let mut entry = Function::new([]);
    entry.instruction(&Instruction::Call(reset_fidx));
    for i in 0..lir_func_params[&lir.root_func].len() {
        entry.instruction(&Instruction::LocalGet(i as u32));
    }
    entry.instruction(&Instruction::Call(root_fidx));
    entry.instruction(&Instruction::End);
    codes.function(&entry);
    let mut reset = Function::new([]);
    invalidate_kind(&mut reset);
    reset.instruction(&Instruction::I32Const(0));
    reset.instruction(&Instruction::GlobalSet(CALL_DEPTH));
    reset.instruction(&Instruction::End);
    codes.function(&reset);

    // 6. Emit inlined Wasm SIMD128 (`v128`) scanner function bodies
    codes.function(&build_simd128_scan_ws_fn());
    codes.function(&build_simd128_scan_ident_fn());
    codes.function(&build_simd128_scan_digits_fn());
    codes.function(&build_simd128_scan_until_byte_fn());

    module.section(&types);
    module.section(&imports);
    module.section(&functions);
    module.section(&memories);
    module.section(&globals);
    module.section(&exports);
    module.section(&codes);
    module.section(&data);
    let tables = lignin_grammar_ir::runtime::ParserTables::from_lir(lir, compiled);
    module.section(&wasm_encoder::CustomSection {
        name: lignin_grammar_ir::runtime::HOST_SECTION.into(),
        data: tables.encode().map_err(WasmEmitError::HostTables)?.into(),
    });

    Ok(module.finish())
}

fn memarg_unaligned() -> MemArg {
    MemArg {
        offset: 0,
        align: 0,
        target: wasm_encoder::MemArgTarget::Memory(0),
        ordering: None,
    }
}

/// Wasm SIMD128 `simd_scan_ascii_ws(ptr: i32, len: i32, pos: i32) -> i32`
fn build_simd128_scan_ws_fn() -> Function {
    // params: 0=ptr, 1=len, 2=pos; locals: 3=mask(i32), 4=v(v128)
    let mut f = Function::new([(1, ValType::I32), (1, ValType::V128)]);
    // SIMD 16-byte loop: while pos + 16 <= len
    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GtU);
    f.instruction(&Instruction::BrIf(1));

    // v = v128.load(ptr + pos)
    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::V128Load(memarg_unaligned()));
    f.instruction(&Instruction::LocalTee(4));
    // is_ws = (v == ' ') | (v == '\t')
    f.instruction(&Instruction::I32Const(b' ' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16Eq);
    f.instruction(&Instruction::LocalGet(4));
    f.instruction(&Instruction::I32Const(b'\t' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16Eq);
    f.instruction(&Instruction::V128Or);
    f.instruction(&Instruction::I8x16Bitmask);
    f.instruction(&Instruction::I32Const(0xFFFF));
    f.instruction(&Instruction::I32Xor); // non-ws bitmask
    f.instruction(&Instruction::LocalTee(3));
    f.instruction(&Instruction::If(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I32Ctz);
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::Return);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    // Scalar tail loop
    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GeU);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::I32Load8U(memarg_unaligned()));
    f.instruction(&Instruction::LocalTee(3));
    f.instruction(&Instruction::I32Const(b' ' as i32));
    f.instruction(&Instruction::I32Eq);
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I32Const(b'\t' as i32));
    f.instruction(&Instruction::I32Eq);
    f.instruction(&Instruction::I32Or);
    f.instruction(&Instruction::I32Eqz);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(1));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::End);
    f
}

/// Wasm SIMD128 `simd_scan_ascii_ident(ptr: i32, len: i32, pos: i32) -> i32`
fn build_simd128_scan_ident_fn() -> Function {
    // params: 0=ptr, 1=len, 2=pos; locals: 3=mask/byte(i32), 4=v(v128), 5=lower(v128)
    let mut f = Function::new([(1, ValType::I32), (2, ValType::V128)]);
    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GtU);
    f.instruction(&Instruction::BrIf(1));

    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::V128Load(memarg_unaligned()));
    f.instruction(&Instruction::LocalTee(4));
    // lower = v | 0x20
    f.instruction(&Instruction::I32Const(0x20));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::V128Or);
    f.instruction(&Instruction::LocalTee(5));
    // is_alpha = (lower >= 'a') & (lower <= 'z')
    f.instruction(&Instruction::I32Const(b'a' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16GeU);
    f.instruction(&Instruction::LocalGet(5));
    f.instruction(&Instruction::I32Const(b'z' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16LeU);
    f.instruction(&Instruction::V128And);
    // is_digit = (v >= '0') & (v <= '9')
    f.instruction(&Instruction::LocalGet(4));
    f.instruction(&Instruction::I32Const(b'0' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16GeU);
    f.instruction(&Instruction::LocalGet(4));
    f.instruction(&Instruction::I32Const(b'9' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16LeU);
    f.instruction(&Instruction::V128And);
    f.instruction(&Instruction::V128Or);
    // is_underscore = (v == '_')
    f.instruction(&Instruction::LocalGet(4));
    f.instruction(&Instruction::I32Const(b'_' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16Eq);
    f.instruction(&Instruction::V128Or);

    f.instruction(&Instruction::I8x16Bitmask);
    f.instruction(&Instruction::I32Const(0xFFFF));
    f.instruction(&Instruction::I32Xor);
    f.instruction(&Instruction::LocalTee(3));
    f.instruction(&Instruction::If(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I32Ctz);
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::Return);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    // Scalar tail
    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GeU);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::I32Load8U(memarg_unaligned()));
    f.instruction(&Instruction::LocalTee(3));
    // ((b|0x20)-'a' <= 25) | (b-'0' <= 9) | (b == '_')
    f.instruction(&Instruction::I32Const(0x20));
    f.instruction(&Instruction::I32Or);
    f.instruction(&Instruction::I32Const(b'a' as i32));
    f.instruction(&Instruction::I32Sub);
    f.instruction(&Instruction::I32Const(25));
    f.instruction(&Instruction::I32LeU);
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I32Const(b'0' as i32));
    f.instruction(&Instruction::I32Sub);
    f.instruction(&Instruction::I32Const(9));
    f.instruction(&Instruction::I32LeU);
    f.instruction(&Instruction::I32Or);
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I32Const(b'_' as i32));
    f.instruction(&Instruction::I32Eq);
    f.instruction(&Instruction::I32Or);
    f.instruction(&Instruction::I32Eqz);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(1));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::End);
    f
}

/// Wasm SIMD128 `simd_scan_ascii_digits(ptr: i32, len: i32, pos: i32) -> i32`
fn build_simd128_scan_digits_fn() -> Function {
    let mut f = Function::new([(1, ValType::I32), (1, ValType::V128)]);
    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GtU);
    f.instruction(&Instruction::BrIf(1));

    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::V128Load(memarg_unaligned()));
    f.instruction(&Instruction::LocalTee(4));
    f.instruction(&Instruction::I32Const(b'0' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16GeU);
    f.instruction(&Instruction::LocalGet(4));
    f.instruction(&Instruction::I32Const(b'9' as i32));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::I8x16LeU);
    f.instruction(&Instruction::V128And);
    f.instruction(&Instruction::I8x16Bitmask);
    f.instruction(&Instruction::I32Const(0xFFFF));
    f.instruction(&Instruction::I32Xor);
    f.instruction(&Instruction::LocalTee(3));
    f.instruction(&Instruction::If(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I32Ctz);
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::Return);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    // Scalar tail
    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GeU);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::I32Load8U(memarg_unaligned()));
    f.instruction(&Instruction::I32Const(b'0' as i32));
    f.instruction(&Instruction::I32Sub);
    f.instruction(&Instruction::I32Const(9));
    f.instruction(&Instruction::I32GtU);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(1));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::End);
    f
}

/// Wasm SIMD128 `simd_scan_until_byte(ptr: i32, len: i32, pos: i32, needle: i32) -> i32`
fn build_simd128_scan_until_byte_fn() -> Function {
    // params: 0=ptr, 1=len, 2=pos, 3=needle; locals: 4=mask(i32), 5=splat(v128)
    let mut f = Function::new([(1, ValType::I32), (1, ValType::V128)]);
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I8x16Splat);
    f.instruction(&Instruction::LocalSet(5));

    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GtU);
    f.instruction(&Instruction::BrIf(1));

    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::V128Load(memarg_unaligned()));
    f.instruction(&Instruction::LocalGet(5));
    f.instruction(&Instruction::I8x16Eq);
    f.instruction(&Instruction::I8x16Bitmask);
    f.instruction(&Instruction::LocalTee(4));
    f.instruction(&Instruction::If(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(4));
    f.instruction(&Instruction::I32Ctz);
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::Return);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(16));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    // Scalar tail
    f.instruction(&Instruction::Block(BlockType::Empty));
    f.instruction(&Instruction::Loop(BlockType::Empty));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::LocalGet(1));
    f.instruction(&Instruction::I32GeU);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(0));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::I32Load8U(memarg_unaligned()));
    f.instruction(&Instruction::LocalGet(3));
    f.instruction(&Instruction::I32Eq);
    f.instruction(&Instruction::BrIf(1));
    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::I32Const(1));
    f.instruction(&Instruction::I32Add);
    f.instruction(&Instruction::LocalSet(2));
    f.instruction(&Instruction::Br(0));
    f.instruction(&Instruction::End);
    f.instruction(&Instruction::End);

    f.instruction(&Instruction::LocalGet(2));
    f.instruction(&Instruction::End);
    f
}

fn encode_sem_fact_tables(lir: &LirModule, compiled: Option<&CompiledGrammarIr>) -> Vec<u8> {
    let owned = if let Some(c) = compiled {
        OwnedSemFactTables {
            language_name: c.language_name.clone(),
            grammar_hash_hex: c.grammar_hash_hex.clone(),
            trait_impls: c
                .sem_tables
                .trait_impls
                .iter()
                .map(|ti| {
                    let schema = c
                        .node_schemas
                        .iter()
                        .find(|s| s.syntax_kind == ti.node_kind || s.name == ti.node_name);
                    OwnedTraitImpl {
                        trait_name: ti.trait_name.clone(),
                        node_name: ti.node_name.clone(),
                        node_kind: ti.node_kind,
                        methods: ti
                            .methods
                            .iter()
                            .map(|(m_name, m_expr)| {
                                let slot_index = m_expr
                                    .trim()
                                    .strip_prefix("(. self ")
                                    .and_then(|r| r.strip_suffix(')'))
                                    .map(str::trim)
                                    .and_then(|fname| {
                                        schema.and_then(|sc| {
                                            sc.fields
                                                .iter()
                                                .find(|f| f.name == fname || f.rust_name == fname)
                                                .map(|f| f.slot_index as u16)
                                        })
                                    });
                                OwnedTraitMethod {
                                    name: m_name.clone(),
                                    slot_index,
                                    expr: m_expr.clone(),
                                }
                            })
                            .collect(),
                    }
                })
                .collect(),
            scope_rules: c
                .sem_tables
                .scope_rules
                .iter()
                .map(|r| OwnedScopeRule {
                    name: r.name.clone(),
                    node_kind: r.node_kind,
                    action: match &r.action {
                        CompiledScopeAction::OpenScope { tag } => {
                            OwnedScopeAction::OpenScope { tag: tag.clone() }
                        }
                        CompiledScopeAction::Declare {
                            name_slot,
                            namespace,
                            entity_kind,
                            visibility,
                        } => OwnedScopeAction::Declare {
                            name_slot: *name_slot,
                            namespace: namespace.clone(),
                            entity_kind: entity_kind.clone(),
                            visibility: visibility.clone(),
                        },
                        CompiledScopeAction::Reference {
                            name_slot,
                            namespace,
                        } => OwnedScopeAction::Reference {
                            name_slot: *name_slot,
                            namespace: namespace.clone(),
                        },
                        CompiledScopeAction::Import { path_slot, is_star } => {
                            OwnedScopeAction::Import {
                                path_slot: *path_slot,
                                is_star: *is_star,
                            }
                        }
                        CompiledScopeAction::Export { name_slot } => OwnedScopeAction::Export {
                            name_slot: *name_slot,
                        },
                        CompiledScopeAction::MemberAccess {
                            recv_slot,
                            member_slot,
                        } => OwnedScopeAction::MemberAccess {
                            recv_slot: *recv_slot,
                            member_slot: *member_slot,
                        },
                        CompiledScopeAction::NarrowingGuard {
                            cond_slot,
                            body_slot,
                        } => OwnedScopeAction::NarrowingGuard {
                            cond_slot: *cond_slot,
                            body_slot: *body_slot,
                        },
                        CompiledScopeAction::NameJump { global } => {
                            OwnedScopeAction::NameJump { global: *global }
                        }
                        CompiledScopeAction::Raw { desc } => {
                            OwnedScopeAction::Raw { desc: desc.clone() }
                        }
                    },
                })
                .collect(),
            typing_rules: c
                .sem_tables
                .typing_rules
                .iter()
                .map(|r| OwnedTypingRule {
                    name: r.name.clone(),
                    node_kind: r.node_kind,
                    action: match &r.action {
                        CompiledTypingAction::Literal { builtin } => OwnedTypingAction::Literal {
                            builtin: builtin.clone(),
                        },
                        CompiledTypingAction::Annotation { type_slot } => {
                            OwnedTypingAction::Annotation {
                                type_slot: *type_slot,
                            }
                        }
                        CompiledTypingAction::CallReturn { callee_slot } => {
                            OwnedTypingAction::CallReturn {
                                callee_slot: *callee_slot,
                            }
                        }
                        CompiledTypingAction::MemberType {
                            recv_slot,
                            member_slot,
                        } => OwnedTypingAction::MemberType {
                            recv_slot: *recv_slot,
                            member_slot: *member_slot,
                        },
                        CompiledTypingAction::AssignFlow { lhs_slot, rhs_slot } => {
                            OwnedTypingAction::AssignFlow {
                                lhs_slot: *lhs_slot,
                                rhs_slot: *rhs_slot,
                            }
                        }
                        CompiledTypingAction::SelfAttrWrite {
                            attr_slot,
                            rhs_slot,
                        } => OwnedTypingAction::SelfAttrWrite {
                            attr_slot: *attr_slot,
                            rhs_slot: *rhs_slot,
                        },
                        CompiledTypingAction::Raw { desc } => {
                            OwnedTypingAction::Raw { desc: desc.clone() }
                        }
                    },
                })
                .collect(),
        }
    } else {
        OwnedSemFactTables {
            language_name: lir.language_name.clone(),
            ..Default::default()
        }
    };
    owned.encode_lgsm()
}

fn emit_default_ret_wasm(func: &mut Function, ret_ty: Option<LirType>) {
    match ret_ty {
        Some(LirType::U32) => {
            func.instruction(&Instruction::I32Const(0));
            func.instruction(&Instruction::Return);
        }
        Some(LirType::U64) => {
            func.instruction(&Instruction::I64Const(0));
            func.instruction(&Instruction::Return);
        }
        None => {
            func.instruction(&Instruction::Return);
        }
    }
}

struct WasmEmitter<'a> {
    func: &'a mut Function,
    host: &'a BTreeMap<&'static str, u32>,
    lir_funcs: &'a BTreeMap<String, u32>,
    lir_func_rets: &'a BTreeMap<String, Option<LirType>>,
    lir_func_params: &'a BTreeMap<String, Vec<LirType>>,
    var_tys: &'a [LirType],
    ret_ty: Option<LirType>,
    loop_base_local: u32,
    loop_depth: u32,
    scratch_i32_a: u32,
    scratch_i32_b: u32,
    scratch_i64_a: u32,
    scratch_i64_b: u32,
    block_depth: u32,
    labels: Vec<(u32, u32)>,
}

impl<'a> WasmEmitter<'a> {
    fn rel_depth(&self, label: u32) -> Option<u32> {
        let &(_, target_depth) = self.labels.iter().rev().find(|(l, _)| *l == label)?;
        Some(self.block_depth - target_depth)
    }

    fn coerce(&mut self, from: LirType, to: LirType) {
        match (from, to) {
            (LirType::U32, LirType::U64) => {
                self.func.instruction(&Instruction::I64ExtendI32U);
            }
            (LirType::U64, LirType::U32) => {
                self.func.instruction(&Instruction::I32WrapI64);
            }
            _ => {}
        }
    }

    fn emit_stmt_slice(&mut self, stmts: &[LirStmt]) {
        let mut i = 0usize;
        while i < stmts.len() {
            if let LirStmt::BoundaryHook {
                op: BoundaryHookOp::Enter,
                rule_id,
            } = &stmts[i]
            {
                let mut j = i + 1;
                let mut depth = 1usize;
                while j < stmts.len() && depth > 0 {
                    if let LirStmt::BoundaryHook { op, .. } = &stmts[j] {
                        match op {
                            BoundaryHookOp::Enter => depth += 1,
                            BoundaryHookOp::Exit => depth -= 1,
                            BoundaryHookOp::TrySkipReuse => {}
                        }
                    }
                    if depth > 0 {
                        j += 1;
                    }
                }
                if j < stmts.len() {
                    self.func
                        .instruction(&Instruction::I32Const(*rule_id as i32));
                    self.func
                        .instruction(&Instruction::Call(self.host["try_reuse_boundary"]));
                    invalidate_kind(self.func);
                    self.func.instruction(&Instruction::I32Eqz);
                    self.func.instruction(&Instruction::If(BlockType::Empty));
                    self.block_depth += 1;

                    self.func.instruction(&Instruction::I32Const(0));
                    self.func
                        .instruction(&Instruction::I32Const(*rule_id as i32));
                    self.func
                        .instruction(&Instruction::Call(self.host["boundary_hook"]));

                    self.emit_stmt_slice(&stmts[i + 1..j]);

                    self.func.instruction(&Instruction::I32Const(1));
                    self.func
                        .instruction(&Instruction::I32Const(*rule_id as i32));
                    self.func
                        .instruction(&Instruction::Call(self.host["boundary_hook"]));

                    self.block_depth -= 1;
                    self.func.instruction(&Instruction::End);
                    i = j + 1;
                    continue;
                }
            }
            self.emit_stmt(&stmts[i]);
            i += 1;
        }
    }

    fn emit_stmt(&mut self, stmt: &LirStmt) {
        match stmt {
            LirStmt::LocalSet(idx, expr) => {
                let got = self.emit_expr(expr);
                let target = self.var_tys[*idx as usize];
                self.coerce(got, target);
                self.func.instruction(&Instruction::LocalSet(*idx as u32));
            }
            LirStmt::Block { label, body } => {
                self.func.instruction(&Instruction::Block(BlockType::Empty));
                self.block_depth += 1;
                self.labels.push((*label, self.block_depth));
                self.emit_stmt_slice(body);
                self.labels.pop();
                self.block_depth -= 1;
                self.func.instruction(&Instruction::End);
            }
            LirStmt::Loop { label, body } => {
                let previous = self.loop_base_local + self.loop_depth;
                self.loop_depth += 1;
                self.func.instruction(&Instruction::I64Const(-1));
                self.func.instruction(&Instruction::LocalSet(previous));

                self.func.instruction(&Instruction::Block(BlockType::Empty));
                self.block_depth += 1;
                let break_depth = self.block_depth;
                self.labels.push((*label, break_depth));

                self.func.instruction(&Instruction::Loop(BlockType::Empty));
                self.block_depth += 1;
                self.func.instruction(&Instruction::LocalGet(previous));
                self.func
                    .instruction(&Instruction::Call(self.host["loop_head"]));
                self.func.instruction(&Instruction::LocalTee(previous));
                self.func.instruction(&Instruction::I64Const(-1));
                self.func.instruction(&Instruction::I64Eq);
                self.func
                    .instruction(&Instruction::BrIf(self.block_depth - break_depth));
                self.emit_stmt_slice(body);
                self.func.instruction(&Instruction::Br(0));

                self.block_depth -= 1;
                self.func.instruction(&Instruction::End); // end loop

                self.labels.pop();
                self.block_depth -= 1;
                self.func.instruction(&Instruction::End); // end outer block
                self.loop_depth -= 1;
            }
            LirStmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let ct = self.emit_expr(cond);
                self.coerce(ct, LirType::U32);
                self.func.instruction(&Instruction::If(BlockType::Empty));
                self.block_depth += 1;
                self.emit_stmt_slice(then_body);
                if !else_body.is_empty() {
                    self.func.instruction(&Instruction::Else);
                    self.emit_stmt_slice(else_body);
                }
                self.block_depth -= 1;
                self.func.instruction(&Instruction::End);
            }
            LirStmt::Switch {
                scrutinee,
                arms,
                default,
            } => {
                let st = self.emit_expr(scrutinee);
                self.coerce(st, LirType::U32);
                self.func
                    .instruction(&Instruction::LocalSet(self.scratch_i32_a));

                // Use dense Wasm `br_table` when arms span <= 256 values and have >= 3 distinct entries
                let can_br_table = arms.len() >= 3 && {
                    let min_k = arms.iter().map(|(k, _)| *k).min().unwrap_or(0);
                    let max_k = arms.iter().map(|(k, _)| *k).max().unwrap_or(0);
                    max_k - min_k <= 256
                };

                let unique_arms = lignin_grammar_ir::lir::group_switch_arms(arms);
                if can_br_table {
                    let min_k = arms.iter().map(|(k, _)| *k).min().unwrap_or(0);
                    let max_k = arms.iter().map(|(k, _)| *k).max().unwrap_or(0);
                    let span = (max_k - min_k + 1) as usize;
                    let num_arms = unique_arms.len() as u32;
                    let default_target = num_arms;
                    let mut table_targets = vec![default_target; span];
                    for (idx, (keys, _)) in unique_arms.iter().enumerate() {
                        for key in keys {
                            table_targets[(*key - min_k) as usize] = idx as u32;
                        }
                    }

                    // Nested block ladder:
                    // block $end
                    //   block $default
                    //     block $arm_{n-1}
                    //       ...
                    //       block $arm_0
                    //         local.get scrutinee - min_k
                    //         br_table [targets...] $default
                    //       end ($arm_0) -> emit arm 0; br $end
                    //     end ($arm_1) -> emit arm 1; br $end
                    //     ...
                    //   end ($default) -> emit default
                    // end ($end)
                    self.func.instruction(&Instruction::Block(BlockType::Empty)); // $end
                    self.block_depth += 1;
                    let end_depth = self.block_depth;

                    self.func.instruction(&Instruction::Block(BlockType::Empty)); // $default
                    self.block_depth += 1;

                    for _ in 0..num_arms {
                        self.func.instruction(&Instruction::Block(BlockType::Empty));
                        self.block_depth += 1;
                    }

                    self.func
                        .instruction(&Instruction::LocalGet(self.scratch_i32_a));
                    if min_k != 0 {
                        self.func.instruction(&Instruction::I32Const(min_k as i32));
                        self.func.instruction(&Instruction::I32Sub);
                    }
                    self.func
                        .instruction(&Instruction::BrTable(table_targets.into(), default_target));

                    for (_, body) in &unique_arms {
                        self.block_depth -= 1;
                        self.func.instruction(&Instruction::End);
                        self.emit_stmt_slice(body);
                        self.func
                            .instruction(&Instruction::Br(self.block_depth - end_depth));
                    }

                    // $default
                    self.block_depth -= 1;
                    self.func.instruction(&Instruction::End);
                    self.emit_stmt_slice(default);

                    // $end
                    self.block_depth -= 1;
                    self.func.instruction(&Instruction::End);
                } else {
                    self.func.instruction(&Instruction::Block(BlockType::Empty));
                    self.block_depth += 1;
                    let end_depth = self.block_depth;

                    for (keys, body) in unique_arms {
                        for (i, key) in keys.into_iter().enumerate() {
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i32_a));
                            self.func.instruction(&Instruction::I32Const(key as i32));
                            self.func.instruction(&Instruction::I32Eq);
                            if i != 0 {
                                self.func.instruction(&Instruction::I32Or);
                            }
                        }
                        self.func.instruction(&Instruction::If(BlockType::Empty));
                        self.block_depth += 1;
                        self.emit_stmt_slice(body);
                        self.func
                            .instruction(&Instruction::Br(self.block_depth - end_depth));
                        self.block_depth -= 1;
                        self.func.instruction(&Instruction::End);
                    }

                    self.emit_stmt_slice(default);

                    self.block_depth -= 1;
                    self.func.instruction(&Instruction::End);
                }
            }
            LirStmt::Br(label) => {
                if let Some(d) = self.rel_depth(*label) {
                    self.func.instruction(&Instruction::Br(d));
                }
            }
            LirStmt::BrIf { label, cond } => {
                let ct = self.emit_expr(cond);
                self.coerce(ct, LirType::U32);
                if let Some(d) = self.rel_depth(*label) {
                    self.func.instruction(&Instruction::BrIf(d));
                }
            }
            LirStmt::Call { func_name, args } => {
                let ptys = self
                    .lir_func_params
                    .get(func_name)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for (idx, a) in args.iter().enumerate() {
                    let got = self.emit_expr(a);
                    if let Some(&want) = ptys.get(idx) {
                        self.coerce(got, want);
                    }
                }
                self.func
                    .instruction(&Instruction::Call(self.lir_funcs[func_name]));
                if self
                    .lir_func_rets
                    .get(func_name)
                    .copied()
                    .flatten()
                    .is_some()
                {
                    self.func.instruction(&Instruction::Drop);
                }
            }
            LirStmt::Return(val) => {
                if let Some(e) = val {
                    let got = self.emit_expr(e);
                    if let Some(rt) = self.ret_ty {
                        self.coerce(got, rt);
                    }
                }
                leave_rule(self.func);
                if val.is_none() && self.ret_ty.is_some() {
                    emit_default_ret_wasm(self.func, self.ret_ty);
                } else {
                    self.func.instruction(&Instruction::Return);
                }
            }
            LirStmt::Trap(code) => {
                self.func.instruction(&Instruction::I32Const(*code as i32));
                self.func.instruction(&Instruction::Call(self.host["trap"]));
                leave_rule(self.func);
                emit_default_ret_wasm(self.func, self.ret_ty);
            }
            LirStmt::LexModeSet(mode_id) => {
                self.func
                    .instruction(&Instruction::I32Const(*mode_id as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["lex_mode_set"]));
                invalidate_kind(self.func);
            }
            LirStmt::LayoutExit { close_kind } => {
                self.func
                    .instruction(&Instruction::I32Const(*close_kind as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["layout_exit"]));
            }
            LirStmt::EmitVirtual {
                kind,
                before_trivia,
                threshold_col,
            } => {
                self.func.instruction(&Instruction::I32Const(*kind as i32));
                self.func
                    .instruction(&Instruction::I32Const(*before_trivia as i32));
                self.func
                    .instruction(&Instruction::I32Const(*threshold_col as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["emit_virtual"]));
            }
            LirStmt::Bump {
                expected_kind,
                required,
            } => {
                self.func.instruction(&Instruction::I32Const(
                    expected_kind.map_or(-1, |k| k as i32),
                ));
                self.func
                    .instruction(&Instruction::I32Const(*required as i32));
                self.func.instruction(&Instruction::Call(self.host["bump"]));
                invalidate_kind(self.func);
            }
            LirStmt::EmitMissing => {
                self.func
                    .instruction(&Instruction::Call(self.host["emit_missing"]));
            }
            LirStmt::EmitEmpty => {
                self.func
                    .instruction(&Instruction::Call(self.host["emit_empty"]));
            }
            LirStmt::StartNode {
                kind,
                is_list,
                ctx_hazard,
            } => {
                self.func.instruction(&Instruction::I32Const(*kind as i32));
                self.func
                    .instruction(&Instruction::I32Const(*is_list as i32));
                self.func
                    .instruction(&Instruction::I32Const(*ctx_hazard as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["start_node"]));
                self.func.instruction(&Instruction::Drop);
            }
            LirStmt::FinishNode => {
                self.func
                    .instruction(&Instruction::Call(self.host["finish_node"]));
            }
            LirStmt::Precede { marker_local, kind } => {
                self.func
                    .instruction(&Instruction::LocalGet(*marker_local as u32));
                let mty = self.var_tys[*marker_local as usize];
                self.coerce(mty, LirType::U32);
                self.func.instruction(&Instruction::I32Const(*kind as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["precede"]));
                self.coerce(LirType::U32, mty);
                self.func
                    .instruction(&Instruction::LocalSet(*marker_local as u32));
            }
            LirStmt::Rollback { checkpoint_local } => {
                self.func
                    .instruction(&Instruction::LocalGet(*checkpoint_local as u32));
                let cty = self.var_tys[*checkpoint_local as usize];
                self.coerce(cty, LirType::U32);
                self.func
                    .instruction(&Instruction::Call(self.host["rollback"]));
                invalidate_kind(self.func);
            }
            LirStmt::ReshapeEvents { start_local, op_id } => {
                self.func
                    .instruction(&Instruction::LocalGet(*start_local as u32));
                let sty = self.var_tys[*start_local as usize];
                self.coerce(sty, LirType::U32);
                self.func.instruction(&Instruction::I32Const(*op_id as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["reshape_events"]));
            }
            LirStmt::RecoveryOp {
                op,
                arg,
                layout_guard,
            } => {
                let tag = match op {
                    RecoveryAction::Push => 0,
                    RecoveryAction::Pop => 1,
                    RecoveryAction::Contains => 2,
                    RecoveryAction::SkipBalanced => 3,
                };
                self.func.instruction(&Instruction::I32Const(tag));
                if let Some(e) = arg {
                    let t = self.emit_expr(e);
                    self.coerce(t, LirType::U32);
                } else {
                    self.func.instruction(&Instruction::I32Const(0));
                }
                self.func
                    .instruction(&Instruction::I32Const(*layout_guard as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["recovery_op"]));
                invalidate_kind(self.func);
            }
            LirStmt::BoundaryHook { op, rule_id } => {
                let tag = match op {
                    BoundaryHookOp::Enter => 0,
                    BoundaryHookOp::Exit => 1,
                    BoundaryHookOp::TrySkipReuse => 2,
                };
                self.func.instruction(&Instruction::I32Const(tag));
                self.func
                    .instruction(&Instruction::I32Const(*rule_id as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["boundary_hook"]));
            }
            LirStmt::LexModeRestore(local_idx) => {
                self.func
                    .instruction(&Instruction::LocalGet(*local_idx as u32));
                let lty = self.var_tys[*local_idx as usize];
                self.coerce(lty, LirType::U32);
                self.func
                    .instruction(&Instruction::Call(self.host["lex_mode_set"]));
                invalidate_kind(self.func);
            }
            LirStmt::CtxMaskSet(e) => {
                let t = self.emit_expr(e);
                self.coerce(t, LirType::U32);
                self.func
                    .instruction(&Instruction::Call(self.host["ctx_mask_set"]));
            }
            LirStmt::EmitDiag { code, msg_id } => {
                self.func.instruction(&Instruction::I32Const(*code as i32));
                self.func
                    .instruction(&Instruction::I32Const(*msg_id as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["emit_diag"]));
            }
        }
    }

    fn emit_expr(&mut self, expr: &LirExpr) -> LirType {
        match expr {
            LirExpr::Const32(v) => {
                self.func.instruction(&Instruction::I32Const(*v as i32));
                LirType::U32
            }
            LirExpr::Const64(v) => {
                self.func.instruction(&Instruction::I64Const(*v as i64));
                LirType::U64
            }
            LirExpr::Alu(op, a, b) => {
                let at = self.emit_expr(a);
                if at == LirType::U32 {
                    let bt = self.emit_expr(b);
                    self.coerce(bt, LirType::U32);
                    match op {
                        AluOp::Add => {
                            self.func.instruction(&Instruction::I32Add);
                        }
                        AluOp::Sub => {
                            self.func.instruction(&Instruction::I32Sub);
                        }
                        AluOp::SatSub => {
                            self.func
                                .instruction(&Instruction::LocalSet(self.scratch_i32_b));
                            self.func
                                .instruction(&Instruction::LocalSet(self.scratch_i32_a));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i32_a));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i32_b));
                            self.func.instruction(&Instruction::I32GtU);
                            self.func
                                .instruction(&Instruction::If(BlockType::Result(ValType::I32)));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i32_a));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i32_b));
                            self.func.instruction(&Instruction::I32Sub);
                            self.func.instruction(&Instruction::Else);
                            self.func.instruction(&Instruction::I32Const(0));
                            self.func.instruction(&Instruction::End);
                        }
                        AluOp::And => {
                            self.func.instruction(&Instruction::I32And);
                        }
                        AluOp::Or => {
                            self.func.instruction(&Instruction::I32Or);
                        }
                        AluOp::Xor => {
                            self.func.instruction(&Instruction::I32Xor);
                        }
                        AluOp::Shl => {
                            self.func.instruction(&Instruction::I32Shl);
                        }
                        AluOp::Shr => {
                            self.func.instruction(&Instruction::I32ShrU);
                        }
                    }
                    LirType::U32
                } else {
                    let bt = self.emit_expr(b);
                    self.coerce(bt, LirType::U64);
                    match op {
                        AluOp::Add => {
                            self.func.instruction(&Instruction::I64Add);
                        }
                        AluOp::Sub => {
                            self.func.instruction(&Instruction::I64Sub);
                        }
                        AluOp::SatSub => {
                            self.func
                                .instruction(&Instruction::LocalSet(self.scratch_i64_b));
                            self.func
                                .instruction(&Instruction::LocalSet(self.scratch_i64_a));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i64_a));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i64_b));
                            self.func.instruction(&Instruction::I64GtU);
                            self.func
                                .instruction(&Instruction::If(BlockType::Result(ValType::I64)));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i64_a));
                            self.func
                                .instruction(&Instruction::LocalGet(self.scratch_i64_b));
                            self.func.instruction(&Instruction::I64Sub);
                            self.func.instruction(&Instruction::Else);
                            self.func.instruction(&Instruction::I64Const(0));
                            self.func.instruction(&Instruction::End);
                        }
                        AluOp::And => {
                            self.func.instruction(&Instruction::I64And);
                        }
                        AluOp::Or => {
                            self.func.instruction(&Instruction::I64Or);
                        }
                        AluOp::Xor => {
                            self.func.instruction(&Instruction::I64Xor);
                        }
                        AluOp::Shl => {
                            self.func.instruction(&Instruction::I64Shl);
                        }
                        AluOp::Shr => {
                            self.func.instruction(&Instruction::I64ShrU);
                        }
                    }
                    LirType::U64
                }
            }
            LirExpr::Cmp(op, a, b) => {
                let at = self.emit_expr(a);
                let bt = self.emit_expr(b);
                self.coerce(bt, at);
                if at == LirType::U32 {
                    self.func.instruction(&match op {
                        CmpOp::Eq => Instruction::I32Eq,
                        CmpOp::Ne => Instruction::I32Ne,
                        CmpOp::Lt => Instruction::I32LtU,
                        CmpOp::Le => Instruction::I32LeU,
                        CmpOp::Gt => Instruction::I32GtU,
                        CmpOp::Ge => Instruction::I32GeU,
                    });
                } else {
                    self.func.instruction(&match op {
                        CmpOp::Eq => Instruction::I64Eq,
                        CmpOp::Ne => Instruction::I64Ne,
                        CmpOp::Lt => Instruction::I64LtU,
                        CmpOp::Le => Instruction::I64LeU,
                        CmpOp::Gt => Instruction::I64GtU,
                        CmpOp::Ge => Instruction::I64GeU,
                    });
                }
                LirType::U32
            }
            LirExpr::LocalGet(idx) => {
                self.func.instruction(&Instruction::LocalGet(*idx as u32));
                self.var_tys[*idx as usize]
            }
            LirExpr::Widen(a) => {
                let t = self.emit_expr(a);
                self.coerce(t, LirType::U64);
                LirType::U64
            }
            LirExpr::Trunc(a) => {
                let t = self.emit_expr(a);
                self.coerce(t, LirType::U32);
                LirType::U32
            }
            LirExpr::SrcByte(off) => {
                let t = self.emit_expr(off);
                self.coerce(t, LirType::U32);
                self.func
                    .instruction(&Instruction::Call(self.host["src_byte"]));
                LirType::U32
            }
            LirExpr::SrcSliceEq { offset, str_id } => {
                let t = self.emit_expr(offset);
                self.coerce(t, LirType::U32);
                self.func
                    .instruction(&Instruction::I32Const(*str_id as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["src_slice_eq"]));
                LirType::U32
            }
            LirExpr::TableLoad { table_id, index } => {
                self.func
                    .instruction(&Instruction::I32Const(*table_id as i32));
                let t = self.emit_expr(index);
                self.coerce(t, LirType::U32);
                self.func
                    .instruction(&Instruction::Call(self.host["table_load"]));
                LirType::U32
            }
            LirExpr::Scan { op, pos } => {
                let (tag, b1, b2, b3) = match *op {
                    SimdScanOp::AsciiWs => (0, 0, 0, 0),
                    SimdScanOp::AsciiWsNl => (1, 0, 0, 0),
                    SimdScanOp::AsciiIdent => (2, 0, 0, 0),
                    SimdScanOp::AsciiDigits => (3, 0, 0, 0),
                    SimdScanOp::UntilByte(a) => (4, a as i32, 0, 0),
                    SimdScanOp::UntilAny2(a, b) => (5, a as i32, b as i32, 0),
                    SimdScanOp::UntilAny3(a, b, c) => (6, a as i32, b as i32, c as i32),
                };
                self.func.instruction(&Instruction::I32Const(tag));
                let t = self.emit_expr(pos);
                self.coerce(t, LirType::U32);
                self.func.instruction(&Instruction::I32Const(b1));
                self.func.instruction(&Instruction::I32Const(b2));
                self.func.instruction(&Instruction::I32Const(b3));
                self.func
                    .instruction(&Instruction::Call(self.host["scan_simd"]));
                LirType::U32
            }
            LirExpr::LexModeOp(action) => match action {
                LexModeAction::Get => {
                    self.func
                        .instruction(&Instruction::Call(self.host["lex_mode_get"]));
                    LirType::U32
                }
                LexModeAction::Set(m) => {
                    self.func.instruction(&Instruction::I32Const(*m as i32));
                    self.func
                        .instruction(&Instruction::Call(self.host["lex_mode_set"]));
                    invalidate_kind(self.func);
                    self.func.instruction(&Instruction::I32Const(*m as i32));
                    LirType::U32
                }
                LexModeAction::ScanCacheLookup => {
                    self.func
                        .instruction(&Instruction::Call(self.host["scan_cache_lookup"]));
                    LirType::U32
                }
            },
            LirExpr::LayoutEnter {
                metric,
                rule,
                open_kind,
            } => {
                self.func
                    .instruction(&Instruction::I32Const(*metric as i32));
                self.func.instruction(&Instruction::I32Const(*rule as i32));
                self.func
                    .instruction(&Instruction::I32Const(*open_kind as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["layout_enter"]));
                invalidate_kind(self.func);
                LirType::U32
            }
            LirExpr::LayoutCheck {
                metric,
                misalign,
                close_on_table,
            } => {
                self.func
                    .instruction(&Instruction::I32Const(*metric as i32));
                self.func
                    .instruction(&Instruction::I32Const(*misalign as i32));
                self.func.instruction(&Instruction::I32Const(
                    close_on_table.map_or(-1, |t| t as i32),
                ));
                self.func
                    .instruction(&Instruction::Call(self.host["layout_check"]));
                LirType::U32
            }
            LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }) => {
                self.func
                    .instruction(&Instruction::GlobalGet(LOOKAHEAD_KIND));
                self.func.instruction(&Instruction::I32Const(-1));
                self.func.instruction(&Instruction::I32Eq);
                self.func.instruction(&Instruction::If(BlockType::Empty));
                self.func.instruction(&Instruction::I32Const(0));
                self.func
                    .instruction(&Instruction::Call(self.host["peek_kind"]));
                self.func
                    .instruction(&Instruction::GlobalSet(LOOKAHEAD_KIND));
                self.func.instruction(&Instruction::End);
                self.func
                    .instruction(&Instruction::GlobalGet(LOOKAHEAD_KIND));
                LirType::U32
            }
            LirExpr::Peek(PeekQuery::Kind { lookahead }) => {
                self.func
                    .instruction(&Instruction::I32Const(*lookahead as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["peek_kind"]));
                LirType::U32
            }
            LirExpr::Peek(PeekQuery::TextEq { lookahead, str_id }) => {
                self.func
                    .instruction(&Instruction::I32Const(*lookahead as i32));
                self.func
                    .instruction(&Instruction::I32Const(*str_id as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["peek_text_eq"]));
                LirType::U32
            }
            LirExpr::Peek(PeekQuery::LayoutFlag {
                lookahead,
                flag_mask,
            }) => {
                self.func
                    .instruction(&Instruction::I32Const(*lookahead as i32));
                self.func
                    .instruction(&Instruction::I32Const(*flag_mask as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["peek_flag"]));
                LirType::U32
            }
            LirExpr::CtxMaskGet => {
                self.func
                    .instruction(&Instruction::Call(self.host["ctx_mask_get"]));
                LirType::U32
            }
            LirExpr::EventMark => {
                self.func
                    .instruction(&Instruction::Call(self.host["event_mark"]));
                LirType::U32
            }
            LirExpr::Checkpoint => {
                self.func
                    .instruction(&Instruction::Call(self.host["checkpoint"]));
                LirType::U32
            }
            LirExpr::RecoveryContains { kind_expr } => {
                let t = self.emit_expr(kind_expr);
                self.coerce(t, LirType::U32);
                self.func
                    .instruction(&Instruction::Call(self.host["recovery_contains"]));
                LirType::U32
            }
            LirExpr::CallExpr { func_name, args } => {
                let ptys = self
                    .lir_func_params
                    .get(func_name)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for (idx, a) in args.iter().enumerate() {
                    let got = self.emit_expr(a);
                    if let Some(&want) = ptys.get(idx) {
                        self.coerce(got, want);
                    }
                }
                self.func
                    .instruction(&Instruction::Call(self.lir_funcs[func_name]));
                self.lir_func_rets
                    .get(func_name)
                    .copied()
                    .flatten()
                    .unwrap_or(LirType::U32)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_grammar_ir::LirFunction;

    #[test]
    fn emits_valid_wasm_header_simd128_and_lgsm_v2_segment() {
        let lir = LirModule {
            language_name: "demo".into(),
            root_func: "parse_root".into(),
            mode_count: 1,
            has_lexical_asi: false,
            asi_token: 0,
            asi_triggers: vec![],
            tables: vec![],
            strings: vec![],
            functions: vec![LirFunction {
                name: "parse_root".into(),
                rule_kind: 1,
                params: vec![],
                locals: vec![LirType::U32],
                ret: None,
                body: vec![
                    LirStmt::StartNode {
                        kind: 1,
                        is_list: false,
                        ctx_hazard: 0,
                    },
                    LirStmt::Bump {
                        expected_kind: None,
                        required: false,
                    },
                    LirStmt::FinishNode,
                ],
            }],
        };
        let wasm = emit_wasm_module(&lir, None).unwrap();
        assert_eq!(&wasm[0..4], b"\0asm");
        assert_eq!(&wasm[4..8], &[1, 0, 0, 0]);
        assert!(wasm.windows(4).any(|w| w == b"LGSM"));
        assert!(wasm.windows(18).any(|w| w == b"simd_scan_ascii_ws"));
    }
}
