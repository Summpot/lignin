//! `wasm32` 目标机械发射器（规格 07 §1.1 & 09 §1.1–1.4）
//! 消费 `ParserLir`（6 组 27 条结构化指令）与可选 `CompiledGrammarIr`（只读 `sem_fact_tables` 数据段），
//! 经 `wasm-encoder` 直出标准 `.wasm` 模块。

use std::collections::BTreeMap;

use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledGrammarIr, LexModeAction, LirExpr, LirModule, LirStmt,
    LirType, LirVerifyError, PeekQuery, RecoveryAction, SimdScanOp, assert_lir_well_formed,
};
use thiserror::Error;
use wasm_encoder::{
    BlockType, CodeSection, ConstExpr, DataSection, EntityType, ExportKind, ExportSection,
    Function, FunctionSection, GlobalSection, GlobalType, ImportSection, Instruction, MemorySection,
    MemoryType, Module, TypeSection, ValType,
};

#[derive(Debug, Error)]
pub enum WasmEmitError {
    #[error("LIR verification failed: {0:?}")]
    Verify(Vec<LirVerifyError>),
    #[error("missing root function `{0}`")]
    MissingRoot(String),
}

fn val_ty(t: LirType) -> ValType {
    match t {
        LirType::U32 => ValType::I32,
        LirType::U64 => ValType::I64,
    }
}

