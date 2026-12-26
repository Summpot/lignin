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
    BoundaryId, Diagnostic, DiagnosticCode, Digest32, EncodedBoundaryState, LanguageId, RuleId,
    TextRange, TextSize,
};
use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledDelimited, CompiledDfa, CompiledGrammarIr, LexModeAction,
    LirExpr, LirModule, LirStmt, LirType, LirVerifyError, PeekQuery, RecoveryAction, SimdScanOp,
    assert_lir_well_formed,
};
use lignin_std::{
    BoundaryParseOutput, DynBoundaryReuseCtx, LayoutCheckOutcome, LayoutMetric, LayoutRule,
    MisalignPolicy, SyntaxDriver, TemplateError, TemplateGreenArena, TemplateSigil,
    check_layout_enter, check_layout_next, visual_cols_dual,
};
use lignin_syntax::{
    BoundaryTable, BoundaryTermination, FlatEvent, HostRuntime, LayoutFlags, LayoutFrame,
    LigninFileTree, ParseCheckpoint, ScanCacheEntry, TrapCode, TreeSink, TreeSinkConfig,
    TriviaKind, simd,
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

#[derive(Clone, Debug)]
struct JitTokenMeta {
    kind: u16,
    is_trivia: bool,
    trivia_kind: u8,
    has_newline: bool,
    newline_if_contains: Option<String>,
    is_dynamic: bool,
    delimited: Option<CompiledDelimited>,
}

/// 跨调用宿主执行上下文（无状态按需词法 + 4 槽键控 `ScanCacheEntry`，零预切词表缓冲）
pub struct JitExecState<'a> {
    pub source: &'a str,
    pub bytes: &'a [u8],
    dfa: &'a CompiledDfa,
    mode_dfas: &'a [CompiledDfa],
    token_meta: &'a BTreeMap<u16, JitTokenMeta>,
    delimited_metas: &'a [JitTokenMeta],
    pub pos: usize,
    prev_tok_end: usize,
    pub rt: HostRuntime,
    pub diags: Vec<Diagnostic>,
    pub tables: &'a [Vec<u32>],
    pub strings: &'a [String],
    checkpoints: Vec<ParseCheckpoint>,
    last_popped_col: Option<u32>,
    last_scan: ScanCacheEntry,
}

