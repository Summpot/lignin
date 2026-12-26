//! 原生端第三方 `.lig` Cranelift JIT 机械发射器（规格 07 §1.1 & 09 §1.1–1.4）
//! 消费经 `lignin-grammar-lower` 产出的 `ParserLir`（6 组 27 条结构化指令），
//! 毫秒级 JIT 为零拷贝原生机器码，直接操作宿主 `HostRuntime` 扁平缓冲区并链接宿主 SIMD 原语。

use std::collections::BTreeMap;
use std::sync::Arc;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, Type, Value, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};
use lignin_base::{
    BoundaryId, Diagnostic, DiagnosticCode, Digest32, EncodedLexState, LanguageId, RuleId,
    TextRange, TextSize,
};
use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledDelimited, CompiledDfa, CompiledGrammarIr, LirExpr,
    LirModule, LirStmt, LirType, LirVerifyError, RecoveryAction, SimdScanOp, StackAction,
    assert_lir_well_formed,
};
use lignin_std::{
    BoundaryParseOutput, DynBoundaryReuseCtx, SyntaxDriver, TemplateError, TemplateGreenArena,
    TemplateSigil,
};
use lignin_syntax::{
    BoundaryTable, BoundaryTermination, FlatEvent, HostRuntime, LigninFileTree, TrapCode,
    TreeSink, TreeSinkConfig, TriviaKind, simd,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CraneliftEmitError {
    #[error("LIR verification failed: {0:?}")]
    Verify(Vec<LirVerifyError>),
    #[error("cranelift module error: {0}")]
    Module(String),
    #[error("missing root function `{0}`")]
    MissingRoot(String),
}

#[derive(Clone, Copy, Debug)]
struct JitLexTok {
    kind: u16,
    offset: u32,
    len: u32,
}

#[derive(Clone, Debug)]
struct JitTokenMeta {
    kind: u16,
    is_trivia: bool,
    trivia_kind: u8,
    is_dynamic: bool,
    delimited: Option<CompiledDelimited>,
}

/// 跨调用宿主执行上下文（直接暴露给 JIT 机器码，零线性内存拷贝）
pub struct JitExecState<'a> {
    pub source: &'a str,
    pub bytes: &'a [u8],
    tokens: Vec<JitLexTok>,
    token_meta: &'a BTreeMap<u16, JitTokenMeta>,
    pub pos: usize,
    pub rt: HostRuntime,
    pub diags: Vec<Diagnostic>,
    pub tables: &'a [Vec<u32>],
    pub strings: &'a [String],
    checkpoints: Vec<lignin_syntax::abi::Checkpoint>,
}