/// 将 `ParserLir` 与可选 `CompiledGrammarIr` 发射为标准 `.wasm` 二进制模块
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

    // 1. Declare host import functions under module "lignin_host" (exact parity with Cranelift)
    let host_defs: &[(&str, &[ValType], &[ValType])] = &[
        ("enter_call", &[], &[ValType::I32]),
        ("exit_call", &[], &[]),
        ("consume_fuel", &[ValType::I64], &[ValType::I32]),
        ("trap", &[ValType::I32], &[]),
        ("current_pos", &[], &[ValType::I32]),
        ("peek_kind", &[ValType::I32], &[ValType::I32]),
        ("peek_text_eq", &[ValType::I32, ValType::I32], &[ValType::I32]),
        ("bump", &[ValType::I32, ValType::I32], &[]),
        ("emit_missing", &[], &[]),
        ("emit_empty", &[], &[]),
        ("start_node", &[ValType::I32, ValType::I32, ValType::I32], &[ValType::I32]),
        ("finish_node", &[], &[]),
        ("precede", &[ValType::I32, ValType::I32], &[ValType::I32]),
        ("checkpoint", &[], &[ValType::I32]),
        ("rollback", &[ValType::I32], &[]),
        ("reshape_events", &[ValType::I32, ValType::I32], &[]),
        ("src_byte", &[ValType::I32], &[ValType::I32]),
        ("src_slice_eq", &[ValType::I32, ValType::I32], &[ValType::I32]),
        ("table_load", &[ValType::I32, ValType::I32], &[ValType::I32]),
        (
            "scan_simd",
            &[ValType::I32, ValType::I32, ValType::I32, ValType::I32, ValType::I32],
            &[ValType::I32],
        ),
        ("lex_mode_get", &[], &[ValType::I32]),
        ("lex_mode_set", &[ValType::I32], &[]),
        ("scan_cache_lookup", &[], &[ValType::I32]),
        ("layout_enter", &[ValType::I32, ValType::I32, ValType::I32], &[ValType::I32]),
        ("layout_check", &[ValType::I32, ValType::I32, ValType::I32], &[ValType::I32]),
        ("layout_exit", &[ValType::I32], &[]),
        ("peek_flag", &[ValType::I32, ValType::I32], &[ValType::I32]),
        ("emit_virtual", &[ValType::I32, ValType::I32, ValType::I32], &[]),
        ("recovery_op", &[ValType::I32, ValType::I32, ValType::I32], &[]),
        ("recovery_contains", &[ValType::I32], &[ValType::I32]),
        ("boundary_hook", &[ValType::I32, ValType::I32], &[]),
        ("emit_diag", &[ValType::I32, ValType::I32], &[]),
    ];

    let mut host_idx: BTreeMap<&'static str, u32> = BTreeMap::new();
    let mut next_type_idx = 0u32;
    let mut next_func_idx = 0u32;
    for &(name, params, results) in host_defs {
        types.ty().function(params.iter().copied(), results.iter().copied());
        imports.import("lignin_host", name, EntityType::Function(next_type_idx));
        host_idx.insert(name, next_func_idx);
        next_type_idx += 1;
        next_func_idx += 1;
    }

    // 2. Declare LIR functions
    let mut lir_func_idx: BTreeMap<String, u32> = BTreeMap::new();
    for f in &lir.functions {
        let params: Vec<ValType> = f.params.iter().copied().map(val_ty).collect();
        let results: Vec<ValType> = f.ret.into_iter().map(val_ty).collect();
        types.ty().function(params, results);
        functions.function(next_type_idx);
        lir_func_idx.insert(f.name.clone(), next_func_idx);
        exports.export(&f.name, ExportKind::Func, next_func_idx);
        next_type_idx += 1;
        next_func_idx += 1;
    }
    let root_fidx = lir_func_idx[&lir.root_func];
    exports.export("parse_root", ExportKind::Func, root_fidx);

    // 3. Memory + read-only sem_fact_tables data segment at offset 1024
    let sem_bytes = encode_sem_fact_tables(lir, compiled);
    let needed_bytes = 1024 + sem_bytes.len();
    let pages = ((needed_bytes + 65535) / 65536).max(1) as u64;
    memories.memory(MemoryType {
        minimum: pages,
        maximum: None,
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

    data.active(0, &ConstExpr::i32_const(1024), sem_bytes);

    // 4. Emit function bodies
    for f in &lir.functions {
        let mut locals: Vec<(u32, ValType)> = f.locals.iter().map(|&t| (1, val_ty(t))).collect();
        // Extra scratch i32 local for loop monotonic-progress check
        let prev_pos_local = (f.params.len() + f.locals.len()) as u32;
        locals.push((1, ValType::I32));
        // Extra scratch i64 local for saturating-sub
        let scratch_i64_a = prev_pos_local + 1;
        let scratch_i64_b = prev_pos_local + 2;
        locals.push((2, ValType::I64));
        let scratch_i32_a = prev_pos_local + 3;
        let scratch_i32_b = prev_pos_local + 4;
        locals.push((2, ValType::I32));

        let mut func = Function::new(locals);

        let mut var_tys: Vec<LirType> = Vec::with_capacity(f.params.len() + f.locals.len());
        var_tys.extend_from_slice(&f.params);
        var_tys.extend_from_slice(&f.locals);

        // Call-depth guard at entry
        func.instruction(&Instruction::Call(host_idx["enter_call"]));
        func.instruction(&Instruction::I32Eqz);
        func.instruction(&Instruction::If(BlockType::Empty));
        emit_default_ret_wasm(&mut func, f.ret);
        func.instruction(&Instruction::End);

        let mut em = WasmEmitter {
            func: &mut func,
            host: &host_idx,
            lir_funcs: &lir_func_idx,
            var_tys: &var_tys,
            ret_ty: f.ret,
            prev_pos_local,
            scratch_i32_a,
            scratch_i32_b,
            scratch_i64_a,
            scratch_i64_b,
            block_depth: 0,
            labels: Vec::new(),
        };
        for stmt in &f.body {
            em.emit_stmt(stmt);
        }
        em.func.instruction(&Instruction::Call(host_idx["exit_call"]));
        emit_default_ret_wasm(em.func, f.ret);
        em.func.instruction(&Instruction::End);

        codes.function(&func);
    }

    module.section(&types);
    module.section(&imports);
    module.section(&functions);
    module.section(&memories);
    module.section(&globals);
    module.section(&exports);
    module.section(&codes);
    module.section(&data);

    Ok(module.finish())
}

fn encode_sem_fact_tables(lir: &LirModule, compiled: Option<&CompiledGrammarIr>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"LGSM\x01\x00\x00\x00");
    let lang = lir.language_name.as_bytes();
    out.extend_from_slice(&(lang.len() as u32).to_le_bytes());
    out.extend_from_slice(lang);
    if let Some(c) = compiled {
        let gh = c.grammar_hash_hex.as_bytes();
        out.extend_from_slice(&(gh.len() as u32).to_le_bytes());
        out.extend_from_slice(gh);
        out.extend_from_slice(&(c.sem_tables.trait_impls.len() as u32).to_le_bytes());
        out.extend_from_slice(&(c.sem_tables.scope_rules.len() as u32).to_le_bytes());
        out.extend_from_slice(&(c.sem_tables.typing_rules.len() as u32).to_le_bytes());
    } else {
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
    }
    out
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
    var_tys: &'a [LirType],
    ret_ty: Option<LirType>,
    prev_pos_local: u32,
    scratch_i32_a: u32,
    scratch_i32_b: u32,
    scratch_i64_a: u32,
    scratch_i64_b: u32,
    block_depth: u32,
    /// Maps LIR label -> absolute `block_depth` at the target `block` (exit)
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
                for s in body {
                    self.emit_stmt(s);
                }
                self.labels.pop();
                self.block_depth -= 1;
                self.func.instruction(&Instruction::End);
            }
            LirStmt::Loop { label, body } => {
                // Outer block is break target for Br(label); inner loop is continue target
                self.func.instruction(&Instruction::Block(BlockType::Empty));
                self.block_depth += 1;
                let break_depth = self.block_depth;
                self.labels.push((*label, break_depth));

                self.func.instruction(&Instruction::Loop(BlockType::Empty));
                self.block_depth += 1;

                // Fuel check
                self.func.instruction(&Instruction::I64Const(1));
                self.func
                    .instruction(&Instruction::Call(self.host["consume_fuel"]));
                self.func.instruction(&Instruction::I32Eqz);
                self.func
                    .instruction(&Instruction::BrIf(self.block_depth - break_depth));

                // Save cursor for monotonic-progress check
                self.func
                    .instruction(&Instruction::Call(self.host["current_pos"]));
                self.func
                    .instruction(&Instruction::LocalSet(self.prev_pos_local));

                for s in body {
                    self.emit_stmt(s);
                }

                // Loop back if cursor advanced
                self.func
                    .instruction(&Instruction::Call(self.host["current_pos"]));
                self.func
                    .instruction(&Instruction::LocalGet(self.prev_pos_local));
                self.func.instruction(&Instruction::I32Ne);
                self.func.instruction(&Instruction::BrIf(0));

                self.block_depth -= 1;
                self.func.instruction(&Instruction::End); // end loop

                self.labels.pop();
                self.block_depth -= 1;
                self.func.instruction(&Instruction::End); // end outer block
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
                for s in then_body {
                    self.emit_stmt(s);
                }
                if !else_body.is_empty() {
                    self.func.instruction(&Instruction::Else);
                    for s in else_body {
                        self.emit_stmt(s);
                    }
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
                // Wrap in outer block so matched arm breaks straight to end
                self.func.instruction(&Instruction::Block(BlockType::Empty));
                self.block_depth += 1;
                let end_depth = self.block_depth;

                for (val, body) in arms {
                    self.func
                        .instruction(&Instruction::LocalGet(self.scratch_i32_a));
                    self.func.instruction(&Instruction::I32Const(*val as i32));
                    self.func.instruction(&Instruction::I32Eq);
                    self.func.instruction(&Instruction::If(BlockType::Empty));
                    self.block_depth += 1;
                    for s in body {
                        self.emit_stmt(s);
                    }
                    self.func
                        .instruction(&Instruction::Br(self.block_depth - end_depth));
                    self.block_depth -= 1;
                    self.func.instruction(&Instruction::End);
                }

                for s in default {
                    self.emit_stmt(s);
                }

                self.block_depth -= 1;
                self.func.instruction(&Instruction::End);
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
                for a in args {
                    self.emit_expr(a);
                }
                self.func
                    .instruction(&Instruction::Call(self.lir_funcs[func_name]));
            }
            LirStmt::Return(val) => {
                if let Some(e) = val {
                    let got = self.emit_expr(e);
                    if let Some(rt) = self.ret_ty {
                        self.coerce(got, rt);
                    }
                }
                self.func
                    .instruction(&Instruction::Call(self.host["exit_call"]));
                if val.is_none() && self.ret_ty.is_some() {
                    emit_default_ret_wasm(self.func, self.ret_ty);
                } else {
                    self.func.instruction(&Instruction::Return);
                }
            }
            LirStmt::Trap(code) => {
                self.func.instruction(&Instruction::I32Const(*code as i32));
                self.func.instruction(&Instruction::Call(self.host["trap"]));
                self.func
                    .instruction(&Instruction::Call(self.host["exit_call"]));
                emit_default_ret_wasm(self.func, self.ret_ty);
            }
            LirStmt::LexModeSet(mode_id) => {
                self.func
                    .instruction(&Instruction::I32Const(*mode_id as i32));
                self.func
                    .instruction(&Instruction::Call(self.host["lex_mode_set"]));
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
                self.func
                    .instruction(&Instruction::I32Const(expected_kind.map_or(-1, |k| k as i32)));
                self.func
                    .instruction(&Instruction::I32Const(*required as i32));
                self.func.instruction(&Instruction::Call(self.host["bump"]));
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
                self.func.instruction(&Instruction::Drop);
            }
            LirStmt::Rollback { checkpoint_local } => {
                self.func
                    .instruction(&Instruction::LocalGet(*checkpoint_local as u32));
                let cty = self.var_tys[*checkpoint_local as usize];
                self.coerce(cty, LirType::U32);
                self.func
                    .instruction(&Instruction::Call(self.host["rollback"]));
            }
            LirStmt::ReshapeEvents { start_local, op_id } => {
                self.func
                    .instruction(&Instruction::LocalGet(*start_local as u32));
                let sty = self.var_tys[*start_local as usize];
                self.coerce(sty, LirType::U32);
                self.func
                    .instruction(&Instruction::I32Const(*op_id as i32));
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
                self.func
                    .instruction(&Instruction::I32Const(close_on_table.map_or(-1, |t| t as i32)));
                self.func
                    .instruction(&Instruction::Call(self.host["layout_check"]));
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
                for a in args {
                    self.emit_expr(a);
                }
                self.func
                    .instruction(&Instruction::Call(self.lir_funcs[func_name]));
                LirType::U32
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_grammar_ir::LirFunction;

    #[test]
    fn emits_valid_wasm_header_and_sem_segment() {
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
    }
}