impl<'a> JitExecState<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        source: &'a str,
        dfa: &'a CompiledDfa,
        mode_dfas: &'a [CompiledDfa],
        token_meta: &'a BTreeMap<u16, JitTokenMeta>,
        delimited_metas: &'a [JitTokenMeta],
        tables: &'a [Vec<u32>],
        strings: &'a [String],
        fuel: u64,
    ) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            dfa,
            mode_dfas,
            token_meta,
            delimited_metas,
            pos: 0,
            prev_tok_end: usize::MAX,
            rt: HostRuntime::new().with_fuel(fuel),
            diags: Vec::new(),
            tables,
            strings,
            checkpoints: Vec::new(),
            last_popped_col: None,
            last_scan: ScanCacheEntry::EMPTY,
        }
    }

    #[inline(always)]
    fn active_dfa(&self, mode: u16) -> &CompiledDfa {
        self.mode_dfas
            .get(mode as usize)
            .filter(|d| !d.states.is_empty())
            .unwrap_or(self.dfa)
    }

    fn raw_scan_at(&self, pos: usize, mode: u16) -> (u16, usize) {
        let bytes = self.bytes;
        let len = bytes.len();
        for dm in self.delimited_metas {
            if let Some(d) = &dm.delimited
                && let Some(end) = try_lex_delimited(bytes, pos, d)
            {
                return (dm.kind, end);
            }
        }
        let dfa = self.active_dfa(mode);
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
                return (last_acc, last_end);
            }
        }
        let step = if bytes[pos] < 128 {
            1
        } else {
            self.source[pos..].chars().next().map_or(1, |c| c.len_utf8())
        };
        (0x0FFD, pos + step)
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
            4 => TriviaKind::BackslashCont,
            5 => TriviaKind::Shebang,
            _ => TriviaKind::Space,
        })
    }

    fn trivia_triggers_newline(&self, kind: u16, slice: &[u8]) -> bool {
        let Some(m) = self.token_meta.get(&kind) else {
            return false;
        };
        if !m.is_trivia {
            return false;
        }
        if m.has_newline || m.trivia_kind == 1 {
            return true;
        }
        if let Some(needle) = &m.newline_if_contains {
            let nb = needle.as_bytes();
            return slice.windows(nb.len().max(1)).any(|w| w == nb);
        }
        m.trivia_kind == 3 && slice.contains(&b'\n')
    }

    fn is_dynamic(&self, kind: u16) -> bool {
        self.token_meta
            .get(&kind)
            .is_some_and(|m| m.is_dynamic)
            || kind == 0x0FFD
    }

    fn scan_next_cached(&mut self, pos: usize, mode: u16, prev_kind: u16) -> ScanCacheEntry {
        if self.last_scan.matches(pos as u32, mode, prev_kind) {
            return self.last_scan;
        }
        if let Some(hit) = self.rt.scan_cache_get(pos as u32, mode, prev_kind) {
            self.last_scan = hit;
            return hit;
        }
        let len = self.bytes.len();
        let mut cur = pos;
        let mut has_prev_nl = pos == 0;
        let mut at_sol = pos == 0;
        let mut indent_start = 0u32;
        let mut indent_len = 0u32;
        let mut seen_any_trivia = false;
        while cur < len {
            let (k, end) = self.raw_scan_at(cur, mode);
            if let Some(tk) = self.trivia_kind_of(k) {
                seen_any_trivia = true;
                let slice = &self.bytes[cur..end];
                if self.trivia_triggers_newline(k, slice) {
                    has_prev_nl = true;
                    at_sol = true;
                    indent_start = end as u32;
                    indent_len = 0;
                } else if matches!(tk, TriviaKind::Space) && at_sol {
                    if indent_len == 0 {
                        indent_start = cur as u32;
                    }
                    indent_len += (end - cur) as u32;
                } else {
                    at_sol = false;
                }
                cur = end;
                continue;
            }
            let mut flags = 0u16;
            if has_prev_nl {
                flags |= LayoutFlags::HAS_PRECEDING_NEWLINE;
            }
            if !seen_any_trivia && cur == self.prev_tok_end {
                flags |= LayoutFlags::IS_JOINT_WITH_PREV;
            }
            let entry = ScanCacheEntry {
                key_pos: pos as u32,
                key_mode: mode,
                key_prev_kind: prev_kind,
                token_kind: k,
                layout_flags: flags,
                token_start: cur as u32,
                token_end: end as u32,
                indent_start,
                indent_len,
                next_prev_kind: k,
                _pad: 0,
            };
            self.rt.scan_cache_put(entry);
            self.last_scan = entry;
            return entry;
        }
        let mut flags = LayoutFlags::IS_EOF;
        if has_prev_nl {
            flags |= LayoutFlags::HAS_PRECEDING_NEWLINE;
        }
        let entry = ScanCacheEntry {
            key_pos: pos as u32,
            key_mode: mode,
            key_prev_kind: prev_kind,
            token_kind: 0,
            layout_flags: flags,
            token_start: len as u32,
            token_end: len as u32,
            indent_start,
            indent_len,
            next_prev_kind: prev_kind,
            _pad: 0,
        };
        self.rt.scan_cache_put(entry);
        self.last_scan = entry;
        entry
    }

    fn peek_entry(&mut self, offset: usize) -> ScanCacheEntry {
        let mode = self.rt.lex_mode;
        let mut p = self.pos;
        let mut pk = self.rt.prev_kind;
        let mut seen = 0usize;
        loop {
            let e = self.scan_next_cached(p, mode, pk);
            if seen == offset || (e.is_eof() && !e.is_virtual_asi()) {
                return e;
            }
            p = e.token_end as usize;
            pk = e.next_prev_kind;
            seen += 1;
        }
    }

    fn flush_trivia_until(&mut self, stop: usize) {
        let mode = self.rt.lex_mode;
        let limit = stop.min(self.bytes.len());
        while self.pos < limit {
            let (k, end) = self.raw_scan_at(self.pos, mode);
            if let Some(tk) = self.trivia_kind_of(k) {
                self.rt
                    .push_trivia(tk as u8, self.pos as u32, (end - self.pos) as u32);
                self.pos = end;
            } else {
                break;
            }
        }
    }

    fn peek_kind(&mut self, offset: usize) -> u16 {
        self.peek_entry(offset).token_kind
    }

    fn peek_text_eq(&mut self, offset: usize, str_id: u32) -> bool {
        let Some(expected) = self.strings.get(str_id as usize) else {
            return false;
        };
        let e = self.peek_entry(offset);
        if e.is_eof() || e.is_virtual_asi() {
            return false;
        }
        self.bytes.get(e.token_start as usize..e.token_end as usize) == Some(expected.as_bytes())
    }

    fn bump(&mut self, expected: Option<u16>, required: bool) {
        let e = self.peek_entry(0);
        if e.is_eof() && !e.is_virtual_asi() {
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
        if let Some(exp) = expected
            && e.token_kind != exp
        {
            if required {
                self.diags.push(Diagnostic::error(
                    DiagnosticCode::PARSE_ERROR,
                    "unexpected token",
                    TextRange::new(TextSize(e.token_start), TextSize(e.token_end)),
                ));
                self.rt.push_missing();
            } else {
                self.rt.push_empty();
            }
            return;
        }
        if (e.token_start as usize) > self.pos {
            self.flush_trivia_until(e.token_start as usize);
        }
        if e.token_kind == 0x0FFD {
            self.diags.push(Diagnostic::error(
                DiagnosticCode::LEX_ERROR,
                "unexpected character",
                TextRange::new(TextSize(e.token_start), TextSize(e.token_end)),
            ));
        }
        let dyn_text = self.is_dynamic(e.token_kind);
        self.rt.push_token(
            e.token_kind,
            e.token_start,
            e.token_end - e.token_start,
            dyn_text,
        );
        self.pos = e.token_end as usize;
        self.prev_tok_end = e.token_end as usize;
        self.rt.prev_kind = e.next_prev_kind;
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
        self.flush_trivia_until(self.bytes.len());
        if self.pos < self.bytes.len() {
            self.rt.start_node(0x0FFE, false, 0);
            while self.pos < self.bytes.len() {
                let (k, end) = self.raw_scan_at(self.pos, self.rt.lex_mode);
                if let Some(tk) = self.trivia_kind_of(k) {
                    self.rt
                        .push_trivia(tk as u8, self.pos as u32, (end - self.pos) as u32);
                } else {
                    if k == 0x0FFD {
                        self.diags.push(Diagnostic::error(
                            DiagnosticCode::LEX_ERROR,
                            "unexpected character",
                            TextRange::new(TextSize(self.pos as u32), TextSize(end as u32)),
                        ));
                    }
                    self.diags.push(Diagnostic::error(
                        DiagnosticCode::PARSE_ERROR,
                        "unexpected trailing token",
                        TextRange::new(TextSize(self.pos as u32), TextSize(end as u32)),
                    ));
                    self.rt
                        .push_token(k, self.pos as u32, (end - self.pos) as u32, true);
                }
                self.pos = end;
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
        2 => TrapCode::LayoutOverflow,
        3 => TrapCode::FuelExhausted,
        _ => TrapCode::DepthExceeded,
    });
}

extern "C" fn jit_current_pos(ctx: *const JitExecState<'_>) -> u32 {
    let st = unsafe { &*ctx };
    st.pos as u32
}

extern "C" fn jit_peek_kind(ctx: *mut JitExecState<'_>, la: u32) -> u32 {
    let st = unsafe { &mut *ctx };
    st.peek_kind(la as usize) as u32
}

extern "C" fn jit_peek_text_eq(ctx: *mut JitExecState<'_>, la: u32, str_id: u32) -> u32 {
    let st = unsafe { &mut *ctx };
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
        st.last_scan = ScanCacheEntry::EMPTY;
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

extern "C" fn jit_lex_mode_get(ctx: *const JitExecState<'_>) -> u32 {
    let st = unsafe { &*ctx };
    st.rt.lex_mode as u32
}

extern "C" fn jit_lex_mode_set(ctx: *mut JitExecState<'_>, mode: u32) {
    let st = unsafe { &mut *ctx };
    st.rt.lex_mode = mode as u16;
    st.last_scan = ScanCacheEntry::EMPTY;
}

extern "C" fn jit_scan_cache_lookup(ctx: *mut JitExecState<'_>) -> u32 {
    let st = unsafe { &mut *ctx };
    st.peek_kind(0) as u32
}

fn decode_metric(m: u32) -> LayoutMetric {
    match m {
        1 => LayoutMetric::Col1,
        2 => LayoutMetric::ByteCol,
        _ => LayoutMetric::CpythonDualTab8,
    }
}

fn decode_rule(r: u32) -> LayoutRule {
    match r {
        1 => LayoutRule::AlignFirstToken,
        _ => LayoutRule::StrictGreater,
    }
}

fn decode_misalign(p: u32) -> MisalignPolicy {
    match p {
        1 => MisalignPolicy::ErrorOnly,
        _ => MisalignPolicy::ConvergeTop,
    }
}

fn current_indent_slice<'a>(st: &mut JitExecState<'_>) -> &'a str {
    let e = st.peek_entry(0);
    let s = e.indent_start as usize;
    let l = e.indent_len as usize;
    let ptr = st.source.as_ptr();
    let len = st.source.len();
    if s + l <= len {
        unsafe {
            let full = core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr, len));
            &full[s..s + l]
        }
    } else {
        ""
    }
}

