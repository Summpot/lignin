//! 原生端第三方 `.lig` Cranelift JIT 机械发射器（规格 07 §1.1 & 09 §1.1–1.4）
//! 消费经 `lignin-grammar-lower` 产出的 `ParserLir`（6 组 27 条结构化指令），
//! 毫秒级 JIT 为零拷贝原生机器码，直接操作宿主 `HostRuntime` 扁平缓冲区并链接宿主 SIMD 原语，
//! 与 `lignin-lir-rust` (AOT) 保持逐字节 `FlatEvent`、`StructuralDigest128` 与 `CanonicalAstId` 一致。

use std::collections::BTreeMap;
use std::sync::Arc;

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, Type, Value, types};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};
use lignin_base::{
    BoundaryId, Diagnostic, DiagnosticCode, Digest32, EncodedBoundaryState, LanguageId,
    LocalNodeIndex, RuleId, TextRange, TextSize,
};
use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledDelimited, CompiledDfa, CompiledGrammarIr,
    CompiledScopeAction, CompiledTypingAction, LexModeAction, LirExpr, LirModule, LirStmt,
    LirType, LirVerifyError, PeekQuery, RecoveryAction, SimdScanOp, assert_lir_well_formed,
};
use lignin_std::{
    BoundaryParseOutput, DynBoundaryReuseCtx, LayoutCheckOutcome, LayoutMetric, LayoutRule,
    MisalignPolicy, OwnedScopeAction, OwnedScopeRule, OwnedSemFactTables, OwnedTraitImpl,
    OwnedTraitMethod, OwnedTypingAction, OwnedTypingRule, SyntaxDriver, TemplateError,
    TemplateGreenArena, TemplateSigil, check_layout_enter, check_layout_next, visual_cols_dual,
};
use lignin_syntax::{
    BoundaryTable, BoundaryTermination, FlatEvent, HostRuntime, LayoutFlags, LayoutFrame,
    LigninFileTree, LocalAstIdMap, ParseBoundaryState, ParseCheckpoint, RawImportSpec,
    ScanCacheEntry, TrapCode, TreeSink, TreeSinkConfig, TriviaKind, simd,
};
use sha2::{Digest, Sha256};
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
    is_virtual: bool,
    trivia_kind: u8,
    has_newline: bool,
    newline_if_contains: Option<String>,
    is_dynamic: bool,
    delimited: Option<CompiledDelimited>,
}

#[derive(Clone, Copy, Debug)]
enum JitSimdSelfLoop {
    None,
    AsciiWs,
    AsciiIdent,
    AsciiDigits,
    UntilByte(u8),
    UntilTwo(u8, u8),
}

fn compute_dfa_simd_hints(dfa: &CompiledDfa) -> Vec<JitSimdSelfLoop> {
    let mut hints = Vec::with_capacity(dfa.states.len());
    for (st, row) in dfa.states.iter().enumerate() {
        let st16 = st as u16;
        // 1. ASCII ident self-loop: a-zA-Z0-9_ all loop to st
        let is_ident = (b'a'..=b'z').all(|b| row[b as usize] == st16)
            && (b'A'..=b'Z').all(|b| row[b as usize] == st16)
            && (b'0'..=b'9').all(|b| row[b as usize] == st16)
            && row[b'_' as usize] == st16
            && row[b' ' as usize] != st16;
        if is_ident {
            hints.push(JitSimdSelfLoop::AsciiIdent);
            continue;
        }
        // 2. ASCII digits self-loop
        let is_digits = (b'0'..=b'9').all(|b| row[b as usize] == st16)
            && row[b'a' as usize] != st16
            && row[b' ' as usize] != st16;
        if is_digits {
            hints.push(JitSimdSelfLoop::AsciiDigits);
            continue;
        }
        // 3. ASCII whitespace self-loop
        let is_ws = row[b' ' as usize] == st16
            && row[b'\t' as usize] == st16
            && row[b'a' as usize] != st16
            && row[b'\n' as usize] != st16;
        if is_ws {
            hints.push(JitSimdSelfLoop::AsciiWs);
            continue;
        }
        // 4. Line comment / quoted string body: almost all printable ASCII self-loop except 1 or 2 stop bytes
        let non_loop: Vec<u8> = (0u8..128)
            .filter(|&b| row[b as usize] != st16)
            .collect();
        if non_loop.len() == 1 && dfa.non_ascii_next.get(st) == Some(&st16) {
            hints.push(JitSimdSelfLoop::UntilByte(non_loop[0]));
            continue;
        }
        if non_loop.len() == 2 && dfa.non_ascii_next.get(st) == Some(&st16) {
            hints.push(JitSimdSelfLoop::UntilTwo(non_loop[0], non_loop[1]));
            continue;
        }
        hints.push(JitSimdSelfLoop::None);
    }
    hints
}

/// 跨调用宿主执行上下文（无状态按需词法 + 4 槽键控 `ScanCacheEntry` + 边界复用/锚定）
pub struct JitExecState<'a> {
    pub source: &'a str,
    pub bytes: &'a [u8],
    dfa: &'a CompiledDfa,
    dfa_simd: &'a [JitSimdSelfLoop],
    mode_dfas: &'a [CompiledDfa],
    mode_dfa_simds: &'a [Vec<JitSimdSelfLoop>],
    token_meta: &'a [Option<JitTokenMeta>],
    delimited_metas: &'a [JitTokenMeta],
    has_ws_trivia: bool,
    has_nl_trivia: bool,
    has_lexical_asi: bool,
    asi_token: u16,
    asi_triggers: &'a [u16],
    non_erased_boundary_rules: &'a [u16],
    delim_open_kinds: &'a [u16],
    delim_close_kinds: &'a [u16],
    pub pos: usize,
    prev_tok_end: usize,
    pub rt: HostRuntime,
    pub diags: Vec<Diagnostic>,
    pub tables: &'a [Vec<u32>],
    pub strings: &'a [String],
    checkpoints: Vec<ParseCheckpoint>,
    last_popped_col: Option<u32>,
    last_scan: ScanCacheEntry,
    reuse_table: Option<(&'a BoundaryTable, u32, isize)>,
    reuse_cursor: usize,
    boundary_stack: Vec<(u32, BoundaryId, Option<u32>, usize)>,
    recent_anchor_bytes: Vec<u8>,
    anchor_counts: BTreeMap<(BoundaryId, u16, Vec<u8>), u32>,
}