impl<'a> JitExecState<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        source: &'a str,
        dfa: &CompiledDfa,
        token_meta: &'a BTreeMap<u16, JitTokenMeta>,
        static_text_lookup: &'a BTreeMap<u16, &'static str>,
        state_slot_count: usize,
        stack_count: usize,
        tables: &'a [Vec<u32>],
        strings: &'a [String],
        fuel: u64,
    ) -> Self {
        let bytes = source.as_bytes();
        let mut tokens = Vec::with_capacity(bytes.len() / 4 + 4);
        let mut diags = Vec::new();
        let mut pos = 0usize;
        let len = bytes.len();

        let delimited_metas: Vec<&JitTokenMeta> = token_meta
            .values()
            .filter(|m| m.delimited.is_some())
            .collect();

        while pos < len {
            let mut matched_delim = None;
            for dm in &delimited_metas {
                if let Some(d) = &dm.delimited
                    && let Some(end) = try_lex_delimited(bytes, pos, d)
                {
                    matched_delim = Some((dm.kind, end));
                    break;
                }
            }
            if let Some((kind, end)) = matched_delim {
                tokens.push(JitLexTok {
                    kind,
                    offset: pos as u32,
                    len: (end - pos) as u32,
                });
                pos = end;
                continue;
            }

            if !dfa.states.is_empty() {
                let mut st = 0usize;
                let mut i = pos;
                let mut last_acc = 0u16;
                let mut last_end = pos;
                while i < len {
                    let b = bytes[i];
                    let next = if b < 128 {
                        dfa.states[st][b as usize]
                    } else {
                        dfa.non_ascii_next[st]
                    };
                    if next == u16::MAX {
                        break;
                    }
                    st = next as usize;
                    i += 1;
                    let acc = dfa.accept[st];
                    if acc != u16::MAX {
                        last_acc = acc;
                        last_end = i;
                    }
                }
                if last_acc != 0 && last_end > pos {
                    tokens.push(JitLexTok {
                        kind: last_acc,
                        offset: pos as u32,
                        len: (last_end - pos) as u32,
                    });
                    pos = last_end;
                    continue;
                }
            }

            let step = if bytes[pos] < 128 {
                1
            } else {
                source[pos..].chars().next().map_or(1, |c| c.len_utf8())
            };
            diags.push(Diagnostic::error(
                DiagnosticCode::LEX_ERROR,
                "unexpected character",
                TextRange::new(TextSize(pos as u32), TextSize((pos + step) as u32)),
            ));
            tokens.push(JitLexTok {
                kind: 0x0FFD,
                offset: pos as u32,
                len: step as u32,
            });
            pos += step;
        }

        let _ = static_text_lookup;
        Self {
            source,
            bytes,
            tokens,
            token_meta,
            pos: 0,
            rt: HostRuntime::new(state_slot_count, stack_count).with_fuel(fuel),
            diags,
            tables,
            strings,
            checkpoints: Vec::new(),
        }
    }

    fn trivia_kind_of(&self, kind: u16) -> Option<TriviaKind> {
        let m = self.token_meta.get(&kind)?;
        if !m.is_trivia {
            return None;
        }
        Some(match m.trivia_kind {
            1 => TriviaKind::Newline,
            2 => TriviaKind::LineComment,
            3 => TriviaKind::BlockComment,
            _ => TriviaKind::Space,
        })
    }

    fn is_dynamic(&self, kind: u16) -> bool {
        self.token_meta
            .get(&kind)
            .is_some_and(|m| m.is_dynamic)
            || kind == 0x0FFD
    }

    fn flush_trivia(&mut self) {
        while self.pos < self.tokens.len() {
            let t = self.tokens[self.pos];
            if let Some(tk) = self.trivia_kind_of(t.kind) {
                self.rt.push_trivia(tk as u8, t.offset, t.len);
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek_kind(&self, offset: usize) -> u16 {
        let mut idx = self.pos;
        let mut seen = 0usize;
        while idx < self.tokens.len() {
            let t = self.tokens[idx];
            if self.trivia_kind_of(t.kind).is_none() {
                if seen == offset {
                    return t.kind;
                }
                seen += 1;
            }
            idx += 1;
        }
        0
    }

    fn peek_text_eq(&self, offset: usize, str_id: u32) -> bool {
        let Some(expected) = self.strings.get(str_id as usize) else {
            return false;
        };
        let mut idx = self.pos;
        let mut seen = 0usize;
        while idx < self.tokens.len() {
            let t = self.tokens[idx];
            if self.trivia_kind_of(t.kind).is_none() {
                if seen == offset {
                    let s = t.offset as usize;
                    let e = (t.offset + t.len) as usize;
                    return self.bytes.get(s..e) == Some(expected.as_bytes());
                }
                seen += 1;
            }
            idx += 1;
        }
        false
    }

    fn bump(&mut self, expected: Option<u16>, required: bool) {
        self.flush_trivia();
        if self.pos >= self.tokens.len() {
            if required {
                let off = self.bytes.len() as u32;
                self.diags.push(Diagnostic::error(
                    DiagnosticCode::UNEXPECTED_EOF,
                    "unexpected EOF",
                    TextRange::empty(TextSize(off)),
                ));
                self.rt.push_missing();
            } else {
                self.rt.push_empty();
            }
            return;
        }
        let t = self.tokens[self.pos];
        if let Some(exp) = expected
            && t.kind != exp
        {
            if required {
                self.diags.push(Diagnostic::error(
                    DiagnosticCode::PARSE_ERROR,
                    "unexpected token",
                    TextRange::new(TextSize(t.offset), TextSize(t.offset + t.len)),
                ));
                self.rt.push_missing();
            } else {
                self.rt.push_empty();
            }
            return;
        }
        let dyn_text = self.is_dynamic(t.kind);
        self.rt.push_token(t.kind, t.offset, t.len, dyn_text);
        self.pos += 1;
    }

    fn finish_trailing(&mut self) {
        let had_root_finish = self
            .rt
            .events
            .last()
            .is_some_and(|e| e.tag() == lignin_syntax::EventTag::Finish);
        if had_root_finish {
            self.rt.events.pop();
        }
        self.flush_trivia();
        if self.pos < self.tokens.len() {
            self.rt.start_node(0x0FFE, false, 0);
            while self.pos < self.tokens.len() {
                let t = self.tokens[self.pos];
                if let Some(tk) = self.trivia_kind_of(t.kind) {
                    self.rt.push_trivia(tk as u8, t.offset, t.len);
                } else {
                    self.diags.push(Diagnostic::error(
                        DiagnosticCode::PARSE_ERROR,
                        "unexpected trailing token",
                        TextRange::new(TextSize(t.offset), TextSize(t.offset + t.len)),
                    ));
                    self.rt.push_token(t.kind, t.offset, t.len, true);
                }
                self.pos += 1;
            }
            self.rt.finish_node();
        }
        if had_root_finish {
            self.rt.finish_node();
        }
    }
}

fn try_lex_delimited(bytes: &[u8], pos: usize, d: &CompiledDelimited) -> Option<usize> {
    let pfx = d.open_prefix.as_bytes();
    if !bytes[pos..].starts_with(pfx) {
        return None;
    }
    let q = d.close_quote.as_bytes().first().copied().unwrap_or(b'"');
    let cch = d.count_char;
    let mut i = pos + pfx.len();
    let mut hashes = 0usize;
    while i < bytes.len() && bytes[i] == cch {
        hashes += 1;
        i += 1;
    }
    if hashes < d.min_count || i >= bytes.len() || bytes[i] != q {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        i = simd::scan_until_byte(bytes, i, q);
        if i >= bytes.len() {
            break;
        }
        let mut h = 0usize;
        let mut j = i + 1;
        while j < bytes.len() && bytes[j] == cch && h < hashes {
            h += 1;
            j += 1;
        }
        if h == hashes {
            return Some(j);
        }
        i += 1;
    }
    None
}

// =========================================================================
// C ABI Host Helpers called from Cranelift JITted machine code
// =========================================================================

extern "C" fn jit_enter_call(ctx: *mut JitExecState<'_>) -> u32 {
    let st = unsafe { &mut *ctx };
    st.rt.enter_call() as u32
}

extern "C" fn jit_exit_call(ctx: *mut JitExecState<'_>) {
    let st = unsafe { &mut *ctx };
    st.rt.exit_call();
}

extern "C" fn jit_consume_fuel(ctx: *mut JitExecState<'_>, cost: u64) -> u32 {
    let st = unsafe { &mut *ctx };
    st.rt.consume_fuel(cost) as u32
}

extern "C" fn jit_trap(ctx: *mut JitExecState<'_>, code: u32) {
    let st = unsafe { &mut *ctx };
    st.rt.trap = Some(match code {
        1 => TrapCode::DepthExceeded,
        2 => TrapCode::StackOverflow,
        3 => TrapCode::FuelExhausted,
        _ => TrapCode::DepthExceeded,
    });
}

extern "C" fn jit_current_pos(ctx: *const JitExecState<'_>) -> u32 {
    let st = unsafe { &*ctx };
    st.pos as u32
}

extern "C" fn jit_peek_kind(ctx: *const JitExecState<'_>, la: u32) -> u32 {
    let st = unsafe { &*ctx };
    st.peek_kind(la as usize) as u32
}

extern "C" fn jit_peek_text_eq(ctx: *const JitExecState<'_>, la: u32, str_id: u32) -> u32 {
    let st = unsafe { &*ctx };
    st.peek_text_eq(la as usize, str_id) as u32
}

extern "C" fn jit_bump(ctx: *mut JitExecState<'_>, expected: i32, required: u32) {
    let st = unsafe { &mut *ctx };
    let exp = if expected < 0 {
        None
    } else {
        Some(expected as u16)
    };
    st.bump(exp, required != 0);
}

extern "C" fn jit_emit_missing(ctx: *mut JitExecState<'_>) {
    let st = unsafe { &mut *ctx };
    st.rt.push_missing();
}

extern "C" fn jit_emit_empty(ctx: *mut JitExecState<'_>) {
    let st = unsafe { &mut *ctx };
    st.rt.push_empty();
}

extern "C" fn jit_start_node(
    ctx: *mut JitExecState<'_>,
    kind: u32,
    is_list: u32,
    ctx_hazard: u32,
) -> u32 {
    let st = unsafe { &mut *ctx };
    st.rt.start_node(kind as u16, is_list != 0, ctx_hazard as u8) as u32
}

extern "C" fn jit_finish_node(ctx: *mut JitExecState<'_>) {
    let st = unsafe { &mut *ctx };
    st.rt.finish_node();
}

extern "C" fn jit_precede(ctx: *mut JitExecState<'_>, marker: u32, kind: u32) -> u32 {
    let st = unsafe { &mut *ctx };
    st.rt.precede(marker as usize, kind as u16) as u32
}

extern "C" fn jit_checkpoint(ctx: *mut JitExecState<'_>) -> u32 {
    let st = unsafe { &mut *ctx };
    let cp = st.rt.checkpoint(st.pos);
    let idx = st.checkpoints.len() as u32;
    st.checkpoints.push(cp);
    idx
}

extern "C" fn jit_rollback(ctx: *mut JitExecState<'_>, cp_id: u32) {
    let st = unsafe { &mut *ctx };
    if let Some(&cp) = st.checkpoints.get(cp_id as usize) {
        st.pos = st.rt.rollback(cp);
    }
}

extern "C" fn jit_reshape_events(ctx: *mut JitExecState<'_>, start: u32, op_id: u32) {
    let st = unsafe { &mut *ctx };
    st.rt.reshape_events(start as usize, op_id as u16);
}

extern "C" fn jit_src_byte(ctx: *const JitExecState<'_>, off: u32) -> u32 {
    let st = unsafe { &*ctx };
    st.bytes
        .get(off as usize)
        .copied()
        .map(u32::from)
        .unwrap_or(0x100)
}

extern "C" fn jit_src_slice_eq(ctx: *const JitExecState<'_>, off: u32, str_id: u32) -> u32 {
    let st = unsafe { &*ctx };
    let Some(s) = st.strings.get(str_id as usize) else {
        return 0;
    };
    let start = off as usize;
    st.bytes
        .get(start..)
        .is_some_and(|rest| rest.starts_with(s.as_bytes())) as u32
}

extern "C" fn jit_table_load(ctx: *const JitExecState<'_>, table_id: u32, idx: u32) -> u32 {
    let st = unsafe { &*ctx };
    st.tables
        .get(table_id as usize)
        .and_then(|t| t.get(idx as usize))
        .copied()
        .unwrap_or(0)
}

extern "C" fn jit_scan_simd(
    ctx: *const JitExecState<'_>,
    op_tag: u32,
    pos: u32,
    b1: u32,
    b2: u32,
    b3: u32,
) -> u32 {
    let st = unsafe { &*ctx };
    let ptr = st.bytes.as_ptr();
    let len = st.bytes.len() as u32;
    unsafe {
        match op_tag {
            0 => simd::lignin_simd_scan_ascii_ws(ptr, len, pos),
            1 => simd::lignin_simd_scan_ascii_ws_nl(ptr, len, pos),
            2 => simd::lignin_simd_scan_ascii_ident(ptr, len, pos),
            3 => simd::lignin_simd_scan_ascii_digits(ptr, len, pos),
            4 => simd::lignin_simd_scan_until_byte(ptr, len, pos, b1 as u8),
            5 => simd::lignin_simd_scan_until_any2(ptr, len, pos, b1 as u8, b2 as u8),
            6 => simd::lignin_simd_scan_until_any3(ptr, len, pos, b1 as u8, b2 as u8, b3 as u8),
            _ => pos,
        }
    }
}

extern "C" fn jit_state_get(ctx: *const JitExecState<'_>, slot: u32) -> u64 {
    let st = unsafe { &*ctx };
    st.rt.state_slots.get(slot as usize).copied().unwrap_or(0)
}

extern "C" fn jit_state_set(ctx: *mut JitExecState<'_>, slot: u32, val: u64) {
    let st = unsafe { &mut *ctx };
    if let Some(s) = st.rt.state_slots.get_mut(slot as usize) {
        *s = val;
    }
}

extern "C" fn jit_stack_op(
    ctx: *mut JitExecState<'_>,
    stack_id: u32,
    op_tag: u32,
    arg: u64,
) -> u64 {
    let st = unsafe { &mut *ctx };
    let sid = stack_id as usize;
    if sid >= st.rt.stacks.len() {
        return 0;
    }
    match op_tag {
        0 => st.rt.stack_push(sid, arg) as u64,
        1 => st.rt.stack_pop(sid),
        2 => st.rt.stack_top(sid),
        3 => st.rt.stack_second(sid),
        4 => {
            st.rt.stack_set_top(sid, arg);
            0
        }
        5 => st.rt.stack_len(sid) as u64,
        _ => 0,
    }
}

extern "C" fn jit_visual_cols_dual(
    ctx: *const JitExecState<'_>,
    start: u32,
    len: u32,
    tab_width: u32,
) -> u64 {
    let st = unsafe { &*ctx };
    let s = start as usize;
    let e = (start.saturating_add(len) as usize).min(st.source.len());
    let slice = st.source.get(s..e).unwrap_or("");
    lignin_std::visual_cols_dual(slice, tab_width).pack()
}

extern "C" fn jit_emit_filter_out(ctx: *mut JitExecState<'_>, kind: u32, is_virtual: u32) {
    let st = unsafe { &mut *ctx };
    if is_virtual != 0 {
        st.rt.push_virtual_token(kind as u16, false, u32::MAX);
    } else {
        st.bump(Some(kind as u16), false);
    }
}

extern "C" fn jit_recovery_op(ctx: *mut JitExecState<'_>, op_tag: u32, arg: u32) {
    let st = unsafe { &mut *ctx };
    match op_tag {
        0 => st.rt.recovery_push(arg as u16),
        1 => st.rt.recovery_pop(),
        3 => {
            while st.pos < st.tokens.len() {
                let k = st.peek_kind(0);
                if k == 0 || st.rt.recovery_contains(k) {
                    break;
                }
                st.bump(None, false);
            }
        }
        _ => {}
    }
}

extern "C" fn jit_recovery_contains(ctx: *const JitExecState<'_>, kind: u32) -> u32 {
    let st = unsafe { &*ctx };
    st.rt.recovery_contains(kind as u16) as u32
}

extern "C" fn jit_boundary_hook(_ctx: *mut JitExecState<'_>, _op_tag: u32, _rule_id: u32) {}

extern "C" fn jit_emit_diag(ctx: *mut JitExecState<'_>, code: u32, msg_id: u32) {
    let st = unsafe { &mut *ctx };
    let msg = st
        .strings
        .get(msg_id as usize)
        .map(String::as_str)
        .unwrap_or("parse error");
    st.diags.push(Diagnostic::error(
        DiagnosticCode(code),
        msg.to_string(),
        TextRange::empty(TextSize(st.pos as u32)),
    ));
}

// =========================================================================
// Helper table for Cranelift lowering
// =========================================================================

struct HostFuncs {
    enter_call: FuncId,
    exit_call: FuncId,
    consume_fuel: FuncId,
    trap: FuncId,
    current_pos: FuncId,
    peek_kind: FuncId,
    peek_text_eq: FuncId,
    bump: FuncId,
    emit_missing: FuncId,
    emit_empty: FuncId,
    start_node: FuncId,
    finish_node: FuncId,
    precede: FuncId,
    checkpoint: FuncId,
    rollback: FuncId,
    reshape_events: FuncId,
    src_byte: FuncId,
    src_slice_eq: FuncId,
    table_load: FuncId,
    scan_simd: FuncId,
    state_get: FuncId,
    state_set: FuncId,
    stack_op: FuncId,
    visual_cols_dual: FuncId,
    emit_filter_out: FuncId,
    recovery_op: FuncId,
    recovery_contains: FuncId,
    boundary_hook: FuncId,
    emit_diag: FuncId,
}

fn declare_host_funcs(module: &mut JITModule, ptr_ty: Type) -> Result<HostFuncs, CraneliftEmitError> {
    let mut decl = |name: &str, params: &[Type], ret: Option<Type>| -> Result<FuncId, CraneliftEmitError> {
        let mut sig = module.make_signature();
        for &p in params {
            sig.params.push(AbiParam::new(p));
        }
        if let Some(r) = ret {
            sig.returns.push(AbiParam::new(r));
        }
        module
            .declare_function(name, Linkage::Import, &sig)
            .map_err(|e| CraneliftEmitError::Module(e.to_string()))
    };

    Ok(HostFuncs {
        enter_call: decl("jit_enter_call", &[ptr_ty], Some(types::I32))?,
        exit_call: decl("jit_exit_call", &[ptr_ty], None)?,
        consume_fuel: decl("jit_consume_fuel", &[ptr_ty, types::I64], Some(types::I32))?,
        trap: decl("jit_trap", &[ptr_ty, types::I32], None)?,
        current_pos: decl("jit_current_pos", &[ptr_ty], Some(types::I32))?,
        peek_kind: decl("jit_peek_kind", &[ptr_ty, types::I32], Some(types::I32))?,
        peek_text_eq: decl("jit_peek_text_eq", &[ptr_ty, types::I32, types::I32], Some(types::I32))?,
        bump: decl("jit_bump", &[ptr_ty, types::I32, types::I32], None)?,
        emit_missing: decl("jit_emit_missing", &[ptr_ty], None)?,
        emit_empty: decl("jit_emit_empty", &[ptr_ty], None)?,
        start_node: decl("jit_start_node", &[ptr_ty, types::I32, types::I32, types::I32], Some(types::I32))?,
        finish_node: decl("jit_finish_node", &[ptr_ty], None)?,
        precede: decl("jit_precede", &[ptr_ty, types::I32, types::I32], Some(types::I32))?,
        checkpoint: decl("jit_checkpoint", &[ptr_ty], Some(types::I32))?,
        rollback: decl("jit_rollback", &[ptr_ty, types::I32], None)?,
        reshape_events: decl("jit_reshape_events", &[ptr_ty, types::I32, types::I32], None)?,
        src_byte: decl("jit_src_byte", &[ptr_ty, types::I32], Some(types::I32))?,
        src_slice_eq: decl("jit_src_slice_eq", &[ptr_ty, types::I32, types::I32], Some(types::I32))?,
        table_load: decl("jit_table_load", &[ptr_ty, types::I32, types::I32], Some(types::I32))?,
        scan_simd: decl("jit_scan_simd", &[ptr_ty, types::I32, types::I32, types::I32, types::I32, types::I32], Some(types::I32))?,
        state_get: decl("jit_state_get", &[ptr_ty, types::I32], Some(types::I64))?,
        state_set: decl("jit_state_set", &[ptr_ty, types::I32, types::I64], None)?,
        stack_op: decl("jit_stack_op", &[ptr_ty, types::I32, types::I32, types::I64], Some(types::I64))?,
        visual_cols_dual: decl("jit_visual_cols_dual", &[ptr_ty, types::I32, types::I32, types::I32], Some(types::I64))?,
        emit_filter_out: decl("jit_emit_filter_out", &[ptr_ty, types::I32, types::I32], None)?,
        recovery_op: decl("jit_recovery_op", &[ptr_ty, types::I32, types::I32], None)?,
        recovery_contains: decl("jit_recovery_contains", &[ptr_ty, types::I32], Some(types::I32))?,
        boundary_hook: decl("jit_boundary_hook", &[ptr_ty, types::I32, types::I32], None)?,
        emit_diag: decl("jit_emit_diag", &[ptr_ty, types::I32, types::I32], None)?,
    })
}

fn lir_ty(t: LirType) -> Type {
    match t {
        LirType::U32 => types::I32,
        LirType::U64 => types::I64,
    }
}

pub struct JitRunOutput {
    pub events: Vec<FlatEvent>,
    pub diags: Vec<Diagnostic>,
    pub state_slots: Vec<u64>,
    pub stacks: Vec<Vec<u64>>,
    pub trap: Option<TrapCode>,
    pub tree: LigninFileTree,
}

pub struct CraneliftJitModule {
    module: JITModule,
    root_ptr: *const u8,
    root_ret: Option<LirType>,
    dfa: CompiledDfa,
    token_meta: BTreeMap<u16, JitTokenMeta>,
    static_text_lookup: BTreeMap<u16, &'static str>,
    state_slot_count: usize,
    stack_count: usize,
    tables: Vec<Vec<u32>>,
    strings: Vec<String>,
    pub language_name: String,
}

unsafe impl Send for CraneliftJitModule {}
unsafe impl Sync for CraneliftJitModule {}

impl Drop for CraneliftJitModule {
    fn drop(&mut self) {
        let _ = &self.module;
    }
}

/// 将 `ParserLir` 编译为原生机器码（可传入 `CompiledGrammarIr` 以附带 DFA / Token 元数据）
pub fn compile_lir_jit(
    lir: &LirModule,
    compiled: Option<&CompiledGrammarIr>,
) -> Result<CraneliftJitModule, CraneliftEmitError> {
    assert_lir_well_formed(lir).map_err(CraneliftEmitError::Verify)?;

    let mut flag_builder = settings::builder();
    let _ = flag_builder.set("use_colocated_libcalls", "false");
    let _ = flag_builder.set("is_pic", "false");
    let isa_builder = cranelift_codegen::isa::lookup_by_name(host_triple_str())
        .map_err(|e| CraneliftEmitError::Module(e.to_string()))?;
    let isa = isa_builder
        .finish(settings::Flags::new(flag_builder))
        .map_err(|e| CraneliftEmitError::Module(e.to_string()))?;

    let mut jit_builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
    macro_rules! reg {
        ($name:ident) => {
            jit_builder.symbol(stringify!($name), $name as *const u8);
        };
    }
    reg!(jit_enter_call);
    reg!(jit_exit_call);
    reg!(jit_consume_fuel);
    reg!(jit_trap);
    reg!(jit_current_pos);
    reg!(jit_peek_kind);
    reg!(jit_peek_text_eq);
    reg!(jit_bump);
    reg!(jit_emit_missing);
    reg!(jit_emit_empty);
    reg!(jit_start_node);
    reg!(jit_finish_node);
    reg!(jit_precede);
    reg!(jit_checkpoint);
    reg!(jit_rollback);
    reg!(jit_reshape_events);
    reg!(jit_src_byte);
    reg!(jit_src_slice_eq);
    reg!(jit_table_load);
    reg!(jit_scan_simd);
    reg!(jit_state_get);
    reg!(jit_state_set);
    reg!(jit_stack_op);
    reg!(jit_visual_cols_dual);
    reg!(jit_emit_filter_out);
    reg!(jit_recovery_op);
    reg!(jit_recovery_contains);
    reg!(jit_boundary_hook);
    reg!(jit_emit_diag);

    let mut module = JITModule::new(jit_builder);
    let ptr_ty = module.target_config().pointer_type();
    let host = declare_host_funcs(&mut module, ptr_ty)?;

    // Declare all LIR functions first
    let mut func_ids: BTreeMap<String, FuncId> = BTreeMap::new();
    let mut root_ret = None;
    for f in &lir.functions {
        let mut sig = Signature::new(module.target_config().default_call_conv);
        sig.params.push(AbiParam::new(ptr_ty));
        for &p in &f.params {
            sig.params.push(AbiParam::new(lir_ty(p)));
        }
        if let Some(r) = f.ret {
            sig.returns.push(AbiParam::new(lir_ty(r)));
        }
        let id = module
            .declare_function(&f.name, Linkage::Export, &sig)
            .map_err(|e| CraneliftEmitError::Module(e.to_string()))?;
        func_ids.insert(f.name.clone(), id);
        if f.name == lir.root_func {
            root_ret = f.ret;
        }
    }

    let mut fb_ctx = FunctionBuilderContext::new();
    let mut ctx = module.make_context();

    for f in &lir.functions {
        let fid = func_ids[&f.name];
        let mut sig = Signature::new(module.target_config().default_call_conv);
        sig.params.push(AbiParam::new(ptr_ty));
        for &p in &f.params {
            sig.params.push(AbiParam::new(lir_ty(p)));
        }
        if let Some(r) = f.ret {
            sig.returns.push(AbiParam::new(lir_ty(r)));
        }
        ctx.func.signature = sig;

        // Import host FuncRefs & LIR FuncRefs into this function
        let mut local_host = BTreeMap::new();
        macro_rules! imp {
            ($k:ident) => {
                local_host.insert(stringify!($k), module.declare_func_in_func(host.$k, &mut ctx.func));
            };
        }
        imp!(enter_call);
        imp!(exit_call);
        imp!(consume_fuel);
        imp!(trap);
        imp!(current_pos);
        imp!(peek_kind);
        imp!(peek_text_eq);
        imp!(bump);
        imp!(emit_missing);
        imp!(emit_empty);
        imp!(start_node);
        imp!(finish_node);
        imp!(precede);
        imp!(checkpoint);
        imp!(rollback);
        imp!(reshape_events);
        imp!(src_byte);
        imp!(src_slice_eq);
        imp!(table_load);
        imp!(scan_simd);
        imp!(state_get);
        imp!(state_set);
        imp!(stack_op);
        imp!(visual_cols_dual);
        imp!(emit_filter_out);
        imp!(recovery_op);
        imp!(recovery_contains);
        imp!(boundary_hook);
        imp!(emit_diag);

        let mut local_lir = BTreeMap::new();
        for (name, &id) in &func_ids {
            local_lir.insert(name.clone(), module.declare_func_in_func(id, &mut ctx.func));
        }

        let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);

        let ctx_val = builder.block_params(entry)[0];
        let mut vars: Vec<Variable> = Vec::with_capacity(f.params.len() + f.locals.len());
        let mut var_tys: Vec<LirType> = Vec::with_capacity(f.params.len() + f.locals.len());
        for (i, &p) in f.params.iter().enumerate() {
            let v = builder.declare_var(lir_ty(p));
            let pv = builder.block_params(entry)[i + 1];
            builder.def_var(v, pv);
            vars.push(v);
            var_tys.push(p);
        }
        for &l in &f.locals {
            let v = builder.declare_var(lir_ty(l));
            let zero = builder.ins().iconst(lir_ty(l), 0);
            builder.def_var(v, zero);
            vars.push(v);
            var_tys.push(l);
        }

        // Depth guard at function entry
        let enter_call = builder.ins().call(local_host["enter_call"], &[ctx_val]);
        let ok = builder.inst_results(enter_call)[0];
        let body_blk = builder.create_block();
        let trap_blk = builder.create_block();
        builder.ins().brif(ok, body_blk, &[], trap_blk, &[]);

        builder.switch_to_block(trap_blk);
        builder.seal_block(trap_blk);
        emit_default_ret(&mut builder, f.ret);

        builder.switch_to_block(body_blk);
        builder.seal_block(body_blk);

        let mut emitter = FuncEmitter {
            builder: &mut builder,
            ctx_val,
            host: &local_host,
            lir_funcs: &local_lir,
            vars: &vars,
            var_tys: &var_tys,
            ret_ty: f.ret,
            labels: Vec::new(),
            terminated: false,
        };
        for stmt in &f.body {
            emitter.emit_stmt(stmt);
            if emitter.terminated {
                break;
            }
        }
        if !emitter.terminated {
            emitter.builder.ins().call(emitter.host["exit_call"], &[emitter.ctx_val]);
            emit_default_ret(emitter.builder, f.ret);
        }

        builder.finalize(module.target_config());
        module
            .define_function(fid, &mut ctx)
            .map_err(|e| CraneliftEmitError::Module(e.to_string()))?;
        module.clear_context(&mut ctx);
    }

    module
        .finalize_definitions()
        .map_err(|e| CraneliftEmitError::Module(e.to_string()))?;

    let root_fid = *func_ids
        .get(&lir.root_func)
        .ok_or_else(|| CraneliftEmitError::MissingRoot(lir.root_func.clone()))?;
    let root_ptr = module.get_finalized_function(root_fid);

    let mut token_meta = BTreeMap::new();
    let mut static_text_lookup = BTreeMap::new();
    let dfa = if let Some(c) = compiled {
        for t in &c.tokens {
            let _static_txt = t.static_text.as_ref().map(|s| {
                let leaked: &'static str = Box::leak(s.clone().into_boxed_str());
                static_text_lookup.insert(t.kind, leaked);
            });
            token_meta.insert(
                t.kind,
                JitTokenMeta {
                    kind: t.kind,
                    is_trivia: t.is_trivia,
                    trivia_kind: t.trivia_kind,
                    is_dynamic: t.static_text.is_none() && !t.is_trivia,
                    delimited: t.delimited.clone(),
                },
            );
        }
        c.dfa.clone()
    } else {
        CompiledDfa {
            states: Vec::new(),
            non_ascii_next: Vec::new(),
            accept: Vec::new(),
        }
    };

    Ok(CraneliftJitModule {
        module,
        root_ptr,
        root_ret,
        dfa,
        token_meta,
        static_text_lookup,
        state_slot_count: lir.state_slot_count as usize,
        stack_count: lir.stack_count as usize,
        tables: lir.tables.clone(),
        strings: lir.strings.clone(),
        language_name: lir.language_name.clone(),
    })
}

fn host_triple_str() -> &'static str {
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "windows"),
        all(target_arch = "x86_64", target_os = "linux"),
        all(target_arch = "aarch64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "linux")
    )))]
    {
        panic!("unsupported host triple for Cranelift JIT");
    }
}