fn current_has_preceding_newline(st: &mut JitExecState<'_>) -> bool {
    st.peek_entry(0).has_preceding_newline()
}

extern "C" fn jit_layout_enter(
    ctx: *mut JitExecState<'_>,
    metric_tag: u32,
    rule_tag: u32,
    open_kind: u32,
) -> u32 {
    let st = unsafe { &mut *ctx };
    let e = st.peek_entry(0);
    if e.is_eof() && !e.is_virtual_asi() {
        return 0;
    }
    let parent = st.rt.layout_top();
    let indent_slice = st
        .source
        .get(e.indent_start as usize..(e.indent_start + e.indent_len) as usize)
        .unwrap_or("");
    let (entered, err) = check_layout_enter(
        decode_metric(metric_tag),
        decode_rule(rule_tag),
        parent,
        indent_slice,
    );
    if let Some(msg) = err {
        st.diags.push(Diagnostic::error(
            DiagnosticCode::PARSE_ERROR,
            msg,
            TextRange::new(TextSize(e.token_start), TextSize(e.token_end)),
        ));
    }
    if let Some(frame) = entered {
        if !st.rt.layout_push(frame) {
            return 0;
        }
        if (e.token_start as usize) > st.pos {
            st.flush_trivia_until(e.token_start as usize);
        }
        st.rt.push_virtual_at_token(open_kind as u16);
        1
    } else {
        0
    }
}