impl<'a> JitExecState<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        source: &'a str,
        module: &'a CraneliftJitModule,
        entry_state: Option<&ParseBoundaryState>,
        reuse_table: Option<(&'a BoundaryTable, u32, isize)>,
        fuel: u64,
    ) -> Self {
        let mut rt = HostRuntime::new().with_fuel(fuel);
        rt.events.reserve((source.len() / 16).max(256));
        if let Some(es) = entry_state {
            rt.lex_mode = es.lex_mode.0;
            rt.ctx_mask = es.ctx_mask;
            rt.prev_kind = es.prev_kind;
            rt.layout_stack.extend_from_slice(&es.layout_stack);
        }
        Self {
            source,
            bytes: source.as_bytes(),
            dfa: &module.dfa,
            dfa_simd: &module.dfa_simd,
            mode_dfas: &module.mode_dfas,
            mode_dfa_simds: &module.mode_dfa_simds,
            token_meta: &module.token_meta,
            delimited_metas: &module.delimited_metas,
            has_ws_trivia: module.has_ws_trivia,
            has_nl_trivia: module.has_nl_trivia,
            has_lexical_asi: module.has_lexical_asi,
            asi_token: module.asi_token,
            asi_triggers: &module.asi_triggers,
            non_erased_boundary_rules: &module.non_erased_boundary_rules,
            delim_open_kinds: &module.delim_open_kinds,
            delim_close_kinds: &module.delim_close_kinds,
            pos: 0,
            prev_tok_end: usize::MAX,
            rt,
            diags: Vec::new(),
            tables: &module.tables,
            strings: &module.strings,
            checkpoints: Vec::new(),
            last_popped_col: None,
            last_scan: ScanCacheEntry::EMPTY,
            reuse_table,
            reuse_cursor: 0,
            boundary_stack: Vec::new(),
            recent_anchor_bytes: Vec::new(),
            anchor_counts: BTreeMap::new(),
        }
    }

    #[inline(always)]
    fn active_dfa(&self, mode: u16) -> (&CompiledDfa, &[JitSimdSelfLoop]) {
        if let Some(d) = self.mode_dfas.get(mode as usize)
            && !d.states.is_empty()
        {
            let sh = self
                .mode_dfa_simds
                .get(mode as usize)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            (d, sh)
        } else {
            (self.dfa, self.dfa_simd)
        }
    }

    #[inline(always)]
    fn meta_of(&self, kind: u16) -> Option<&JitTokenMeta> {
        self.token_meta.get(kind as usize).and_then(|o| o.as_ref())
    }

    #[inline]
    fn delimiter_delta(&self, kind: u16) -> i32 {
        if self.delim_open_kinds.contains(&kind) {
            1
        } else if self.delim_close_kinds.contains(&kind) {
            -1
        } else {
            0
        }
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
        let (dfa, simd_hints) = self.active_dfa(mode);
        if !dfa.states.is_empty() {
            let mut st = 0usize;
            let mut i = pos;
            let mut last_acc = 0u16;
            let mut last_end = pos;
            while i < len {
                // 宿主 SIMD 自环加速（规格 02 & 10 §1）
                if let Some(&hint) = simd_hints.get(st) {
                    let jumped = match hint {
                        JitSimdSelfLoop::None => i,
                        JitSimdSelfLoop::AsciiIdent => simd::scan_ascii_ident(bytes, i),
                        JitSimdSelfLoop::AsciiDigits => simd::scan_ascii_digits(bytes, i),
                        JitSimdSelfLoop::AsciiWs => simd::scan_ascii_ws(bytes, i),
                        JitSimdSelfLoop::UntilByte(b) => simd::scan_until_byte(bytes, i, b),
                        JitSimdSelfLoop::UntilTwo(a, b) => {
                            simd::scan_until_any2(bytes, i, a, b)
                        }
                    };
                    if jumped > i {
                        i = jumped;
                        let acc = dfa.accept[st];
                        if acc != u16::MAX {
                            last_acc = acc;
                            last_end = i;
                        }
                        if i >= len {
                            break;
                        }
                    }
                }
                let b = bytes[i];
                let (next, step) = if b < 128 {
                    (dfa.states[st][b as usize], 1)
                } else {
                    let ch = self.source[i..].chars().next().unwrap_or('\u{FFFD}');
                    let step = ch.len_utf8();
                    let is_xid_cont = ch == '_'
                        || ch.is_alphanumeric()
                        || ch == '\u{200C}'
                        || ch == '\u{200D}'
                        || ch == '\u{FF3F}'
                        || ('\u{0300}'..='\u{036F}').contains(&ch)
                        || ('\u{FE00}'..='\u{FE0F}').contains(&ch)
                        || ('\u{E0100}'..='\u{E01EF}').contains(&ch);
                    let n = if (ch == '_' || ch.is_alphabetic())
                        && st < dfa.xid_start_next.len()
                        && dfa.xid_start_next[st] != u16::MAX
                    {
                        dfa.xid_start_next[st]
                    } else if is_xid_cont
                        && st < dfa.xid_continue_next.len()
                        && dfa.xid_continue_next[st] != u16::MAX
                    {
                        dfa.xid_continue_next[st]
                    } else {
                        dfa.non_ascii_next[st]
                    };
                    (n, step)
                };
                if next == u16::MAX {
                    break;
                }
                st = next as usize;
                i += step;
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

    #[inline(always)]
    fn trivia_kind_of(&self, kind: u16) -> Option<TriviaKind> {
        let m = self.meta_of(kind)?;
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

    #[inline(always)]
    fn trivia_triggers_newline(&self, kind: u16, slice: &[u8]) -> bool {
        let Some(m) = self.meta_of(kind) else {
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

    #[inline(always)]
    fn is_virtual(&self, kind: u16) -> bool {
        self.meta_of(kind).is_some_and(|m| m.is_virtual)
    }

    #[inline(always)]
    fn is_dynamic(&self, kind: u16) -> bool {
        self.meta_of(kind).is_some_and(|m| m.is_dynamic) || kind == 0x0FFD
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
            let b0 = self.bytes[cur];
            if mode == 0 && self.has_ws_trivia && (b0 == b' ' || b0 == b'\t') {
                seen_any_trivia = true;
                let end = simd::scan_ascii_ws(self.bytes, cur);
                if at_sol {
                    if indent_len == 0 {
                        indent_start = cur as u32;
                    }
                    indent_len += (end - cur) as u32;
                }
                cur = end;
                continue;
            }
            if mode == 0 && self.has_nl_trivia && b0 == b'\n' {
                seen_any_trivia = true;
                if self.has_lexical_asi && self.asi_triggers.contains(&prev_kind) {
                    let entry = ScanCacheEntry {
                        key_pos: pos as u32,
                        key_mode: mode,
                        key_prev_kind: prev_kind,
                        token_kind: self.asi_token,
                        layout_flags: LayoutFlags::IS_VIRTUAL_ASI,
                        token_start: pos as u32,
                        token_end: pos as u32,
                        indent_start: 0,
                        indent_len: 0,
                        next_prev_kind: self.asi_token,
                        _pad: 0,
                    };
                    self.rt.scan_cache_put(entry);
                    self.last_scan = entry;
                    return entry;
                }
                has_prev_nl = true;
                at_sol = true;
                cur += 1;
                indent_start = cur as u32;
                indent_len = 0;
                continue;
            }
            let (k, end) = self.raw_scan_at(cur, mode);
            if let Some(tk) = self.trivia_kind_of(k) {
                seen_any_trivia = true;
                let slice = &self.bytes[cur..end];
                if self.trivia_triggers_newline(k, slice) {
                    if self.has_lexical_asi && self.asi_triggers.contains(&prev_kind) {
                        let entry = ScanCacheEntry {
                            key_pos: pos as u32,
                            key_mode: mode,
                            key_prev_kind: prev_kind,
                            token_kind: self.asi_token,
                            layout_flags: LayoutFlags::IS_VIRTUAL_ASI,
                            token_start: pos as u32,
                            token_end: pos as u32,
                            indent_start: 0,
                            indent_len: 0,
                            next_prev_kind: self.asi_token,
                            _pad: 0,
                        };
                        self.rt.scan_cache_put(entry);
                        self.last_scan = entry;
                        return entry;
                    }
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
        if self.has_lexical_asi && self.asi_triggers.contains(&prev_kind) {
            let entry = ScanCacheEntry {
                key_pos: pos as u32,
                key_mode: mode,
                key_prev_kind: prev_kind,
                token_kind: self.asi_token,
                layout_flags: LayoutFlags::IS_VIRTUAL_ASI | LayoutFlags::IS_EOF,
                token_start: pos as u32,
                token_end: pos as u32,
                indent_start: 0,
                indent_len: 0,
                next_prev_kind: self.asi_token,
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
            let b = self.bytes[self.pos];
            if mode == 0 && self.has_ws_trivia && (b == b' ' || b == b'\t') {
                let end = simd::scan_ascii_ws(self.bytes, self.pos).min(limit);
                self.rt
                    .push_trivia(TriviaKind::Space as u8, self.pos as u32, (end - self.pos) as u32);
                self.pos = end;
                continue;
            }
            if mode == 0 && self.has_nl_trivia && b == b'\n' {
                self.rt
                    .push_trivia(TriviaKind::Newline as u8, self.pos as u32, 1);
                self.pos += 1;
                continue;
            }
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

    fn try_reuse_boundary(&mut self, rule_id: u16) -> bool {
        let Some((table, edit_old_end, delta)) = self.reuse_table else {
            return false;
        };
        let old_pos_signed = self.pos as isize - delta;
        if old_pos_signed < edit_old_end as isize {
            return false;
        }
        let old_pos = old_pos_signed as u32;
        let entries = &table.entries;
        while self.reuse_cursor < entries.len()
            && entries[self.reuse_cursor].lex_range.start().0 < old_pos
        {
            self.reuse_cursor += 1;
        }
        let mut idx = self.reuse_cursor;
        while idx < entries.len() && entries[idx].lex_range.start().0 == old_pos {
            let e = &entries[idx];
            if e.rule_id.0 == rule_id
                && e.entry_state.lex_mode.0 == self.rt.lex_mode
                && e.entry_state.ctx_mask == self.rt.ctx_mask
                && e.entry_state.prev_kind == self.rt.prev_kind
                && e.entry_state.layout_stack.as_slice() == self.rt.layout_stack.as_slice()
            {
                let new_start = self.pos as u32;
                let new_end = (e.lex_range.end().0 as isize + delta) as u32;
                if (new_end as usize) <= self.bytes.len() && new_end >= new_start {
                    let cloned = e.clone();
                    self.pos = new_end as usize;
                    self.prev_tok_end = new_end as usize;
                    self.rt.lex_mode = cloned.exit_state.lex_mode.0;
                    self.rt.ctx_mask = cloned.exit_state.ctx_mask;
                    self.rt.prev_kind = cloned.exit_state.prev_kind;
                    self.rt.layout_stack.clear();
                    self.rt
                        .layout_stack
                        .extend_from_slice(&cloned.exit_state.layout_stack);
                    self.last_scan = ScanCacheEntry::EMPTY;
                    self.rt
                        .push_reused_boundary(cloned, RuleId(rule_id), new_start, new_end);
                    self.reuse_cursor = idx + 1;
                    return true;
                }
            }
            idx += 1;
        }
        false
    }

    fn enter_boundary(&mut self, rule_id: u16) {
        let parent_bid = self
            .boundary_stack
            .last()
            .map_or(BoundaryId::ROOT, |&(_, b, _, _)| b);
        let anchor_key = if self.recent_anchor_bytes.is_empty() {
            b"__anon__".to_vec()
        } else {
            self.recent_anchor_bytes.clone()
        };
        let occ_entry = self
            .anchor_counts
            .entry((parent_bid, rule_id, anchor_key.clone()))
            .or_insert(0);
        let occ = *occ_entry;
        *occ_entry += 1;
        let bid = BoundaryId::compute(parent_bid, rule_id, &anchor_key, occ);
        let es = self.rt.snapshot_boundary_state();
        let prev_pop = self.last_popped_col.take();
        let is_erased = !self.non_erased_boundary_rules.contains(&rule_id);
        let mid = self
            .rt
            .enter_boundary(bid, RuleId(rule_id), is_erased, false, self.pos as u32, es);
        self.boundary_stack.push((mid, bid, prev_pop, self.pos));
    }

    fn exit_boundary(&mut self) {
        if let Some((mid, _bid, prev_pop, start_pos)) = self.boundary_stack.pop() {
            let xs = self.rt.snapshot_boundary_state();
            let popped = self.last_popped_col;
            let slice = self.source.get(start_pos..self.pos).unwrap_or("");
            let (has_self_write, local_imports) = scan_boundary_meta(slice);
            if let Some(m) = self.rt.boundary_metas.get_mut(mid as usize) {
                m.has_self_attr_write = has_self_write;
                m.local_imports = local_imports;
                m.is_single_line = popped.is_none() && !slice.contains('\n');
            }
            self.rt.exit_boundary(mid, self.pos as u32, xs, popped);
            self.last_popped_col = prev_pop;
        }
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
        if e.is_virtual_asi() {
            self.rt
                .push_virtual_before_trivia(e.token_kind, u32::MAX);
            self.rt.prev_kind = e.next_prev_kind;
            return;
        }
        if (e.token_start as usize) > self.pos {
            self.flush_trivia_until(e.token_start as usize);
        }
        if self.is_virtual(e.token_kind) {
            self.rt
                .push_virtual_before_trivia(e.token_kind, u32::MAX);
        } else {
            let dyn_text = self.is_dynamic(e.token_kind);
            if e.token_kind == 0x0FFD {
                self.diags.push(Diagnostic::error(
                    DiagnosticCode::LEX_ERROR,
                    "unexpected character",
                    TextRange::new(TextSize(e.token_start), TextSize(e.token_end)),
                ));
            } else if dyn_text
                && self.boundary_stack.is_empty()
                && let Some(tb) = self.bytes.get(e.token_start as usize..e.token_end as usize)
                && tb
                    .first()
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_' || *b >= 0x80)
            {
                self.recent_anchor_bytes.clear();
                self.recent_anchor_bytes.extend_from_slice(tb);
            }
            self.rt.push_token(
                e.token_kind,
                e.token_start,
                e.token_end - e.token_start,
                dyn_text,
            );
        }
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
                    let dyn_text = self.is_dynamic(k);
                    self.rt
                        .push_token(k, self.pos as u32, (end - self.pos) as u32, dyn_text);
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

fn scan_boundary_meta(slice: &str) -> (bool, Box<[RawImportSpec]>) {
    let mut has_self_write = false;
    let mut imports = Vec::new();
    for raw_line in slice.lines() {
        let line = raw_line.trim();
        if !has_self_write
            && let Some(pos) = line.find("self.")
        {
            let rest = &line[pos + 5..];
            let attr_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            if attr_len > 0 {
                let after = rest[attr_len..].trim_start();
                if (after.starts_with('=') && !after.starts_with("==")) || after.starts_with(':') {
                    has_self_write = true;
                }
            }
        }
        if let Some(rest) = line.strip_prefix("import ") {
            let path = rest.split([' ', ',', ';', '#']).next().unwrap_or("").trim();
            if !path.is_empty() {
                imports.push(RawImportSpec {
                    specifier: path.into(),
                    relative_level: 0,
                });
            }
        } else if let Some(rest) = line.strip_prefix("from ")
            && let Some((mod_part, _imp_part)) = rest.split_once(" import ")
        {
            let mp = mod_part.trim();
            let dots = mp.bytes().take_while(|b| *b == b'.').count() as u8;
            let raw_path = mp[dots as usize..].trim();
            imports.push(RawImportSpec {
                specifier: raw_path.into(),
                relative_level: dots,
            });
        }
    }
    (has_self_write, imports.into_boxed_slice())
}

fn try_lex_delimited(bytes: &[u8], pos: usize, d: &CompiledDelimited) -> Option<usize> {
    let pfx = d.open_prefix.as_bytes();
    if !bytes[pos..].starts_with(pfx) {
        return None;
    }
    let close_b = d.close_quote.as_bytes();
    let q = close_b.first().copied().unwrap_or(b'"');
    let cch = d.count_char;
    let mut i = pos + pfx.len();
    let mut hashes = 0usize;
    if cch != 0 {
        while i < bytes.len() && bytes[i] == cch {
            hashes += 1;
            i += 1;
        }
        if hashes < d.min_count {
            return None;
        }
        if i >= bytes.len() || bytes[i] != q {
            return None;
        }
        i += 1;
    }
    let mut depth = 1usize;
    while i < bytes.len() {
        if d.nested && !pfx.is_empty() && bytes[i..].starts_with(pfx) {
            depth += 1;
            i += pfx.len();
            continue;
        }
        if cch != 0 {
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
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
                i = j;
                continue;
            }
            i += 1;
        } else {
            if !close_b.is_empty() && bytes[i..].starts_with(close_b) {
                depth -= 1;
                i += close_b.len();
                if depth == 0 {
                    return Some(i);
                }
                continue;
            }
            i += 1;
        }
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

extern "C" fn jit_prev_kind(ctx: *const JitExecState<'_>) -> u32 {
    let st = unsafe { &*ctx };
    st.rt.prev_kind as u32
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
    st.rt
        .start_node(kind as u16, is_list != 0, ctx_hazard as u8) as u32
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

extern "C" fn jit_layout_enter(
    ctx: *mut JitExecState<'_>,
    metric_tag: u32,
    rule_tag: u32,
    open_kind: u32,
) -> u32 {
    let st = unsafe { &mut *ctx };
    let e = st.peek_entry(0);
    if e.is_eof() && !e.is_virtual_asi() {
        st.diags.push(Diagnostic::error(
            DiagnosticCode::UNEXPECTED_EOF,
            "expected indented block",
            TextRange::empty(TextSize(st.pos as u32)),
        ));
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
    let e = st.peek_entry(0);
    if e.is_eof() && !e.is_virtual_asi() {
        return 0;
    }
    if close_on_table >= 0
        && let Some(tbl) = st.tables.get(close_on_table as usize)
        && tbl.contains(&(e.token_kind as u32))
    {
        return 0;
    }
    if !e.has_preceding_newline() {
        return 1;
    }
    let indent_slice = st
        .source
        .get(e.indent_start as usize..(e.indent_start + e.indent_len) as usize)
        .unwrap_or("");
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
            TextRange::new(TextSize(e.token_start), TextSize(e.token_end)),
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
        st.rt
            .push_virtual_before_trivia(close_kind as u16, popped.col_primary);
    }
}

extern "C" fn jit_peek_flag(ctx: *mut JitExecState<'_>, la: u32, flag_mask: u32) -> u32 {
    let st = unsafe { &mut *ctx };
    let flags = st.peek_entry(la as usize).layout_flags as u32;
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
        st.rt
            .push_virtual_before_trivia(kind as u16, threshold_col);
    } else {
        st.rt.push_virtual_at_token(kind as u16);
    }
}

extern "C" fn jit_recovery_op(
    ctx: *mut JitExecState<'_>,
    op_tag: u32,
    arg: u32,
    layout_guard: u32,
) {
    let st = unsafe { &mut *ctx };
    match op_tag {
        0 => st.rt.recovery_push(arg as u16),
        1 => st.rt.recovery_pop(),
        3 => {
            let mut bal = 0i32;
            let mut started_bogus = false;
            while st.pos < st.bytes.len() {
                let re = st.peek_entry(0);
                if re.is_eof() {
                    break;
                }
                let d = st.delimiter_delta(re.token_kind);
                if bal == 0 && (d < 0 || st.rt.recovery_contains(re.token_kind)) {
                    break;
                }
                if layout_guard != 0
                    && bal == 0
                    && !st.rt.layout_stack.is_empty()
                    && re.has_preceding_newline()
                {
                    let slice = st
                        .source
                        .get(re.indent_start as usize..(re.indent_start + re.indent_len) as usize)
                        .unwrap_or("");
                    let col = visual_cols_dual(slice, 8).col_primary;
                    if col <= st.rt.layout_second().col_primary {
                        break;
                    }
                }
                if !started_bogus {
                    st.rt.start_node(0x0FFE, false, 0);
                    started_bogus = true;
                }
                if d > 0 {
                    bal += 1;
                } else if d < 0 && bal > 0 {
                    bal -= 1;
                }
                st.bump(None, false);
            }
            if started_bogus {
                st.rt.finish_node();
            }
        }
        _ => {}
    }
}

extern "C" fn jit_recovery_contains(ctx: *const JitExecState<'_>, kind: u32) -> u32 {
    let st = unsafe { &*ctx };
    st.rt.recovery_contains(kind as u16) as u32
}

extern "C" fn jit_ctx_mask_get(ctx: *mut JitExecState<'_>) -> u32 {
    unsafe { (*ctx).rt.ctx_mask as u32 }
}

extern "C" fn jit_ctx_mask_set(ctx: *mut JitExecState<'_>, val: u32) {
    unsafe {
        (*ctx).rt.ctx_mask = val as u8;
    }
}

extern "C" fn jit_event_mark(ctx: *mut JitExecState<'_>) -> u32 {
    unsafe { (*ctx).rt.events.len() as u32 }
}

extern "C" fn jit_try_reuse_boundary(ctx: *mut JitExecState<'_>, rule_id: u32) -> u32 {
    let st = unsafe { &mut *ctx };
    st.try_reuse_boundary(rule_id as u16) as u32
}

extern "C" fn jit_boundary_hook(ctx: *mut JitExecState<'_>, op_tag: u32, rule_id: u32) {
    let st = unsafe { &mut *ctx };
    match op_tag {
        0 => st.enter_boundary(rule_id as u16),
        1 => st.exit_boundary(),
        2 => {
            let _ = st.try_reuse_boundary(rule_id as u16);
        }
        _ => {}
    }
}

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
    prev_kind: FuncId,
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
    ctx_mask_get: FuncId,
    ctx_mask_set: FuncId,
    event_mark: FuncId,
    scan_cache_lookup: FuncId,
    layout_enter: FuncId,
    layout_check: FuncId,
    layout_exit: FuncId,
    peek_flag: FuncId,
    emit_virtual: FuncId,
    recovery_op: FuncId,
    recovery_contains: FuncId,
    try_reuse_boundary: FuncId,
    boundary_hook: FuncId,
    emit_diag: FuncId,
}

fn declare_host_funcs(
    module: &mut JITModule,
    ptr_ty: Type,
) -> Result<HostFuncs, CraneliftEmitError> {
    let mut decl =
        |name: &str, params: &[Type], ret: Option<Type>| -> Result<FuncId, CraneliftEmitError> {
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
        prev_kind: decl("jit_prev_kind", &[ptr_ty], Some(types::I32))?,
        peek_kind: decl("jit_peek_kind", &[ptr_ty, types::I32], Some(types::I32))?,
        peek_text_eq: decl(
            "jit_peek_text_eq",
            &[ptr_ty, types::I32, types::I32],
            Some(types::I32),
        )?,
        bump: decl("jit_bump", &[ptr_ty, types::I32, types::I32], None)?,
        emit_missing: decl("jit_emit_missing", &[ptr_ty], None)?,
        emit_empty: decl("jit_emit_empty", &[ptr_ty], None)?,
        start_node: decl(
            "jit_start_node",
            &[ptr_ty, types::I32, types::I32, types::I32],
            Some(types::I32),
        )?,
        finish_node: decl("jit_finish_node", &[ptr_ty], None)?,
        precede: decl(
            "jit_precede",
            &[ptr_ty, types::I32, types::I32],
            Some(types::I32),
        )?,
        checkpoint: decl("jit_checkpoint", &[ptr_ty], Some(types::I32))?,
        rollback: decl("jit_rollback", &[ptr_ty, types::I32], None)?,
        reshape_events: decl("jit_reshape_events", &[ptr_ty, types::I32, types::I32], None)?,
        src_byte: decl("jit_src_byte", &[ptr_ty, types::I32], Some(types::I32))?,
        src_slice_eq: decl(
            "jit_src_slice_eq",
            &[ptr_ty, types::I32, types::I32],
            Some(types::I32),
        )?,
        table_load: decl(
            "jit_table_load",
            &[ptr_ty, types::I32, types::I32],
            Some(types::I32),
        )?,
        scan_simd: decl(
            "jit_scan_simd",
            &[
                ptr_ty,
                types::I32,
                types::I32,
                types::I32,
                types::I32,
                types::I32,
            ],
            Some(types::I32),
        )?,
        lex_mode_get: decl("jit_lex_mode_get", &[ptr_ty], Some(types::I32))?,
        lex_mode_set: decl("jit_lex_mode_set", &[ptr_ty, types::I32], None)?,
        ctx_mask_get: decl("jit_ctx_mask_get", &[ptr_ty], Some(types::I32))?,
        ctx_mask_set: decl("jit_ctx_mask_set", &[ptr_ty, types::I32], None)?,
        event_mark: decl("jit_event_mark", &[ptr_ty], Some(types::I32))?,
        scan_cache_lookup: decl("jit_scan_cache_lookup", &[ptr_ty], Some(types::I32))?,
        layout_enter: decl(
            "jit_layout_enter",
            &[ptr_ty, types::I32, types::I32, types::I32],
            Some(types::I32),
        )?,
        layout_check: decl(
            "jit_layout_check",
            &[ptr_ty, types::I32, types::I32, types::I32],
            Some(types::I32),
        )?,
        layout_exit: decl("jit_layout_exit", &[ptr_ty, types::I32], None)?,
        peek_flag: decl(
            "jit_peek_flag",
            &[ptr_ty, types::I32, types::I32],
            Some(types::I32),
        )?,
        emit_virtual: decl(
            "jit_emit_virtual",
            &[ptr_ty, types::I32, types::I32, types::I32],
            None,
        )?,
        recovery_op: decl(
            "jit_recovery_op",
            &[ptr_ty, types::I32, types::I32, types::I32],
            None,
        )?,
        recovery_contains: decl("jit_recovery_contains", &[ptr_ty, types::I32], Some(types::I32))?,
        try_reuse_boundary: decl(
            "jit_try_reuse_boundary",
            &[ptr_ty, types::I32],
            Some(types::I32),
        )?,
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
    rule_func_ptrs: BTreeMap<u16, (*const u8, Option<LirType>)>,
    dfa: CompiledDfa,
    dfa_simd: Vec<JitSimdSelfLoop>,
    mode_dfas: Vec<CompiledDfa>,
    mode_dfa_simds: Vec<Vec<JitSimdSelfLoop>>,
    token_meta: Vec<Option<JitTokenMeta>>,
    delimited_metas: Vec<JitTokenMeta>,
    static_texts: BTreeMap<u16, String>,
    has_ws_trivia: bool,
    has_nl_trivia: bool,
    has_lexical_asi: bool,
    asi_token: u16,
    asi_triggers: Vec<u16>,
    non_erased_boundary_rules: Vec<u16>,
    delim_open_kinds: Vec<u16>,
    delim_close_kinds: Vec<u16>,
    tables: Vec<Vec<u32>>,
    strings: Vec<String>,
    pub sem_fact_tables: Arc<OwnedSemFactTables>,
    pub language_name: String,
}

unsafe impl Send for CraneliftJitModule {}
unsafe impl Sync for CraneliftJitModule {}

impl Drop for CraneliftJitModule {
    fn drop(&mut self) {
        let _ = &self.module;
    }
}

pub fn compiled_to_owned_sem_tables(compiled: &CompiledGrammarIr) -> OwnedSemFactTables {
    OwnedSemFactTables {
        language_name: compiled.language_name.clone(),
        grammar_hash_hex: compiled.grammar_hash_hex.clone(),
        trait_impls: compiled
            .sem_tables
            .trait_impls
            .iter()
            .map(|ti| {
                let schema = compiled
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
        scope_rules: compiled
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
                    CompiledScopeAction::Raw { desc } => {
                        OwnedScopeAction::Raw { desc: desc.clone() }
                    }
                },
            })
            .collect(),
        typing_rules: compiled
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
    let _ = flag_builder.set("opt_level", "speed");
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
    reg!(jit_prev_kind);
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
    reg!(jit_ctx_mask_get);
    reg!(jit_ctx_mask_set);
    reg!(jit_event_mark);
    reg!(jit_scan_cache_lookup);
    reg!(jit_layout_enter);
    reg!(jit_layout_check);
    reg!(jit_layout_exit);
    reg!(jit_peek_flag);
    reg!(jit_emit_virtual);
    reg!(jit_recovery_op);
    reg!(jit_recovery_contains);
    reg!(jit_try_reuse_boundary);
    reg!(jit_boundary_hook);
    reg!(jit_emit_diag);

    let mut module = JITModule::new(jit_builder);
    let ptr_ty = module.target_config().pointer_type();
    let host = declare_host_funcs(&mut module, ptr_ty)?;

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

        let mut local_host = BTreeMap::new();
        macro_rules! imp {
            ($k:ident) => {
                local_host.insert(
                    stringify!($k),
                    module.declare_func_in_func(host.$k, &mut ctx.func),
                );
            };
        }
        imp!(enter_call);
        imp!(exit_call);
        imp!(consume_fuel);
        imp!(trap);
        imp!(current_pos);
        imp!(prev_kind);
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
        imp!(ctx_mask_get);
        imp!(ctx_mask_set);
        imp!(event_mark);
        imp!(scan_cache_lookup);
        imp!(layout_enter);
        imp!(layout_check);
        imp!(layout_exit);
        imp!(peek_flag);
        imp!(emit_virtual);
        imp!(recovery_op);
        imp!(recovery_contains);
        imp!(try_reuse_boundary);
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
        emitter.emit_stmt_slice(&f.body);
        if !emitter.terminated {
            emitter
                .builder
                .ins()
                .call(emitter.host["exit_call"], &[emitter.ctx_val]);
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

    let mut rule_func_ptrs = BTreeMap::new();
    for f in &lir.functions {
        if f.rule_kind != 0 && f.params.is_empty() && !rule_func_ptrs.contains_key(&f.rule_kind) {
            let ptr = module.get_finalized_function(func_ids[&f.name]);
            rule_func_ptrs.insert(f.rule_kind, (ptr, f.ret));
        }
    }

    let mut token_meta: Vec<Option<JitTokenMeta>> = Vec::new();
    let mut delimited_metas = Vec::new();
    let mut static_texts = BTreeMap::new();
    let mut has_ws_trivia = false;
    let mut has_nl_trivia = false;
    let mut non_erased_boundary_rules = Vec::new();
    let mut delim_open_kinds = Vec::new();
    let mut delim_close_kinds = Vec::new();
    let (dfa, mode_dfas, sem_fact_tables) = if let Some(c) = compiled {
        for t in &c.tokens {
            if let Some(s) = &t.static_text {
                static_texts.insert(t.kind, s.clone());
                if matches!(s.as_str(), "(" | "[" | "{") {
                    delim_open_kinds.push(t.kind);
                } else if matches!(s.as_str(), ")" | "]" | "}") {
                    delim_close_kinds.push(t.kind);
                }
            }
            if t.is_trivia && t.trivia_kind == 0 {
                has_ws_trivia = true;
            }
            if t.is_trivia && t.trivia_kind == 1 {
                has_nl_trivia = true;
            }
            let meta = JitTokenMeta {
                kind: t.kind,
                is_trivia: t.is_trivia,
                is_virtual: t.is_virtual,
                trivia_kind: t.trivia_kind,
                has_newline: t.has_newline,
                newline_if_contains: t.newline_if_contains.clone(),
                is_dynamic: t.static_text.is_none() && !t.is_trivia && !t.is_virtual,
                delimited: t.delimited.clone(),
            };
            if meta.delimited.is_some() {
                delimited_metas.push(meta.clone());
            }
            let k = t.kind as usize;
            if k >= token_meta.len() {
                token_meta.resize(k + 1, None);
            }
            token_meta[k] = Some(meta);
        }
        for r in &c.rules {
            if let Some((is_erased, _)) = &r.boundary_target
                && !*is_erased
            {
                non_erased_boundary_rules.push(r.syntax_kind);
            }
        }
        let mdfas = c.modes.iter().map(|m| m.dfa.clone()).collect();
        let sem = Arc::new(compiled_to_owned_sem_tables(c));
        (c.dfa.clone(), mdfas, sem)
    } else {
        (
            CompiledDfa {
                states: Vec::new(),
                non_ascii_next: Vec::new(),
                xid_start_next: Vec::new(),
                xid_continue_next: Vec::new(),
                accept: Vec::new(),
            },
            Vec::new(),
            Arc::new(OwnedSemFactTables {
                language_name: lir.language_name.clone(),
                ..Default::default()
            }),
        )
    };

    let dfa_simd = compute_dfa_simd_hints(&dfa);
    let mode_dfa_simds: Vec<Vec<JitSimdSelfLoop>> =
        mode_dfas.iter().map(compute_dfa_simd_hints).collect();

    Ok(CraneliftJitModule {
        module,
        root_ptr,
        root_ret,
        rule_func_ptrs,
        dfa,
        dfa_simd,
        mode_dfas,
        mode_dfa_simds,
        token_meta,
        delimited_metas,
        static_texts,
        has_ws_trivia,
        has_nl_trivia,
        has_lexical_asi: lir.has_lexical_asi,
        asi_token: lir.asi_token,
        asi_triggers: lir.asi_triggers.clone(),
        non_erased_boundary_rules,
        delim_open_kinds,
        delim_close_kinds,
        tables: lir.tables.clone(),
        strings: lir.strings.clone(),
        sem_fact_tables,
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
    #[cfg(all(target_arch = "x86_64", target_os = "macos"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "riscv64", target_os = "linux"))]
    {
        "riscv64-unknown-linux-gnu"
    }
    #[cfg(all(target_arch = "s390x", target_os = "linux"))]
    {
        "s390x-unknown-linux-gnu"
    }
    #[cfg(not(any(
        all(target_arch = "x86_64", target_os = "windows"),
        all(target_arch = "x86_64", target_os = "linux"),
        all(target_arch = "x86_64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "macos"),
        all(target_arch = "aarch64", target_os = "linux"),
        all(target_arch = "riscv64", target_os = "linux"),
        all(target_arch = "s390x", target_os = "linux"),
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
    fn emit_stmt_slice(&mut self, stmts: &[LirStmt]) {
        let mut i = 0usize;
        while i < stmts.len() && !self.terminated {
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
                    let r = self.i32_const(*rule_id as i64);
                    let reuse_call = self
                        .builder
                        .ins()
                        .call(self.host["try_reuse_boundary"], &[self.ctx_val, r]);
                    let reused = self.builder.inst_results(reuse_call)[0];
                    let parse_blk = self.builder.create_block();
                    let after_blk = self.builder.create_block();
                    self.builder
                        .ins()
                        .brif(reused, after_blk, &[], parse_blk, &[]);

                    self.builder.switch_to_block(parse_blk);
                    self.builder.seal_block(parse_blk);
                    self.terminated = false;
                    let enter_tag = self.i32_const(0);
                    let r2 = self.i32_const(*rule_id as i64);
                    self.builder
                        .ins()
                        .call(self.host["boundary_hook"], &[self.ctx_val, enter_tag, r2]);
                    self.emit_stmt_slice(&stmts[i + 1..j]);
                    if !self.terminated {
                        let exit_tag = self.i32_const(1);
                        let r3 = self.i32_const(*rule_id as i64);
                        self.builder.ins().call(
                            self.host["boundary_hook"],
                            &[self.ctx_val, exit_tag, r3],
                        );
                        self.builder.ins().jump(after_blk, &[]);
                    }

                    self.builder.switch_to_block(after_blk);
                    self.builder.seal_block(after_blk);
                    self.terminated = false;
                    i = j + 1;
                    continue;
                }
            }
            self.emit_stmt(&stmts[i]);
            i += 1;
        }
    }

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
                self.emit_stmt_slice(body);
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
                let prev_ev_var = self.builder.declare_var(types::I32);
                self.builder.ins().jump(header_blk, &[]);

                self.builder.switch_to_block(header_blk);
                let one = self.i64_const(1);
                let fc = self
                    .builder
                    .ins()
                    .call(self.host["consume_fuel"], &[self.ctx_val, one]);
                let has_fuel = self.builder.inst_results(fc)[0];
                let body_blk = self.builder.create_block();
                self.builder
                    .ins()
                    .brif(has_fuel, body_blk, &[], exit_blk, &[]);

                self.builder.switch_to_block(body_blk);
                self.builder.seal_block(body_blk);
                let pc = self
                    .builder
                    .ins()
                    .call(self.host["current_pos"], &[self.ctx_val]);
                let prev_pos = self.builder.inst_results(pc)[0];
                self.builder.def_var(prev_pos_var, prev_pos);
                let ec = self
                    .builder
                    .ins()
                    .call(self.host["prev_kind"], &[self.ctx_val]);
                let prev_pk = self.builder.inst_results(ec)[0];
                self.builder.def_var(prev_ev_var, prev_pk);

                self.labels.push((*label, exit_blk));
                self.emit_stmt_slice(body);
                self.labels.pop();

                if !self.terminated {
                    let pc2 = self
                        .builder
                        .ins()
                        .call(self.host["current_pos"], &[self.ctx_val]);
                    let cur_pos = self.builder.inst_results(pc2)[0];
                    let saved_pos = self.builder.use_var(prev_pos_var);
                    let same_pos = self.builder.ins().icmp(IntCC::Equal, cur_pos, saved_pos);

                    let ec2 = self
                        .builder
                        .ins()
                        .call(self.host["prev_kind"], &[self.ctx_val]);
                    let cur_pk = self.builder.inst_results(ec2)[0];
                    let saved_pk = self.builder.use_var(prev_ev_var);
                    let same_pk = self.builder.ins().icmp(IntCC::Equal, cur_pk, saved_pk);

                    let stalled = self.builder.ins().band(same_pos, same_pk);
                    self.builder
                        .ins()
                        .brif(stalled, exit_blk, &[], header_blk, &[]);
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
                self.emit_stmt_slice(then_body);
                if !self.terminated {
                    self.builder.ins().jump(merge_blk, &[]);
                }

                self.builder.switch_to_block(else_blk);
                self.builder.seal_block(else_blk);
                self.terminated = false;
                self.emit_stmt_slice(else_body);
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
                    self.emit_stmt_slice(body);
                    if !self.terminated {
                        self.builder.ins().jump(merge_blk, &[]);
                    }
                }

                self.builder.switch_to_block(next_check);
                self.builder.seal_block(next_check);
                self.terminated = false;
                self.emit_stmt_slice(default);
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
                self.builder
                    .ins()
                    .call(self.host["exit_call"], &[self.ctx_val]);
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
                self.builder
                    .ins()
                    .call(self.host["trap"], &[self.ctx_val, c]);
                self.builder
                    .ins()
                    .call(self.host["exit_call"], &[self.ctx_val]);
                emit_default_ret(self.builder, self.ret_ty);
                self.terminated = true;
            }
            LirStmt::LexModeSet(mode_id) => {
                let m = self.i32_const(*mode_id as i64);
                self.builder
                    .ins()
                    .call(self.host["lex_mode_set"], &[self.ctx_val, m]);
            }
            LirStmt::LexModeRestore(local_idx) => {
                let v = self.builder.use_var(self.vars[*local_idx as usize]);
                let m = self.coerce_int(v, types::I32);
                self.builder
                    .ins()
                    .call(self.host["lex_mode_set"], &[self.ctx_val, m]);
            }
            LirStmt::CtxMaskSet(e) => {
                let v = self.emit_expr(e);
                let v32 = self.coerce_int(v, types::I32);
                self.builder
                    .ins()
                    .call(self.host["ctx_mask_set"], &[self.ctx_val, v32]);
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
                let call = self
                    .builder
                    .ins()
                    .call(self.host["precede"], &[self.ctx_val, m32, k]);
                let new_m = self.builder.inst_results(call)[0];
                let target_ty = lir_ty(self.var_tys[*marker_local as usize]);
                let coerced = self.coerce_int(new_m, target_ty);
                self.builder.def_var(self.vars[*marker_local as usize], coerced);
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
            LirExpr::CtxMaskGet => {
                let c = self
                    .builder
                    .ins()
                    .call(self.host["ctx_mask_get"], &[self.ctx_val]);
                self.builder.inst_results(c)[0]
            }
            LirExpr::EventMark => {
                let c = self
                    .builder
                    .ins()
                    .call(self.host["event_mark"], &[self.ctx_val]);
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
    #[inline]
    pub fn static_text(&self, kind: u16) -> Option<&str> {
        self.static_texts.get(&kind).map(String::as_str)
    }

    fn invoke_fn_ptr(&self, ptr: *const u8, ret: Option<LirType>, st: &mut JitExecState<'_>) {
        unsafe {
            let ctx_ptr: *mut JitExecState<'_> = st;
            match ret {
                None => {
                    let f: extern "C" fn(*mut JitExecState<'_>) = core::mem::transmute(ptr);
                    f(ctx_ptr);
                }
                Some(LirType::U32) => {
                    let f: extern "C" fn(*mut JitExecState<'_>) -> u32 = core::mem::transmute(ptr);
                    let _ = f(ctx_ptr);
                }
                Some(LirType::U64) => {
                    let f: extern "C" fn(*mut JitExecState<'_>) -> u64 = core::mem::transmute(ptr);
                    let _ = f(ctx_ptr);
                }
            }
        }
    }

    pub fn run(&self, source: &str, fuel: u64) -> JitRunOutput {
        self.run_with_reuse(source, None, fuel)
    }

    pub fn run_with_reuse(
        &self,
        source: &str,
        reuse: Option<(&BoundaryTable, u32, isize)>,
        fuel: u64,
    ) -> JitRunOutput {
        let mut st = JitExecState::new(source, self, None, reuse, fuel);
        self.invoke_fn_ptr(self.root_ptr, self.root_ret, &mut st);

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

        let events = st.rt.events;
        let trap = st.rt.trap;
        let layout_stack = st.rt.layout_stack;
        let lex_mode = st.rt.lex_mode;

        let tree = if !st.rt.boundary_metas.is_empty() || !st.rt.reused_boundaries.is_empty() {
            let dv = TreeSink::build_dual_view(
                source,
                &events,
                &st.rt.boundary_metas,
                &st.rt.reused_boundaries,
                TreeSinkConfig::simple(|_| None),
            );
            st.diags.extend(dv.diagnostics);
            LigninFileTree {
                live_root: dv.live_root,
                erased_skeleton: dv.erased_skeleton,
                skeleton_ast_ids: dv.skeleton_ast_ids,
                boundaries: dv.boundaries,
                diagnostics: st.diags.clone().into(),
            }
        } else {
            let built = TreeSink::build(source, &events, TreeSinkConfig::simple(|_| None));
            st.diags.extend(built.diagnostics);
            LigninFileTree {
                live_root: built.subtree.clone(),
                erased_skeleton: built.subtree,
                skeleton_ast_ids: Arc::new(built.ast_ids),
                boundaries: Arc::new(BoundaryTable::default()),
                diagnostics: st.diags.clone().into(),
            }
        };

        JitRunOutput {
            events,
            diags: st.diags,
            layout_stack,
            lex_mode,
            trap,
            tree,
        }
    }

    pub fn run_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &ParseBoundaryState,
        termination: BoundaryTermination,
        fuel: u64,
    ) -> BoundaryParseOutput<ParseBoundaryState> {
        let mut st = JitExecState::new(slice, self, Some(entry_state), None, fuel);
        let (ptr, ret) = self
            .rule_func_ptrs
            .get(&rule_id.0)
            .copied()
            .unwrap_or((self.root_ptr, self.root_ret));
        self.invoke_fn_ptr(ptr, ret, &mut st);

        let had_root_finish = st
            .rt
            .events
            .last()
            .is_some_and(|e| e.tag() == lignin_syntax::EventTag::Finish);
        if had_root_finish {
            st.rt.events.pop();
        }
        st.flush_trivia_until(st.bytes.len());
        if had_root_finish {
            st.rt.finish_node();
        }

        let new_end = TextSize(st.pos as u32);
        let exit_state = ParseBoundaryState {
            lex_mode: lignin_base::LexModeId(st.rt.lex_mode),
            ctx_mask: st.rt.ctx_mask,
            prev_kind: st.rt.prev_kind,
            layout_stack: st.rt.layout_stack.iter().copied().collect(),
        };
        let popped_col = st.last_popped_col;
        let consumed = slice.get(..st.pos).unwrap_or(slice);
        let (has_self_attr_write, local_imports) = scan_boundary_meta(consumed);
        let actual_term = match popped_col {
            Some(col) => BoundaryTermination::LayoutDedent { body_min_col: col },
            None if matches!(termination, BoundaryTermination::SingleLineSuite)
                && !consumed.contains('\n') =>
            {
                BoundaryTermination::SingleLineSuite
            }
            None => BoundaryTermination::ExplicitDelimiter,
        };
        let built = TreeSink::build(slice, &st.rt.events, TreeSinkConfig::simple(|_| None));
        st.diags.extend(built.diagnostics);

        BoundaryParseOutput {
            subtree: built.subtree,
            ast_ids: Arc::new(built.ast_ids),
            new_end,
            exit_state,
            termination: actual_term,
            popped_col,
            has_self_attr_write,
            local_imports,
            diagnostics: st.diags.into_boxed_slice(),
            boundary_id: BoundaryId::ROOT,
            rule_id,
        }
    }

    pub fn run_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: TemplateSigil,
        fuel: u64,
    ) -> Result<TemplateGreenArena, TemplateError> {
        let open = sigil.open.as_ref();
        let close = sigil.close.as_ref();
        if open.is_empty() {
            return Err(TemplateError {
                message: "empty template sigil".into(),
            });
        }
        let mut rewritten = String::with_capacity(snippet.len() + 32);
        let mut placeholders: Vec<(String, String)> = Vec::new();
        let mut rest = snippet;
        while let Some(idx) = rest.find(open) {
            rewritten.push_str(&rest[..idx]);
            let after_open = &rest[idx + open.len()..];
            let (var_name, consumed) = if close.is_empty() {
                let end = after_open
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                (&after_open[..end], end)
            } else if let Some(cend) = after_open.find(close) {
                (&after_open[..cend], cend + close.len())
            } else {
                return Err(TemplateError {
                    message: format!("unclosed template sigil `{close}`").into(),
                });
            };
            if var_name.is_empty() {
                rewritten.push_str(open);
                rest = after_open;
                continue;
            }
            let ph = format!("__lignin_meta_{}__", placeholders.len());
            placeholders.push((ph.clone(), var_name.to_string()));
            rewritten.push_str(&ph);
            rest = &after_open[consumed..];
        }
        rewritten.push_str(rest);

        let mut st = JitExecState::new(&rewritten, self, None, None, fuel);
        let (ptr, ret) = if rule_id.0 == 0 {
            (self.root_ptr, self.root_ret)
        } else {
            self.rule_func_ptrs
                .get(&rule_id.0)
                .copied()
                .unwrap_or((self.root_ptr, self.root_ret))
        };
        self.invoke_fn_ptr(ptr, ret, &mut st);
        st.finish_trailing();
        let built = TreeSink::build(&rewritten, &st.rt.events, TreeSinkConfig::simple(|_| None));
        let ids = LocalAstIdMap::build(BoundaryId::ROOT, &built.subtree);
        let mut slots: Vec<(LocalNodeIndex, Box<str>)> = Vec::new();
        let arena = &built.subtree.arena;
        for ni in 0..arena.nodes.len() {
            let nid = lignin_base::NodeId(ni as u32);
            let Some(local) = ids.local_of(nid) else {
                continue;
            };
            for sl in arena.node_slots(nid) {
                if let lignin_syntax::DecodedSlot::LocalToken(ti) = sl.decode() {
                    let txt = arena.token_str(ti, |k| self.static_text(k));
                    if let Some((_, vname)) = placeholders.iter().find(|(ph, _)| ph == txt) {
                        slots.push((local, vname.clone().into_boxed_str()));
                    }
                }
            }
        }
        Ok(TemplateGreenArena {
            root: built.subtree,
            meta_var_slots: slots.into_boxed_slice(),
        })
    }
}

/// 位于 L4：原生端承载直接从 `.lig` 源码降低并 JIT 的第三方语言包（规格 09 §1.1）
pub struct DynamicLigLanguage {
    pub language_id: LanguageId,
    pub grammar_digest: Digest32,
    pub jit: Arc<CraneliftJitModule>,
}

impl DynamicLigLanguage {
    pub fn new(language_id: LanguageId, source_bytes: &[u8], jit: CraneliftJitModule) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(source_bytes);
        let out = hasher.finalize();
        let mut d = [0u8; 32];
        d.copy_from_slice(&out);
        Self {
            language_id,
            grammar_digest: Digest32(d),
            jit: Arc::new(jit),
        }
    }

    pub fn sem_fact_tables(&self) -> &Arc<OwnedSemFactTables> {
        &self.jit.sem_fact_tables
    }
}

impl SyntaxDriver for DynamicLigLanguage {
    fn language_id(&self) -> LanguageId {
        self.language_id
    }

    fn digest(&self) -> Digest32 {
        self.grammar_digest
    }

    fn static_token_text(&self, kind: u16) -> Option<&str> {
        self.jit.static_text(kind)
    }

    fn parse_file(&self, source: &str, reuse: Option<&DynBoundaryReuseCtx>) -> LigninFileTree {
        let fuel = 1_000_000u64.saturating_add(128 * source.len() as u64);
        let r = reuse.map(|ctx| (ctx.prev_tree.boundaries.as_ref(), ctx.edit_old_end, ctx.delta));
        self.jit.run_with_reuse(source, r, fuel).tree
    }

    fn parse_boundary(
        &self,
        rule_id: RuleId,
        slice: &str,
        entry_state: &EncodedBoundaryState,
        termination: BoundaryTermination,
    ) -> BoundaryParseOutput<EncodedBoundaryState> {
        let fuel = 1_000_000u64.saturating_add(128 * slice.len() as u64);
        let decoded = ParseBoundaryState::decode(entry_state);
        let out = self
            .jit
            .run_boundary(rule_id, slice, &decoded, termination, fuel);
        BoundaryParseOutput {
            subtree: out.subtree,
            ast_ids: out.ast_ids,
            new_end: out.new_end,
            exit_state: out.exit_state.encode(),
            termination: out.termination,
            popped_col: out.popped_col,
            has_self_attr_write: out.has_self_attr_write,
            local_imports: out.local_imports,
            diagnostics: out.diagnostics,
            boundary_id: out.boundary_id,
            rule_id: out.rule_id,
        }
    }

    fn parse_template_fragment(
        &self,
        rule_id: RuleId,
        snippet: &str,
        sigil: TemplateSigil,
    ) -> Result<TemplateGreenArena, TemplateError> {
        let fuel = 1_000_000u64.saturating_add(128 * snippet.len() as u64);
        self.jit.run_template_fragment(rule_id, snippet, sigil, fuel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lignin_grammar_ir::{LirFunction, LirLayoutMetric, LirLayoutRule};

    #[test]
    fn jit_depth_trap_and_fuel_exhaustion() {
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