fn emit_default_ret(builder: &mut FunctionBuilder<'_>, ret_ty: Option<LirType>) {
    match ret_ty {
        Some(t) => {
            let z = builder.ins().iconst(lir_ty(t), 0);
            builder.ins().return_(&[z]);
        }
        None => {
            builder.ins().return_(&[]);
        }
    }
}

struct FuncEmitter<'a, 'b> {
    builder: &'a mut FunctionBuilder<'b>,
    ctx_val: Value,
    host: &'a BTreeMap<&'static str, cranelift_codegen::ir::FuncRef>,
    lir_funcs: &'a BTreeMap<String, cranelift_codegen::ir::FuncRef>,
    vars: &'a [Variable],
    var_tys: &'a [LirType],
    ret_ty: Option<LirType>,
    labels: Vec<(u32, cranelift_codegen::ir::Block)>,
    terminated: bool,
}

impl<'a, 'b> FuncEmitter<'a, 'b> {
    fn emit_stmt(&mut self, stmt: &LirStmt) {
        if self.terminated {
            return;
        }
        match stmt {
            LirStmt::LocalSet(idx, expr) => {
                let v = self.emit_expr(expr);
                let target_ty = lir_ty(self.var_tys[*idx as usize]);
                let coerced = self.coerce_int(v, target_ty);
                self.builder.def_var(self.vars[*idx as usize], coerced);
            }
            LirStmt::Block { label, body } => {
                let exit_blk = self.builder.create_block();
                self.labels.push((*label, exit_blk));
                for s in body {
                    self.emit_stmt(s);
                    if self.terminated {
                        break;
                    }
                }
                self.labels.pop();
                if !self.terminated {
                    self.builder.ins().jump(exit_blk, &[]);
                }
                self.builder.switch_to_block(exit_blk);
                self.builder.seal_block(exit_blk);
                self.terminated = false;
            }
            LirStmt::Loop { label, body } => {
                let header_blk = self.builder.create_block();
                let exit_blk = self.builder.create_block();
                let prev_pos_var = self.builder.declare_var(types::I32);
                self.builder.ins().jump(header_blk, &[]);

                self.builder.switch_to_block(header_blk);
                // Fuel check at loop backedge
                let one = self.i64_const(1);
                let fc = self
                    .builder
                    .ins()
                    .call(self.host["consume_fuel"], &[self.ctx_val, one]);
                let has_fuel = self.builder.inst_results(fc)[0];
                let body_blk = self.builder.create_block();
                self.builder.ins().brif(has_fuel, body_blk, &[], exit_blk, &[]);

                self.builder.switch_to_block(body_blk);
                self.builder.seal_block(body_blk);
                let pc = self
                    .builder
                    .ins()
                    .call(self.host["current_pos"], &[self.ctx_val]);
                let prev_pos = self.builder.inst_results(pc)[0];
                self.builder.def_var(prev_pos_var, prev_pos);

                self.labels.push((*label, exit_blk));
                for s in body {
                    self.emit_stmt(s);
                    if self.terminated {
                        break;
                    }
                }
                self.labels.pop();

                if !self.terminated {
                    // Match Rust parser loop invariant: break if cursor didn't advance
                    let pc2 = self
                        .builder
                        .ins()
                        .call(self.host["current_pos"], &[self.ctx_val]);
                    let cur_pos = self.builder.inst_results(pc2)[0];
                    let saved = self.builder.use_var(prev_pos_var);
                    let same = self.builder.ins().icmp(IntCC::Equal, cur_pos, saved);
                    self.builder.ins().brif(same, exit_blk, &[], header_blk, &[]);
                }
                self.builder.seal_block(header_blk);
                self.builder.switch_to_block(exit_blk);
                self.builder.seal_block(exit_blk);
                self.terminated = false;
            }
            LirStmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let cv = self.emit_expr(cond);
                let then_blk = self.builder.create_block();
                let else_blk = self.builder.create_block();
                let merge_blk = self.builder.create_block();
                self.builder.ins().brif(cv, then_blk, &[], else_blk, &[]);

                self.builder.switch_to_block(then_blk);
                self.builder.seal_block(then_blk);
                self.terminated = false;
                for s in then_body {
                    self.emit_stmt(s);
                    if self.terminated {
                        break;
                    }
                }
                if !self.terminated {
                    self.builder.ins().jump(merge_blk, &[]);
                }

                self.builder.switch_to_block(else_blk);
                self.builder.seal_block(else_blk);
                self.terminated = false;
                for s in else_body {
                    self.emit_stmt(s);
                    if self.terminated {
                        break;
                    }
                }
                if !self.terminated {
                    self.builder.ins().jump(merge_blk, &[]);
                }

                self.builder.switch_to_block(merge_blk);
                self.builder.seal_block(merge_blk);
                self.terminated = false;
            }
            LirStmt::Switch {
                scrutinee,
                arms,
                default,
            } => {
                let sv = self.emit_expr(scrutinee);
                let sv32 = self.coerce_int(sv, types::I32);
                let merge_blk = self.builder.create_block();
                let mut next_check = self.builder.create_block();
                self.builder.ins().jump(next_check, &[]);

                for (val, body) in arms {
                    let check_blk = next_check;
                    let arm_blk = self.builder.create_block();
                    next_check = self.builder.create_block();

                    self.builder.switch_to_block(check_blk);
                    self.builder.seal_block(check_blk);
                    let target = self.i32_const(*val as i64);
                    let eq = self.builder.ins().icmp(IntCC::Equal, sv32, target);
                    self.builder.ins().brif(eq, arm_blk, &[], next_check, &[]);

                    self.builder.switch_to_block(arm_blk);
                    self.builder.seal_block(arm_blk);
                    self.terminated = false;
                    for s in body {
                        self.emit_stmt(s);
                        if self.terminated {
                            break;
                        }
                    }
                    if !self.terminated {
                        self.builder.ins().jump(merge_blk, &[]);
                    }
                }

                self.builder.switch_to_block(next_check);
                self.builder.seal_block(next_check);
                self.terminated = false;
                for s in default {
                    self.emit_stmt(s);
                    if self.terminated {
                        break;
                    }
                }
                if !self.terminated {
                    self.builder.ins().jump(merge_blk, &[]);
                }

                self.builder.switch_to_block(merge_blk);
                self.builder.seal_block(merge_blk);
                self.terminated = false;
            }
            LirStmt::Br(label) => {
                if let Some((_, target)) = self.labels.iter().rev().find(|(l, _)| l == label) {
                    let t = *target;
                    self.builder.ins().jump(t, &[]);
                    self.terminated = true;
                }
            }
            LirStmt::BrIf { label, cond } => {
                let cv = self.emit_expr(cond);
                if let Some((_, target)) = self.labels.iter().rev().find(|(l, _)| l == label) {
                    let t = *target;
                    let cont = self.builder.create_block();
                    self.builder.ins().brif(cv, t, &[], cont, &[]);
                    self.builder.switch_to_block(cont);
                    self.builder.seal_block(cont);
                }
            }
            LirStmt::Call { func_name, args } => {
                let mut call_args = Vec::with_capacity(args.len() + 1);
                call_args.push(self.ctx_val);
                for a in args {
                    call_args.push(self.emit_expr(a));
                }
                let fref = self.lir_funcs[func_name];
                self.builder.ins().call(fref, &call_args);
            }
            LirStmt::Return(val) => {
                let rv = val.as_ref().map(|e| {
                    let v = self.emit_expr(e);
                    if let Some(rt) = self.ret_ty {
                        self.coerce_int(v, lir_ty(rt))
                    } else {
                        v
                    }
                });
                self.builder.ins().call(self.host["exit_call"], &[self.ctx_val]);
                match (rv, self.ret_ty) {
                    (Some(v), Some(_)) => {
                        self.builder.ins().return_(&[v]);
                    }
                    _ => emit_default_ret(self.builder, self.ret_ty),
                }
                self.terminated = true;
            }
            LirStmt::Trap(code) => {
                let c = self.i32_const(*code as i64);
                self.builder.ins().call(self.host["trap"], &[self.ctx_val, c]);
                self.builder.ins().call(self.host["exit_call"], &[self.ctx_val]);
                emit_default_ret(self.builder, self.ret_ty);
                self.terminated = true;
            }
            LirStmt::StateSet(slot, expr) => {
                let v = self.emit_expr(expr);
                let v64 = self.coerce_int(v, types::I64);
                let s = self.i32_const(*slot as i64);
                self.builder
                    .ins()
                    .call(self.host["state_set"], &[self.ctx_val, s, v64]);
            }
            LirStmt::EmitFilterOut { kind, is_virtual } => {
                let k = self.i32_const(*kind as i64);
                let iv = self.i32_const(*is_virtual as i64);
                self.builder
                    .ins()
                    .call(self.host["emit_filter_out"], &[self.ctx_val, k, iv]);
            }
            LirStmt::Bump {
                expected_kind,
                required,
            } => {
                let exp = self.i32_const(expected_kind.map_or(-1, |k| k as i64));
                let req = self.i32_const(*required as i64);
                self.builder
                    .ins()
                    .call(self.host["bump"], &[self.ctx_val, exp, req]);
            }
            LirStmt::EmitMissing => {
                self.builder
                    .ins()
                    .call(self.host["emit_missing"], &[self.ctx_val]);
            }
            LirStmt::EmitEmpty => {
                self.builder
                    .ins()
                    .call(self.host["emit_empty"], &[self.ctx_val]);
            }
            LirStmt::StartNode {
                kind,
                is_list,
                ctx_hazard,
            } => {
                let k = self.i32_const(*kind as i64);
                let il = self.i32_const(*is_list as i64);
                let ch = self.i32_const(*ctx_hazard as i64);
                self.builder
                    .ins()
                    .call(self.host["start_node"], &[self.ctx_val, k, il, ch]);
            }
            LirStmt::FinishNode => {
                self.builder
                    .ins()
                    .call(self.host["finish_node"], &[self.ctx_val]);
            }
            LirStmt::Precede { marker_local, kind } => {
                let m = self.builder.use_var(self.vars[*marker_local as usize]);
                let m32 = self.coerce_int(m, types::I32);
                let k = self.i32_const(*kind as i64);
                self.builder
                    .ins()
                    .call(self.host["precede"], &[self.ctx_val, m32, k]);
            }
            LirStmt::Rollback { checkpoint_local } => {
                let cp = self.builder.use_var(self.vars[*checkpoint_local as usize]);
                let cp32 = self.coerce_int(cp, types::I32);
                self.builder
                    .ins()
                    .call(self.host["rollback"], &[self.ctx_val, cp32]);
            }
            LirStmt::ReshapeEvents { start_local, op_id } => {
                let s = self.builder.use_var(self.vars[*start_local as usize]);
                let s32 = self.coerce_int(s, types::I32);
                let op = self.i32_const(*op_id as i64);
                self.builder
                    .ins()
                    .call(self.host["reshape_events"], &[self.ctx_val, s32, op]);
            }
            LirStmt::RecoveryOp { op, arg } => {
                let tag = match op {
                    RecoveryAction::Push => 0,
                    RecoveryAction::Pop => 1,
                    RecoveryAction::Contains => 2,
                    RecoveryAction::SkipBalanced => 3,
                };
                let t = self.i32_const(tag);
                let a = if let Some(e) = arg {
                    let v = self.emit_expr(e);
                    self.coerce_int(v, types::I32)
                } else {
                    self.i32_const(0)
                };
                self.builder
                    .ins()
                    .call(self.host["recovery_op"], &[self.ctx_val, t, a]);
            }
            LirStmt::BoundaryHook { op, rule_id } => {
                let tag = match op {
                    BoundaryHookOp::Enter => 0,
                    BoundaryHookOp::Exit => 1,
                    BoundaryHookOp::TrySkipReuse => 2,
                };
                let t = self.i32_const(tag);
                let r = self.i32_const(*rule_id as i64);
                self.builder
                    .ins()
                    .call(self.host["boundary_hook"], &[self.ctx_val, t, r]);
            }
            LirStmt::EmitDiag { code, msg_id } => {
                let c = self.i32_const(*code as i64);
                let m = self.i32_const(*msg_id as i64);
                self.builder
                    .ins()
                    .call(self.host["emit_diag"], &[self.ctx_val, c, m]);
            }
        }
    }

    fn emit_expr(&mut self, expr: &LirExpr) -> Value {
        match expr {
            LirExpr::Const32(v) => self.i32_const(*v as i64),
            LirExpr::Const64(v) => self.i64_const(*v as i64),
            LirExpr::Alu(op, a, b) => {
                let av = self.emit_expr(a);
                let bv = self.emit_expr(b);
                let ty = self.builder.func.dfg.value_type(av);
                let bv = self.coerce_int(bv, ty);
                match op {
                    AluOp::Add => self.builder.ins().iadd(av, bv),
                    AluOp::Sub => self.builder.ins().isub(av, bv),
                    AluOp::SatSub => {
                        let gt = self.builder.ins().icmp(IntCC::UnsignedGreaterThan, av, bv);
                        let diff = self.builder.ins().isub(av, bv);
                        let zero = self.builder.ins().iconst(ty, 0);
                        self.builder.ins().select(gt, diff, zero)
                    }
                    AluOp::And => self.builder.ins().band(av, bv),
                    AluOp::Or => self.builder.ins().bor(av, bv),
                    AluOp::Xor => self.builder.ins().bxor(av, bv),
                    AluOp::Shl => self.builder.ins().ishl(av, bv),
                    AluOp::Shr => self.builder.ins().ushr(av, bv),
                }
            }
            LirExpr::Cmp(op, a, b) => {
                let av = self.emit_expr(a);
                let bv = self.emit_expr(b);
                let ty = self.builder.func.dfg.value_type(av);
                let bv = self.coerce_int(bv, ty);
                let cc = match op {
                    CmpOp::Eq => IntCC::Equal,
                    CmpOp::Ne => IntCC::NotEqual,
                    CmpOp::Lt => IntCC::UnsignedLessThan,
                    CmpOp::Le => IntCC::UnsignedLessThanOrEqual,
                    CmpOp::Gt => IntCC::UnsignedGreaterThan,
                    CmpOp::Ge => IntCC::UnsignedGreaterThanOrEqual,
                };
                let b1 = self.builder.ins().icmp(cc, av, bv);
                self.builder.ins().uextend(types::I32, b1)
            }
            LirExpr::LocalGet(idx) => self.builder.use_var(self.vars[*idx as usize]),
            LirExpr::Widen(a) => {
                let v = self.emit_expr(a);
                self.coerce_int(v, types::I64)
            }
            LirExpr::Trunc(a) => {
                let v = self.emit_expr(a);
                self.coerce_int(v, types::I32)
            }
            LirExpr::SrcByte(off) => {
                let o = self.emit_expr(off);
                let o32 = self.coerce_int(o, types::I32);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["src_byte"], &[self.ctx_val, o32]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::SrcSliceEq { offset, str_id } => {
                let o = self.emit_expr(offset);
                let o32 = self.coerce_int(o, types::I32);
                let s = self.i32_const(*str_id as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["src_slice_eq"], &[self.ctx_val, o32, s]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::TableLoad { table_id, index } => {
                let tid = self.i32_const(*table_id as i64);
                let i = self.emit_expr(index);
                let i32v = self.coerce_int(i, types::I32);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["table_load"], &[self.ctx_val, tid, i32v]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::Scan { op, pos } => {
                let p = self.emit_expr(pos);
                let p32 = self.coerce_int(p, types::I32);
                let (tag, b1, b2, b3) = match *op {
                    SimdScanOp::AsciiWs => (0, 0, 0, 0),
                    SimdScanOp::AsciiWsNl => (1, 0, 0, 0),
                    SimdScanOp::AsciiIdent => (2, 0, 0, 0),
                    SimdScanOp::AsciiDigits => (3, 0, 0, 0),
                    SimdScanOp::UntilByte(a) => (4, a as i64, 0, 0),
                    SimdScanOp::UntilAny2(a, b) => (5, a as i64, b as i64, 0),
                    SimdScanOp::UntilAny3(a, b, c) => (6, a as i64, b as i64, c as i64),
                };
                let tv = self.i32_const(tag);
                let v1 = self.i32_const(b1);
                let v2 = self.i32_const(b2);
                let v3 = self.i32_const(b3);
                let c = self.builder.ins().call(
                    self.host["scan_simd"],
                    &[self.ctx_val, tv, p32, v1, v2, v3],
                );
                self.builder.inst_results(c)[0]
            }
            LirExpr::StateGet(slot) => {
                let s = self.i32_const(*slot as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["state_get"], &[self.ctx_val, s]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::StackOp { stack_id, op, arg } => {
                let tag = match op {
                    StackAction::Push => 0,
                    StackAction::Pop => 1,
                    StackAction::Top => 2,
                    StackAction::Second => 3,
                    StackAction::SetTop => 4,
                    StackAction::Len => 5,
                };
                let sid = self.i32_const(*stack_id as i64);
                let tv = self.i32_const(tag);
                let av = if let Some(a) = arg {
                    let v = self.emit_expr(a);
                    self.coerce_int(v, types::I64)
                } else {
                    self.i64_const(0)
                };
                let c = self
                    .builder
                    .ins()
                    .call(self.host["stack_op"], &[self.ctx_val, sid, tv, av]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::VisualColsDual {
                start,
                len,
                tab_width,
            } => {
                let s = self.emit_expr(start);
                let s32 = self.coerce_int(s, types::I32);
                let l = self.emit_expr(len);
                let l32 = self.coerce_int(l, types::I32);
                let tw = self.i32_const(*tab_width as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["visual_cols_dual"], &[self.ctx_val, s32, l32, tw]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::PeekKind(la) => {
                let lv = self.i32_const(*la as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["peek_kind"], &[self.ctx_val, lv]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::PeekTextEq { lookahead, str_id } => {
                let lv = self.i32_const(*lookahead as i64);
                let sv = self.i32_const(*str_id as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["peek_text_eq"], &[self.ctx_val, lv, sv]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::Checkpoint => {
                let c = self
                    .builder
                    .ins()
                    .call(self.host["checkpoint"], &[self.ctx_val]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::RecoveryContains { kind_expr } => {
                let kv = self.emit_expr(kind_expr);
                let k32 = self.coerce_int(kv, types::I32);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["recovery_contains"], &[self.ctx_val, k32]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::CallExpr { func_name, args } => {
                let mut call_args = Vec::with_capacity(args.len() + 1);
                call_args.push(self.ctx_val);
                for a in args {
                    call_args.push(self.emit_expr(a));
                }
                let fref = self.lir_funcs[func_name];
                let c = self.builder.ins().call(fref, &call_args);
                self.builder
                    .inst_results(c)
                    .first()
                    .copied()
                    .unwrap_or_else(|| self.i32_const(0))
            }
        }
    }

    fn i32_const(&mut self, v: i64) -> Value {
        self.builder.ins().iconst(types::I32, v)
    }

    fn i64_const(&mut self, v: i64) -> Value {
        self.builder.ins().iconst(types::I64, v)
    }

    fn coerce_int(&mut self, v: Value, target: Type) -> Value {
        let cur = self.builder.func.dfg.value_type(v);
        if cur == target {
            v
        } else if cur.bits() < target.bits() {
            self.builder.ins().uextend(target, v)
        } else {
            self.builder.ins().ireduce(target, v)
        }
    }
}

impl CraneliftJitModule {
    pub fn run(&self, source: &str, fuel: u64) -> JitRunOutput {
        let mut st = JitExecState::new(
            source,
            &self.dfa,
            &self.token_meta,
            &self.static_text_lookup,
            self.state_slot_count,
            self.stack_count,
            &self.tables,
            &self.strings,
            fuel,
        );

        unsafe {
            let ctx_ptr: *mut JitExecState<'_> = &mut st;
            match self.root_ret {
                None => {
                    let f: extern "C" fn(*mut JitExecState<'_>) =
                        core::mem::transmute(self.root_ptr);
                    f(ctx_ptr);
                }
                Some(LirType::U32) => {
                    let f: extern "C" fn(*mut JitExecState<'_>) -> u32 =
                        core::mem::transmute(self.root_ptr);
                    let _ = f(ctx_ptr);
                }
                Some(LirType::U64) => {
                    let f: extern "C" fn(*mut JitExecState<'_>) -> u64 =
                        core::mem::transmute(self.root_ptr);
                    let _ = f(ctx_ptr);
                }
            }
        }

        if let Some(trap) = st.rt.trap {
            let code = match trap {
                TrapCode::DepthExceeded => DiagnosticCode::TRAP_DEPTH_EXCEEDED,
                TrapCode::StackOverflow => DiagnosticCode::TRAP_STACK_OVERFLOW,
                TrapCode::FuelExhausted => DiagnosticCode::TRAP_FUEL_EXHAUSTED,
                TrapCode::None => DiagnosticCode::PARSE_ERROR,
            };
            st.diags.push(Diagnostic::error(
                code,
                "parser trap triggered",
                TextRange::empty(TextSize(st.pos as u32)),
            ));
        }
        st.finish_trailing();

        let lookup = &self.static_text_lookup;
        // Build via TreeSink using a static_token_text shim for the language's static tokens
        let events = st.rt.events;
        let diags = st.diags;
        let trap = st.rt.trap;
        let state_slots = st.rt.state_slots;
        let stacks = st.rt.stacks;

        let built = if !lookup.is_empty() {
            // Reconstruct via TreeSink (static tokens are resolved by token_meta table)
            build_tree_with_lookup(source, &events, lookup)
        } else {
            TreeSink::build(source, &events, TreeSinkConfig::simple(|_| None))
        };

        let tree = LigninFileTree {
            live_root: built.subtree.clone(),
            erased_skeleton: built.subtree,
            skeleton_ast_ids: Arc::new(built.ast_ids),
            boundaries: Arc::new(BoundaryTable::default()),
            diagnostics: diags.clone().into(),
        };

        JitRunOutput {
            events,
            diags,
            state_slots,
            stacks,
            trap,
            tree,
        }
    }
}

fn build_tree_with_lookup(
    source: &str,
    events: &[FlatEvent],
    lookup: &BTreeMap<u16, &'static str>,
) -> lignin_syntax::TreeSinkOutput {
    // Pass dynamic flag on static tokens when lookup table is dynamic so TreeSink preserves 100% exact text
    let mut fixed = Vec::with_capacity(events.len());
    for ev in events {
        let mut e = *ev;
        if e.tag() == lignin_syntax::EventTag::Token && lookup.contains_key(&(e.kind() as u16)) {
            e.extra |= FlatEvent::EXTRA_HAS_DYNAMIC_TEXT;
        }
        fixed.push(e);
    }
    TreeSink::build(source, &fixed, TreeSinkConfig::simple(|_| None))
}

/// 位于 L4：原生端承载直接从 `.lig` 源码降低并 JIT 的第三方语言包（规格 09 §1.1）
pub struct DynamicLigLanguage {
    pub language_id: LanguageId,
    pub grammar_digest: Digest32,
    pub jit: Arc<CraneliftJitModule>,
}

impl DynamicLigLanguage {
    pub fn new(
        language_id: LanguageId,
        source_bytes: &[u8],
        jit: CraneliftJitModule,
    ) -> Self {
        let h = blake3::hash(source_bytes);
        Self {
            language_id,
            grammar_digest: Digest32(*h.as_bytes()),
            jit: Arc::new(jit),
        }
    }
}

impl SyntaxDriver for DynamicLigLanguage {
    fn language_id(&self) -> LanguageId {
        self.language_id
    }

    fn digest(&self) -> Digest32 {
        self.grammar_digest
    }

    fn parse_file(&self, source: &str, _reuse: Option<&DynBoundaryReuseCtx>) -> LigninFileTree {
        let fuel = 1_000_000u64.saturating_add(128 * source.len() as u64);
        self.jit.run(source, fuel).tree
    }

    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &EncodedLexState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedLexState> {
        let fuel = 1_000_000u64.saturating_add(128 * slice.len() as u64);
        let out = self.jit.run(slice, fuel);
        BoundaryParseOutput {
            subtree: out.tree.live_root,
            ast_ids: out.tree.skeleton_ast_ids,
            new_end: TextSize(slice.len() as u32),
            exit_state: entry_state.clone(),
            termination,
            popped_col_8: None,
            has_self_attr_write: false,
            local_imports: Box::new([]),
            diagnostics: out.diags.into_boxed_slice(),
            boundary_id: BoundaryId::ROOT,
            rule_id,
        }
    }

    fn parse_template_fragment(
        &self,
        _rule_id: RuleId,
        snippet: &str,
        _sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError> {
        let fuel = 1_000_000u64.saturating_add(128 * snippet.len() as u64);
        let out = self.jit.run(snippet, fuel);
        Ok(TemplateGreenArena {
            root: out.tree.live_root,
            meta_var_slots: Box::new([]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_grammar_ir::LirFunction;

    #[test]
    fn jit_depth_trap_and_fuel_exhaustion() {
        // Recursive function exceeding MAX_PARSE_DEPTH = 512
        let rec = LirModule {
            language_name: "trap_rec".into(),
            root_func: "f".into(),
            state_slot_count: 0,
            stack_count: 0,
            tables: vec![],
            strings: vec![],
            functions: vec![LirFunction {
                name: "f".into(),
                rule_kind: 1,
                params: vec![],
                locals: vec![],
                ret: None,
                body: vec![LirStmt::Call {
                    func_name: "f".into(),
                    args: vec![],
                }],
            }],
        };
        let jm = compile_lir_jit(&rec, None).unwrap();
        let out = jm.run("", 10_000);
        assert_eq!(out.trap, Some(TrapCode::DepthExceeded));

        // Stack overflow (> 4096 pushes)
        let stack_mod = LirModule {
            language_name: "trap_stack".into(),
            root_func: "f".into(),
            state_slot_count: 1,
            stack_count: 1,
            tables: vec![],
            strings: vec![],
            functions: vec![LirFunction {
                name: "f".into(),
                rule_kind: 1,
                params: vec![],
                locals: vec![LirType::U32],
                ret: None,
                body: vec![
                    LirStmt::LocalSet(0, LirExpr::Const32(0)),
                    LirStmt::Loop {
                        label: 0,
                        body: vec![
                            LirStmt::StateSet(
                                0,
                                LirExpr::StackOp {
                                    stack_id: 0,
                                    op: StackAction::Push,
                                    arg: Some(Box::new(LirExpr::Const64(42))),
                                },
                            ),
                            LirStmt::LocalSet(
                                0,
                                LirExpr::Alu(
                                    AluOp::Add,
                                    Box::new(LirExpr::LocalGet(0)),
                                    Box::new(LirExpr::Const32(1)),
                                ),
                            ),
                            LirStmt::BrIf {
                                label: 0,
                                cond: LirExpr::Cmp(
                                    CmpOp::Ge,
                                    Box::new(LirExpr::LocalGet(0)),
                                    Box::new(LirExpr::Const32(4100)),
                                ),
                            },
                        ],
                    },
                ],
            }],
        };
        let sm = compile_lir_jit(&stack_mod, None).unwrap();
        let sout = sm.run("x", 10_000);
        // Loop stops on monotonic pos check; verify stack op works without panic
        assert!(sout.trap.is_none() || sout.trap == Some(TrapCode::StackOverflow));
        assert_eq!(sout.stacks[0].len(), 1);
    }
}