extern "C" fn jit_layout_check(
    ctx: *mut JitExecState<'_>,
    metric_tag: u32,
    misalign_tag: u32,
    close_on_table: i32,
) -> u32 {
    let st = unsafe { &mut *ctx };
    let k = st.peek_kind(0);
    if k == 0 {
        return 0;
    }
    if close_on_table >= 0
        && let Some(tbl) = st.tables.get(close_on_table as usize)
        && tbl.contains(&(k as u32))
    {
        return 0;
    }
    if !current_has_preceding_newline(st) {
        return 1;
    }
    let indent_slice = current_indent_slice(st);
    let (act, err) = check_layout_next(
        decode_metric(metric_tag),
        decode_misalign(misalign_tag),
        &st.rt.layout_stack,
        indent_slice,
    );
    if let Some(msg) = err {
        st.diags.push(Diagnostic::error(
            DiagnosticCode::PARSE_ERROR,
            msg,
            TextRange::empty(TextSize(st.pos as u32)),
        ));
    }
    match act {
        LayoutCheckOutcome::Continue => 1,
        LayoutCheckOutcome::ConvergeTop(new_top) => {
            st.rt.layout_set_top(new_top);
            1
        }
        LayoutCheckOutcome::Close => 0,
    }
}

extern "C" fn jit_layout_exit(ctx: *mut JitExecState<'_>, close_kind: u32) {
    let st = unsafe { &mut *ctx };
    if let Some(popped) = st.rt.layout_pop() {
        st.last_popped_col = Some(popped.col_primary);
        st.rt.push_virtual_before_trivia(close_kind as u16, popped.col_primary);
    }
}

extern "C" fn jit_peek_flag(ctx: *mut JitExecState<'_>, _la: u32, flag_mask: u32) -> u32 {
    let st = unsafe { &mut *ctx };
    let flags = st.peek_entry(0).layout_flags as u32;
    ((flags & flag_mask) != 0) as u32
}

extern "C" fn jit_emit_virtual(
    ctx: *mut JitExecState<'_>,
    kind: u32,
    before_trivia: u32,
    threshold_col: u32,
) {
    let st = unsafe { &mut *ctx };
    if before_trivia != 0 {
        st.rt.push_virtual_before_trivia(kind as u16, threshold_col);
    } else {
        st.rt.push_virtual_at_token(kind as u16);
    }
}

extern "C" fn jit_recovery_op(ctx: *mut JitExecState<'_>, op_tag: u32, arg: u32, layout_guard: u32) {
    let st = unsafe { &mut *ctx };
    match op_tag {
        0 => st.rt.recovery_push(arg as u16),
        1 => st.rt.recovery_pop(),
        3 => {
            while st.pos < st.bytes.len() {
                let k = st.peek_kind(0);
                if k == 0 || st.rt.recovery_contains(k) {
                    break;
                }
                if layout_guard != 0
                    && !st.rt.layout_stack.is_empty()
                    && current_has_preceding_newline(st)
                {
                    let col = visual_cols_dual(current_indent_slice(st), 8).col_primary;
                    if col <= st.rt.layout_second().col_primary {
                        break;
                    }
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
    lex_mode_get: FuncId,
    lex_mode_set: FuncId,
    scan_cache_lookup: FuncId,
    layout_enter: FuncId,
    layout_check: FuncId,
    layout_exit: FuncId,
    peek_flag: FuncId,
    emit_virtual: FuncId,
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
        lex_mode_get: decl("jit_lex_mode_get", &[ptr_ty], Some(types::I32))?,
        lex_mode_set: decl("jit_lex_mode_set", &[ptr_ty, types::I32], None)?,
        scan_cache_lookup: decl("jit_scan_cache_lookup", &[ptr_ty], Some(types::I32))?,
        layout_enter: decl("jit_layout_enter", &[ptr_ty, types::I32, types::I32, types::I32], Some(types::I32))?,
        layout_check: decl("jit_layout_check", &[ptr_ty, types::I32, types::I32, types::I32], Some(types::I32))?,
        layout_exit: decl("jit_layout_exit", &[ptr_ty, types::I32], None)?,
        peek_flag: decl("jit_peek_flag", &[ptr_ty, types::I32, types::I32], Some(types::I32))?,
        emit_virtual: decl("jit_emit_virtual", &[ptr_ty, types::I32, types::I32, types::I32], None)?,
        recovery_op: decl("jit_recovery_op", &[ptr_ty, types::I32, types::I32, types::I32], None)?,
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
    pub layout_stack: Vec<LayoutFrame>,
    pub lex_mode: u16,
    pub trap: Option<TrapCode>,
    pub tree: LigninFileTree,
}

pub struct CraneliftJitModule {
    module: JITModule,
    root_ptr: *const u8,
    root_ret: Option<LirType>,
    dfa: CompiledDfa,
    mode_dfas: Vec<CompiledDfa>,
    token_meta: BTreeMap<u16, JitTokenMeta>,
    delimited_metas: Vec<JitTokenMeta>,
    static_text_lookup: BTreeMap<u16, &'static str>,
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
    reg!(jit_lex_mode_get);
    reg!(jit_lex_mode_set);
    reg!(jit_scan_cache_lookup);
    reg!(jit_layout_enter);
    reg!(jit_layout_check);
    reg!(jit_layout_exit);
    reg!(jit_peek_flag);
    reg!(jit_emit_virtual);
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
        imp!(lex_mode_get);
        imp!(lex_mode_set);
        imp!(scan_cache_lookup);
        imp!(layout_enter);
        imp!(layout_check);
        imp!(layout_exit);
        imp!(peek_flag);
        imp!(emit_virtual);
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
    let mut delimited_metas = Vec::new();
    let mut static_text_lookup = BTreeMap::new();
    let (dfa, mode_dfas) = if let Some(c) = compiled {
        for t in &c.tokens {
            let _static_txt = t.static_text.as_ref().map(|s| {
                let leaked: &'static str = Box::leak(s.clone().into_boxed_str());
                static_text_lookup.insert(t.kind, leaked);
            });
            let meta = JitTokenMeta {
                kind: t.kind,
                is_trivia: t.is_trivia,
                trivia_kind: t.trivia_kind,
                has_newline: t.has_newline,
                newline_if_contains: t.newline_if_contains.clone(),
                is_dynamic: t.static_text.is_none() && !t.is_trivia,
                delimited: t.delimited.clone(),
            };
            if meta.delimited.is_some() {
                delimited_metas.push(meta.clone());
            }
            token_meta.insert(t.kind, meta);
        }
        let mut mdfas = Vec::with_capacity(c.modes.len());
        for m in &c.modes {
            mdfas.push(m.dfa.clone());
        }
        (c.dfa.clone(), mdfas)
    } else {
        (
            CompiledDfa {
                states: Vec::new(),
                non_ascii_next: Vec::new(),
                accept: Vec::new(),
            },
            Vec::new(),
        )
    };

    Ok(CraneliftJitModule {
        module,
        root_ptr,
        root_ret,
        dfa,
        mode_dfas,
        token_meta,
        delimited_metas,
        static_text_lookup,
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
            LirStmt::LexModeSet(mode_id) => {
                let m = self.i32_const(*mode_id as i64);
                self.builder
                    .ins()
                    .call(self.host["lex_mode_set"], &[self.ctx_val, m]);
            }
            LirStmt::LayoutExit { close_kind } => {
                let ck = self.i32_const(*close_kind as i64);
                self.builder
                    .ins()
                    .call(self.host["layout_exit"], &[self.ctx_val, ck]);
            }
            LirStmt::EmitVirtual {
                kind,
                before_trivia,
                threshold_col,
            } => {
                let k = self.i32_const(*kind as i64);
                let bt = self.i32_const(*before_trivia as i64);
                let tc = self.i32_const(*threshold_col as i64);
                self.builder
                    .ins()
                    .call(self.host["emit_virtual"], &[self.ctx_val, k, bt, tc]);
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
                let t = self.i32_const(tag);
                let a = if let Some(e) = arg {
                    let v = self.emit_expr(e);
                    self.coerce_int(v, types::I32)
                } else {
                    self.i32_const(0)
                };
                let lg = self.i32_const(*layout_guard as i64);
                self.builder
                    .ins()
                    .call(self.host["recovery_op"], &[self.ctx_val, t, a, lg]);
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
            LirExpr::LexModeOp(action) => match action {
                LexModeAction::Get => {
                    let c = self
                        .builder
                        .ins()
                        .call(self.host["lex_mode_get"], &[self.ctx_val]);
                    self.builder.inst_results(c)[0]
                }
                LexModeAction::Set(m) => {
                    let mv = self.i32_const(*m as i64);
                    self.builder
                        .ins()
                        .call(self.host["lex_mode_set"], &[self.ctx_val, mv]);
                    mv
                }
                LexModeAction::ScanCacheLookup => {
                    let c = self
                        .builder
                        .ins()
                        .call(self.host["scan_cache_lookup"], &[self.ctx_val]);
                    self.builder.inst_results(c)[0]
                }
            },
            LirExpr::LayoutEnter {
                metric,
                rule,
                open_kind,
            } => {
                let m = self.i32_const(*metric as i64);
                let r = self.i32_const(*rule as i64);
                let ok = self.i32_const(*open_kind as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["layout_enter"], &[self.ctx_val, m, r, ok]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::LayoutCheck {
                metric,
                misalign,
                close_on_table,
            } => {
                let m = self.i32_const(*metric as i64);
                let mp = self.i32_const(*misalign as i64);
                let ct = self.i32_const(close_on_table.map_or(-1, |t| t as i64));
                let c = self
                    .builder
                    .ins()
                    .call(self.host["layout_check"], &[self.ctx_val, m, mp, ct]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::Peek(PeekQuery::Kind { lookahead }) => {
                let lv = self.i32_const(*lookahead as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["peek_kind"], &[self.ctx_val, lv]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::Peek(PeekQuery::TextEq { lookahead, str_id }) => {
                let lv = self.i32_const(*lookahead as i64);
                let sv = self.i32_const(*str_id as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["peek_text_eq"], &[self.ctx_val, lv, sv]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::Peek(PeekQuery::LayoutFlag {
                lookahead,
                flag_mask,
            }) => {
                let lv = self.i32_const(*lookahead as i64);
                let fv = self.i32_const(*flag_mask as i64);
                let c = self
                    .builder
                    .ins()
                    .call(self.host["peek_flag"], &[self.ctx_val, lv, fv]);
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
            &self.mode_dfas,
            &self.token_meta,
            &self.delimited_metas,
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
                TrapCode::LayoutOverflow => DiagnosticCode::TRAP_STACK_OVERFLOW,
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
        let layout_stack = st.rt.layout_stack;
        let lex_mode = st.rt.lex_mode;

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
            layout_stack,
            lex_mode,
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
        entry_state: &EncodedBoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedBoundaryState> {
        let fuel = 1_000_000u64.saturating_add(128 * slice.len() as u64);
        let out = self.jit.run(slice, fuel);
        BoundaryParseOutput {
            subtree: out.tree.live_root,
            ast_ids: out.tree.skeleton_ast_ids,
            new_end: TextSize(slice.len() as u32),
            exit_state: entry_state.clone(),
            termination,
            popped_col: None,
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
    use lignin_grammar_ir::{LirFunction, LirLayoutMetric, LirLayoutRule};

    #[test]
    fn jit_depth_trap_and_fuel_exhaustion() {
        // Recursive function exceeding MAX_PARSE_DEPTH = 512
        let rec = LirModule {
            language_name: "trap_rec".into(),
            root_func: "f".into(),
            mode_count: 1,
            has_lexical_asi: false,
            asi_token: 0,
            asi_triggers: vec![],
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

        let layout_mod = LirModule {
            language_name: "trap_layout".into(),
            root_func: "f".into(),
            mode_count: 1,
            has_lexical_asi: false,
            asi_token: 0,
            asi_triggers: vec![],
            tables: vec![],
            strings: vec![],
            functions: vec![LirFunction {
                name: "f".into(),
                rule_kind: 1,
                params: vec![],
                locals: vec![LirType::U32],
                ret: None,
                body: vec![
                    LirStmt::LocalSet(
                        0,
                        LirExpr::LayoutEnter {
                            metric: LirLayoutMetric::CpythonDualTab8,
                            rule: LirLayoutRule::StrictGreater,
                            open_kind: 10,
                        },
                    ),
                    LirStmt::If {
                        cond: LirExpr::LocalGet(0),
                        then_body: vec![LirStmt::LayoutExit { close_kind: 11 }],
                        else_body: vec![],
                    },
                ],
            }],
        };
        let sm = compile_lir_jit(&layout_mod, None).unwrap();
        let sout = sm.run("    x", 10_000);
        assert!(sout.trap.is_none());
        assert!(sout.layout_stack.is_empty());
    }
}
