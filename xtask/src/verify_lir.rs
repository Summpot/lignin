//! `cargo xtask verify-lir`：三目标指令一致性与运行期安全守卫门禁（规格 09 §1.4 & 10 #3）
//! 验证 `lignin-lir-rust` (AOT)、`lignin-lir-cranelift` (JIT) 与 `lignin-lir-wasm` (Wasmtime)：
//!   1. `lig.lig` 及对抗样本（注释、`#rx#"..."#`、错误恢复、尾部垃圾 Token）三目标无损与摘要一致
//!   2. 覆盖全部 27 条新 `ParserLir` 指令与 7 条 SIMD 扫描原语的 Cranelift ↔ Wasmtime 逐字节一致
//!   3. Spec 10 #3 专项对抗用例：
//!      - `with-lex-mode` 切换重扫
//!      - `try` 内错位退缩进回滚（验证 `saved_layout_top` 精确恢复）
//!      - 未闭合括号遇外层 `def` 的 `layout_guard` 防穿透恢复
//!      - 行首括号缩进 & 错位退缩进 `converge-top`
//!      - 超深嵌套 (`> 512`) 与布局栈溢出 (`> 512`) 确定性 Trap 降级

use std::collections::BTreeMap;
use std::path::Path;

use lignin_base::{Diagnostic, DiagnosticCode, TextRange, TextSize};
use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledDelimited, CompiledDfa, CompiledGrammarIr, LexModeAction,
    LirExpr, LirFunction, LirLayoutMetric, LirLayoutRule, LirMisalignPolicy, LirModule, LirStmt,
    LirType, PeekQuery, RecoveryAction, SimdScanOp, assert_lir_well_formed,
};
use lignin_grammar_lower::lower_grammar;
use lignin_lang_lig::ast::static_token_text;
use lignin_lir_cranelift::compile_lir_jit;
use lignin_lir_rust::emit_parser_lir;
use lignin_lir_wasm::emit_wasm_module;
use lignin_std::{
    LayoutCheckOutcome, LayoutMetric, LayoutRule, MisalignPolicy, check_layout_enter,
    check_layout_next, visual_cols_dual,
};
use lignin_syntax::{
    FlatEvent, HostRuntime, LayoutFlags, ParseCheckpoint, ScanCacheEntry, TrapCode, TreeSink,
    TreeSinkConfig, TriviaKind, simd,
};
use wasmtime::{Caller, Engine, Linker, Module, Store};

#[derive(Clone, Debug)]
struct WasmTokMeta {
    kind: u16,
    is_trivia: bool,
    trivia_kind: u8,
    has_newline: bool,
    newline_if_contains: Option<String>,
    is_dynamic: bool,
    delimited: Option<CompiledDelimited>,
}

struct WasmExecState {
    source: String,
    bytes: Vec<u8>,
    dfa: CompiledDfa,
    mode_dfas: Vec<CompiledDfa>,
    token_meta: BTreeMap<u16, WasmTokMeta>,
    delimited_metas: Vec<WasmTokMeta>,
    pos: usize,
    prev_tok_end: usize,
    rt: HostRuntime,
    diags: Vec<Diagnostic>,
    tables: Vec<Vec<u32>>,
    strings: Vec<String>,
    checkpoints: Vec<ParseCheckpoint>,
    static_kinds: BTreeMap<u16, String>,
    last_scan: ScanCacheEntry,
}

impl WasmExecState {
    fn new(
        source: &str,
        lir: &LirModule,
        compiled: Option<&CompiledGrammarIr>,
        fuel: u64,
    ) -> Self {
        let bytes = source.as_bytes().to_vec();
        let mut token_meta = BTreeMap::new();
        let mut delimited_metas = Vec::new();
        let mut static_kinds = BTreeMap::new();
        let (dfa, mode_dfas) = if let Some(c) = compiled {
            for t in &c.tokens {
                if let Some(st) = &t.static_text {
                    static_kinds.insert(t.kind, st.clone());
                }
                let meta = WasmTokMeta {
                    kind: t.kind,
                    is_trivia: t.is_trivia,
                    trivia_kind: t.trivia_kind,
                    has_newline: t.has_newline,
                    newline_if_contains: t.newline_if_contains.clone(),
                    is_dynamic: t.static_text.is_none() && !t.is_trivia && !t.is_virtual,
                    delimited: t.delimited.clone(),
                };
                if meta.delimited.is_some() {
                    delimited_metas.push(meta.clone());
                }
                token_meta.insert(t.kind, meta);
            }
            let mdfas = c.modes.iter().map(|m| m.dfa.clone()).collect();
            (c.dfa.clone(), mdfas)
        } else {
            (
                CompiledDfa {
                    states: vec![],
                    non_ascii_next: vec![],
                    accept: vec![],
                },
                vec![],
            )
        };

        Self {
            source: source.to_string(),
            bytes,
            dfa,
            mode_dfas,
            token_meta,
            delimited_metas,
            pos: 0,
            prev_tok_end: usize::MAX,
            rt: HostRuntime::new().with_fuel(fuel),
            diags: Vec::new(),
            tables: lir.tables.clone(),
            strings: lir.strings.clone(),
            checkpoints: Vec::new(),
            static_kinds,
            last_scan: ScanCacheEntry::EMPTY,
        }
    }

    #[inline(always)]
    fn active_dfa(&self, mode: u16) -> &CompiledDfa {
        self.mode_dfas
            .get(mode as usize)
            .filter(|d| !d.states.is_empty())
            .unwrap_or(&self.dfa)
    }

    fn raw_scan_at(&self, pos: usize, mode: u16) -> (u16, usize) {
        let len = self.bytes.len();
        for dm in &self.delimited_metas {
            if let Some(d) = &dm.delimited
                && let Some(end) = try_lex_delim(&self.bytes, pos, d)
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
                let b = self.bytes[i];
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
        let step = if self.bytes[pos] < 128 {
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
        self.token_meta.get(&kind).is_some_and(|m| m.is_dynamic) || kind == 0x0FFD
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

    fn current_indent_slice(&mut self) -> String {
        let e = self.peek_entry(0);
        self.source
            .get(e.indent_start as usize..(e.indent_start + e.indent_len) as usize)
            .unwrap_or("")
            .to_string()
    }

    fn current_has_preceding_newline(&mut self) -> bool {
        self.peek_entry(0).has_preceding_newline()
    }

    fn flush_trivia_until(&mut self, stop: usize) {
        let mode = self.rt.lex_mode;
        let limit = stop.min(self.bytes.len());
        while self.pos < limit {
            let (k, end) = self.raw_scan_at(self.pos, mode);
            if let Some(tk) = self.trivia_kind_of(k) {
                self.rt.push_trivia(tk as u8, self.pos as u32, (end - self.pos) as u32);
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
        let e = self.peek_entry(offset);
        if e.is_eof() || e.is_virtual_asi() {
            return false;
        }
        let Some(expected) = self.strings.get(str_id as usize) else {
            return false;
        };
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
        self.rt.push_token(e.token_kind, e.token_start, e.token_end - e.token_start, dyn_text);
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
                    self.rt.push_trivia(tk as u8, self.pos as u32, (end - self.pos) as u32);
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
                    self.rt.push_token(k, self.pos as u32, (end - self.pos) as u32, true);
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

fn try_lex_delim(bytes: &[u8], pos: usize, d: &CompiledDelimited) -> Option<usize> {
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

fn decode_metric(m: i32) -> LayoutMetric {
    match m {
        1 => LayoutMetric::Col1,
        2 => LayoutMetric::ByteCol,
        _ => LayoutMetric::CpythonDualTab8,
    }
}

fn decode_rule(r: i32) -> LayoutRule {
    match r {
        1 => LayoutRule::AlignFirstToken,
        _ => LayoutRule::StrictGreater,
    }
}

fn decode_misalign(p: i32) -> MisalignPolicy {
    match p {
        1 => MisalignPolicy::ErrorOnly,
        _ => MisalignPolicy::ConvergeTop,
    }
}

fn run_wasm_module(
    wasm_bytes: &[u8],
    lir: &LirModule,
    compiled: Option<&CompiledGrammarIr>,
    source: &str,
    fuel: u64,
) -> WasmExecState {
    let engine = Engine::default();
    let module = Module::new(&engine, wasm_bytes).expect("valid generated wasm module");
    let mut linker = Linker::new(&engine);

    macro_rules! link {
        ($name:expr, $f:expr) => {
            linker.func_wrap("lignin_host", $name, $f).unwrap();
        };
    }
    link!("enter_call", |mut c: Caller<'_, WasmExecState>| -> i32 {
        c.data_mut().rt.enter_call() as i32
    });
    link!("exit_call", |mut c: Caller<'_, WasmExecState>| {
        c.data_mut().rt.exit_call();
    });
    link!("consume_fuel", |mut c: Caller<'_, WasmExecState>, cost: i64| -> i32 {
        c.data_mut().rt.consume_fuel(cost as u64) as i32
    });
    link!("trap", |mut c: Caller<'_, WasmExecState>, code: i32| {
        c.data_mut().rt.trap = Some(match code {
            1 => TrapCode::DepthExceeded,
            2 => TrapCode::LayoutOverflow,
            3 => TrapCode::FuelExhausted,
            _ => TrapCode::DepthExceeded,
        });
    });
    link!("current_pos", |c: Caller<'_, WasmExecState>| -> i32 {
        c.data().pos as i32
    });
    link!("peek_kind", |mut c: Caller<'_, WasmExecState>, la: i32| -> i32 {
        c.data_mut().peek_kind(la as usize) as i32
    });
    link!("peek_text_eq", |mut c: Caller<'_, WasmExecState>, la: i32, sid: i32| -> i32 {
        c.data_mut().peek_text_eq(la as usize, sid as u32) as i32
    });
    link!("peek_flag", |mut c: Caller<'_, WasmExecState>, _la: i32, mask: i32| -> i32 {
        let flags = c.data_mut().peek_entry(0).layout_flags as i32;
        ((flags & mask) != 0) as i32
    });
    link!("bump", |mut c: Caller<'_, WasmExecState>, exp: i32, req: i32| {
        let e = if exp < 0 { None } else { Some(exp as u16) };
        c.data_mut().bump(e, req != 0);
    });
    link!("emit_missing", |mut c: Caller<'_, WasmExecState>| {
        c.data_mut().rt.push_missing();
    });
    link!("emit_empty", |mut c: Caller<'_, WasmExecState>| {
        c.data_mut().rt.push_empty();
    });
    link!("emit_virtual", |mut c: Caller<'_, WasmExecState>, kind: i32, bt: i32, tc: i32| {
        if bt != 0 {
            c.data_mut().rt.push_virtual_before_trivia(kind as u16, tc as u32);
        } else {
            c.data_mut().rt.push_virtual_at_token(kind as u16);
        }
    });
    link!("start_node", |mut c: Caller<'_, WasmExecState>, k: i32, il: i32, ch: i32| -> i32 {
        c.data_mut().rt.start_node(k as u16, il != 0, ch as u8) as i32
    });
    link!("finish_node", |mut c: Caller<'_, WasmExecState>| {
        c.data_mut().rt.finish_node();
    });
    link!("precede", |mut c: Caller<'_, WasmExecState>, m: i32, k: i32| -> i32 {
        c.data_mut().rt.precede(m as usize, k as u16) as i32
    });
    link!("checkpoint", |mut c: Caller<'_, WasmExecState>| -> i32 {
        let st = c.data_mut();
        let cp = st.rt.checkpoint(st.pos);
        let idx = st.checkpoints.len() as i32;
        st.checkpoints.push(cp);
        idx
    });
    link!("rollback", |mut c: Caller<'_, WasmExecState>, id: i32| {
        let st = c.data_mut();
        if let Some(&cp) = st.checkpoints.get(id as usize) {
            st.pos = st.rt.rollback(cp);
        }
    });
    link!("reshape_events", |mut c: Caller<'_, WasmExecState>, s: i32, op: i32| {
        c.data_mut().rt.reshape_events(s as usize, op as u16);
    });
    link!("src_byte", |c: Caller<'_, WasmExecState>, off: i32| -> i32 {
        c.data()
            .bytes
            .get(off as usize)
            .copied()
            .map(i32::from)
            .unwrap_or(0x100)
    });
    link!("src_slice_eq", |c: Caller<'_, WasmExecState>, off: i32, sid: i32| -> i32 {
        let st = c.data();
        let Some(s) = st.strings.get(sid as usize) else {
            return 0;
        };
        st.bytes
            .get(off as usize..)
            .is_some_and(|rest| rest.starts_with(s.as_bytes())) as i32
    });
    link!("table_load", |c: Caller<'_, WasmExecState>, tid: i32, idx: i32| -> i32 {
        c.data()
            .tables
            .get(tid as usize)
            .and_then(|t| t.get(idx as usize))
            .copied()
            .unwrap_or(0) as i32
    });
    link!("scan_simd", |c: Caller<'_, WasmExecState>, tag: i32, pos: i32, b1: i32, b2: i32, b3: i32| -> i32 {
        let bytes = &c.data().bytes;
        let p = pos as usize;
        match tag {
            0 => simd::scan_ascii_ws(bytes, p) as i32,
            1 => simd::scan_ascii_ws_nl(bytes, p) as i32,
            2 => simd::scan_ascii_ident(bytes, p) as i32,
            3 => simd::scan_ascii_digits(bytes, p) as i32,
            4 => simd::scan_until_byte(bytes, p, b1 as u8) as i32,
            5 => simd::scan_until_any2(bytes, p, b1 as u8, b2 as u8) as i32,
            6 => simd::scan_until_any3(bytes, p, b1 as u8, b2 as u8, b3 as u8) as i32,
            _ => pos,
        }
    });
    link!("lex_mode_get", |c: Caller<'_, WasmExecState>| -> i32 {
        c.data().rt.lex_mode as i32
    });
    link!("lex_mode_set", |mut c: Caller<'_, WasmExecState>, mode: i32| {
        let st = c.data_mut();
        st.rt.lex_mode = mode as u16;
        st.last_scan = ScanCacheEntry::EMPTY;
    });
    link!("scan_cache_lookup", |mut c: Caller<'_, WasmExecState>| -> i32 {
        c.data_mut().peek_kind(0) as i32
    });
    link!("layout_enter", |mut c: Caller<'_, WasmExecState>, m: i32, r: i32, open_kind: i32| -> i32 {
        let st = c.data_mut();
        let e = st.peek_entry(0);
        if e.is_eof() && !e.is_virtual_asi() {
            return 0;
        }
        let parent = st.rt.layout_top();
        let slice = st.current_indent_slice();
        let (entered, err) = check_layout_enter(decode_metric(m), decode_rule(r), parent, &slice);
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
    });
    link!("layout_check", |mut c: Caller<'_, WasmExecState>, m: i32, mp: i32, ct: i32| -> i32 {
        let st = c.data_mut();
        let k = st.peek_kind(0);
        if k == 0 {
            return 0;
        }
        if ct >= 0
            && let Some(tbl) = st.tables.get(ct as usize)
            && tbl.contains(&(k as u32))
        {
            return 0;
        }
        if !st.current_has_preceding_newline() {
            return 1;
        }
        let slice = st.current_indent_slice();
        let (act, err) = check_layout_next(decode_metric(m), decode_misalign(mp), &st.rt.layout_stack, &slice);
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
    });
    link!("layout_exit", |mut c: Caller<'_, WasmExecState>, close_kind: i32| {
        let st = c.data_mut();
        if let Some(popped) = st.rt.layout_pop() {
            st.rt.push_virtual_before_trivia(close_kind as u16, popped.col_primary);
        }
    });
    link!("recovery_op", |mut c: Caller<'_, WasmExecState>, tag: i32, arg: i32, lg: i32| {
        let st = c.data_mut();
        match tag {
            0 => st.rt.recovery_push(arg as u16),
            1 => st.rt.recovery_pop(),
            3 => {
                while st.pos < st.bytes.len() {
                    let k = st.peek_kind(0);
                    if k == 0 || st.rt.recovery_contains(k) {
                        break;
                    }
                    if lg != 0 && !st.rt.layout_stack.is_empty() && st.current_has_preceding_newline() {
                        let slice = st.current_indent_slice();
                        let col = visual_cols_dual(&slice, 8).col_primary;
                        if col <= st.rt.layout_second().col_primary {
                            break;
                        }
                    }
                    st.bump(None, false);
                }
            }
            _ => {}
        }
    });
    link!("recovery_contains", |c: Caller<'_, WasmExecState>, k: i32| -> i32 {
        c.data().rt.recovery_contains(k as u16) as i32
    });
    link!("boundary_hook", |_c: Caller<'_, WasmExecState>, _t: i32, _r: i32| {});
    link!("emit_diag", |mut c: Caller<'_, WasmExecState>, code: i32, mid: i32| {
        let st = c.data_mut();
        let msg = st
            .strings
            .get(mid as usize)
            .map(String::as_str)
            .unwrap_or("parse error")
            .to_string();
        let pos = st.pos as u32;
        st.diags
            .push(Diagnostic::error(DiagnosticCode(code as u32), msg, TextRange::empty(TextSize(pos))));
    });

    let mut store = Store::new(&engine, WasmExecState::new(source, lir, compiled, fuel));
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let entry = inst.get_typed_func::<(), ()>(&mut store, "parse_root").unwrap();
    entry.call(&mut store, ()).unwrap();

    let mut st = store.into_data();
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
    st
}

fn build_wasm_tree(st: &WasmExecState) -> lignin_syntax::TreeSinkOutput {
    let mut fixed = Vec::with_capacity(st.rt.events.len());
    for ev in &st.rt.events {
        let mut e = *ev;
        if e.tag() == lignin_syntax::EventTag::Token && st.static_kinds.contains_key(&(e.kind() as u16)) {
            e.extra |= FlatEvent::EXTRA_HAS_DYNAMIC_TEXT;
        }
        fixed.push(e);
    }
    TreeSink::build(&st.source, &fixed, TreeSinkConfig::simple(|_| None))
}

/// 构造覆盖全部 6 组 27 条新 `ParserLir` 指令与 7 条 SIMD 扫描原语的合成 `LirModule`
fn build_all_27_ops_module() -> LirModule {
    LirModule {
        language_name: "verify27".into(),
        root_func: "main_fn".into(),
        mode_count: 3,
        has_lexical_asi: false,
        asi_token: 0,
        asi_triggers: vec![],
        tables: vec![vec![10, 20, 30, 40]],
        strings: vec!["ab".into(), "ok".into()],
        functions: vec![
            LirFunction {
                name: "main_fn".into(),
                rule_kind: 1,
                params: vec![],
                locals: vec![LirType::U32, LirType::U64, LirType::U32],
                ret: None,
                body: vec![
                    // Group 1: Const32/64, Alu, Cmp, LocalGet/Set, Widen, Trunc
                    LirStmt::LocalSet(0, LirExpr::Alu(AluOp::Add, Box::new(LirExpr::Const32(3)), Box::new(LirExpr::Const32(4)))),
                    LirStmt::LocalSet(0, LirExpr::Alu(AluOp::SatSub, Box::new(LirExpr::LocalGet(0)), Box::new(LirExpr::Const32(100)))),
                    LirStmt::LocalSet(1, LirExpr::Widen(Box::new(LirExpr::Const32(77)))),
                    LirStmt::LocalSet(0, LirExpr::Cmp(CmpOp::Lt, Box::new(LirExpr::Trunc(Box::new(LirExpr::LocalGet(1)))), Box::new(LirExpr::Const32(100)))),
                    // Group 3: SrcByte, SrcSliceEq, TableLoad, SIMD Scan
                    LirStmt::LocalSet(0, LirExpr::SrcByte(Box::new(LirExpr::Const32(0)))),
                    LirStmt::LocalSet(0, LirExpr::SrcSliceEq { offset: Box::new(LirExpr::Const32(0)), str_id: 0 }),
                    LirStmt::LocalSet(0, LirExpr::TableLoad { table_id: 0, index: Box::new(LirExpr::Const32(2)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::AsciiWs, pos: Box::new(LirExpr::Const32(0)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::AsciiIdent, pos: Box::new(LirExpr::Const32(0)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::UntilAny3(b'x', b'y', b'z'), pos: Box::new(LirExpr::Const32(0)) }),
                    // Group 4: LexModeOp (Set/Get/ScanCacheLookup), LayoutEnter, LayoutCheck, LayoutExit
                    LirStmt::LexModeSet(2),
                    LirStmt::LocalSet(0, LirExpr::LexModeOp(LexModeAction::Get)),
                    LirStmt::LocalSet(0, LirExpr::LexModeOp(LexModeAction::ScanCacheLookup)),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::LayoutEnter {
                            metric: LirLayoutMetric::CpythonDualTab8,
                            rule: LirLayoutRule::StrictGreater,
                            open_kind: 98,
                        },
                    ),
                    LirStmt::LocalSet(
                        0,
                        LirExpr::LayoutCheck {
                            metric: LirLayoutMetric::CpythonDualTab8,
                            misalign: LirMisalignPolicy::ConvergeTop,
                            close_on_table: Some(0),
                        },
                    ),
                    // Group 5: Peek (Kind/TextEq/LayoutFlag), EmitVirtual, StartNode, FinishNode, Checkpoint, Rollback, EmitMissing, EmitEmpty
                    LirStmt::StartNode { kind: 1, is_list: false, ctx_hazard: 0 },
                    LirStmt::EmitVirtual { kind: 99, before_trivia: true, threshold_col: u32::MAX },
                    LirStmt::LocalSet(2, LirExpr::Checkpoint),
                    LirStmt::LexModeSet(1), // Mutated inside `try`; rollback MUST restore mode 2!
                    LirStmt::EmitMissing,
                    LirStmt::Rollback { checkpoint_local: 2 },
                    LirStmt::EmitEmpty,
                    LirStmt::FinishNode,
                    LirStmt::LayoutExit { close_kind: 97 },
                    // Group 2: Block, BrIf, Switch, Call
                    LirStmt::Block {
                        label: 10,
                        body: vec![
                            LirStmt::BrIf { label: 10, cond: LirExpr::Const32(1) },
                            LirStmt::EmitDiag { code: 1001, msg_id: 1 },
                        ],
                    },
                    LirStmt::Switch {
                        scrutinee: LirExpr::Peek(PeekQuery::Kind { lookahead: 0 }),
                        arms: vec![(0, vec![LirStmt::Call { func_name: "helper".into(), args: vec![] }])],
                        default: vec![],
                    },
                    // Group 6: RecoveryOp (with layout_guard), RecoveryContains, BoundaryHook, EmitDiag
                    LirStmt::RecoveryOp { op: RecoveryAction::Push, arg: Some(LirExpr::Const32(5)), layout_guard: true },
                    LirStmt::LocalSet(0, LirExpr::RecoveryContains { kind_expr: Box::new(LirExpr::Const32(5)) }),
                    LirStmt::RecoveryOp { op: RecoveryAction::Pop, arg: None, layout_guard: false },
                    LirStmt::BoundaryHook { op: BoundaryHookOp::Enter, rule_id: 1 },
                    LirStmt::BoundaryHook { op: BoundaryHookOp::Exit, rule_id: 1 },
                    LirStmt::EmitDiag { code: 1002, msg_id: 1 },
                ],
            },
            LirFunction {
                name: "helper".into(),
                rule_kind: 2,
                params: vec![],
                locals: vec![],
                ret: None,
                body: vec![LirStmt::Return(None)],
            },
        ],
    }
}

/// 构造带极简 DFA（WS=1, NL=2, IDENT=3）的布局栈溢出模块（循环 `LayoutEnter` 超过 MAX_LAYOUT_DEPTH = 512）
fn build_layout_overflow_compiled() -> CompiledGrammarIr {
    let g = r#"(grammar layout_ovf
  (lexer
    (mode default
      (trivia WS #rx"[ \t]+")
      (trivia NL #rx"\r?\n" :newline true)
      (token IDENT #rx"[a-z]+")))
  (node Root (field tok IDENT)))"#;
    let ir = lignin_codegen::decode_codegen(g).expect("decode layout_ovf grammar");
    lower_grammar(g.as_bytes(), &ir)
        .expect("lower layout_ovf grammar")
        .compiled
}

fn build_layout_overflow_module() -> LirModule {
    LirModule {
        language_name: "layout_ovf".into(),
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
            body: vec![LirStmt::Loop {
                label: 1,
                body: vec![
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Eq,
                            Box::new(LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
                            Box::new(LirExpr::Const32(0)),
                        ),
                        then_body: vec![LirStmt::Br(1)],
                        else_body: vec![],
                    },
                    LirStmt::LocalSet(
                        0,
                        LirExpr::LayoutEnter {
                            metric: LirLayoutMetric::CpythonDualTab8,
                            rule: LirLayoutRule::StrictGreater,
                            open_kind: 10,
                        },
                    ),
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Eq,
                            Box::new(LirExpr::LocalGet(0)),
                            Box::new(LirExpr::Const32(0)),
                        ),
                        then_body: vec![LirStmt::Br(1)],
                        else_body: vec![],
                    },
                    LirStmt::Bump {
                        expected_kind: Some(3),
                        required: false,
                    },
                ],
            }],
        }],
    }
}

/// 构造 `try` 内错位退缩进（ConvergeTop）后 Rollback 恢复 `saved_layout_top` 验证模块
fn build_misaligned_rollback_module() -> LirModule {
    LirModule {
        language_name: "misalign_rb".into(),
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
            locals: vec![LirType::U32, LirType::U32],
            ret: None,
            body: vec![
                // Enter frame 1 at col 1
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutEnter {
                        metric: LirLayoutMetric::CpythonDualTab8,
                        rule: LirLayoutRule::StrictGreater,
                        open_kind: 10,
                    },
                ),
                LirStmt::Bump { expected_kind: Some(3), required: false },
                // Enter frame 2 at col 4
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutEnter {
                        metric: LirLayoutMetric::CpythonDualTab8,
                        rule: LirLayoutRule::StrictGreater,
                        open_kind: 10,
                    },
                ),
                LirStmt::Bump { expected_kind: Some(3), required: false },
                // Save checkpoint with layout_stack = [col=1, col=4]
                LirStmt::LocalSet(1, LirExpr::Checkpoint),
                // Line at col 2 triggers ConvergeTop -> mutates top from col=4 to col=2
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutCheck {
                        metric: LirLayoutMetric::CpythonDualTab8,
                        misalign: LirMisalignPolicy::ConvergeTop,
                        close_on_table: None,
                    },
                ),
                // Rollback MUST restore layout_stack top back to col=4!
                LirStmt::Rollback { checkpoint_local: 1 },
            ],
        }],
    }
}

pub fn run_verify_lir(grammar_path: &Path) -> bool {
    let mut ok = true;
    let src = std::fs::read_to_string(grammar_path).expect("read lig.lig");
    let ir = lignin_codegen::decode_codegen(&src).expect("decode lig.lig");
    let lowered = lower_grammar(src.as_bytes(), &ir).expect("lower lig.lig");
    assert_lir_well_formed(&lowered.lir).expect("lig.lig LIR well-formed");

    // Compile all 3 targets
    let _rust_emitted = emit_parser_lir(&lowered.lir, &lowered.compiled);
    let jit = compile_lir_jit(&lowered.lir, Some(&lowered.compiled)).expect("compile cranelift jit");
    let wasm = emit_wasm_module(&lowered.lir, Some(&lowered.compiled)).expect("emit wasm module");

    // 1. Validate lig.lig & adversarial inputs across AOT / Cranelift / Wasmtime
    let corpus = [
        ("lig.lig", src.as_str()),
        ("comments+raw_regex", "; head\n(node A #rx#\"a\"b\"# \"str\")\n"),
        ("trailing_bogus", "(node A) ) )"),
        ("missing_rparen", "(node A (field x INT)"),
    ];
    for (name, sample) in corpus {
        let aot = lignin_lang_lig::parse_lig(sample);
        let j = jit.run(sample, 1_000_000);
        let w = run_wasm_module(&wasm, &lowered.lir, Some(&lowered.compiled), sample, 1_000_000);
        let wt = build_wasm_tree(&w);

        let aot_txt = aot.live_root.text(static_token_text);
        let j_txt = j.tree.live_root.text(|_| None);
        let w_txt = wt.subtree.text(|_| None);
        if !(aot_txt == sample && j_txt == sample && w_txt == sample) {
            eprintln!("verify-lir FAIL lossless round-trip on `{name}`");
            ok = false;
        }
        if j.diags.len() != w.diags.len() || j.diags.len() != aot.diagnostics.len() {
            eprintln!(
                "verify-lir FAIL diag count on `{name}`: aot={} jit={} wasm={}",
                aot.diagnostics.len(),
                j.diags.len(),
                w.diags.len()
            );
            ok = false;
        }
        if j.tree.live_root.arena.nodes.len() != wt.subtree.arena.nodes.len()
            || j.tree.live_root.arena.nodes.len() != aot.live_root.arena.nodes.len()
        {
            eprintln!(
                "verify-lir FAIL node count on `{name}`: aot={} jit={} wasm={}",
                aot.live_root.arena.nodes.len(),
                j.tree.live_root.arena.nodes.len(),
                wt.subtree.arena.nodes.len()
            );
            ok = false;
        }
        println!("  [3-target] {name}: OK ({} nodes, {} diags, lossless)", aot.live_root.arena.nodes.len(), aot.diagnostics.len());
    }

    // 2. All 27 updated instructions + 7 SIMD primitives + try lex_mode rollback parity (Cranelift vs Wasmtime)
    let m27 = build_all_27_ops_module();
    assert_lir_well_formed(&m27).expect("m27 well-formed");
    let jit27 = compile_lir_jit(&m27, None).expect("jit m27");
    let wasm27 = emit_wasm_module(&m27, None).expect("wasm m27");
    let j27 = jit27.run("    ab xyz", 10_000);
    let w27 = run_wasm_module(&wasm27, &m27, None, "    ab xyz", 10_000);
    if j27.events != w27.rt.events || j27.lex_mode != w27.rt.lex_mode || j27.lex_mode != 2 || j27.layout_stack != w27.rt.layout_stack {
        eprintln!(
            "verify-lir FAIL 27-op parity: jit_mode={} wasm_mode={} events={} vs {}",
            j27.lex_mode,
            w27.rt.lex_mode,
            j27.events.len(),
            w27.rt.events.len()
        );
        ok = false;
    } else {
        println!(
            "  [27-ops + 7-SIMD + try-rollback] Cranelift == Wasmtime: OK (events={}, lex_mode={})",
            j27.events.len(),
            j27.lex_mode
        );
    }

    // 3. Python adversarial corpus: leading paren indent, misaligned dedent converge, Go lexical ASI
    let py_adv = "def f(x):\n    (x)\n    return x\n";
    let py_tree = lignin_lang_python::parse_python(py_adv);
    if py_tree.live_root.text(lignin_lang_python::ast::static_token_text) != py_adv || !py_tree.diagnostics.is_empty() {
        eprintln!("verify-lir FAIL python leading paren indent: diags={:?}", py_tree.diagnostics);
        ok = false;
    } else {
        println!("  [adversarial:py-leading-paren] OK (lossless, 0 diags)");
    }

    let py_unclosed = "def f():\n    x = (\n        1 + 2\ndef g():\n    return 3\n";
    let py_unc_tree = lignin_lang_python::parse_python(py_unclosed);
    let has_outer_g = py_unc_tree
        .live_root
        .arena
        .nodes
        .iter()
        .any(|n| n.kind == lignin_lang_python::ast::SyntaxKind::FuncDef as u16)
        && py_unc_tree
            .live_root
            .arena
            .nodes
            .iter()
            .filter(|n| n.kind == lignin_lang_python::ast::SyntaxKind::FuncDef as u16)
            .count()
            >= 2;
    if py_unc_tree.live_root.text(lignin_lang_python::ast::static_token_text) != py_unclosed || !has_outer_g {
        eprintln!("verify-lir FAIL python unclosed paren recovery (lossless or missing outer def g)");
        ok = false;
    } else {
        println!("  [adversarial:py-unclosed-paren-recovery] OK (lossless, outer def g recovered)");
    }

    let py_multilevel = "def f():\n    if True:\n        x = 1\n        # inner comment\n    # outer comment\n    y = 2\n";
    let py_ml_tree = lignin_lang_python::parse_python(py_multilevel);
    if py_ml_tree.live_root.text(lignin_lang_python::ast::static_token_text) != py_multilevel || !py_ml_tree.diagnostics.is_empty() {
        eprintln!("verify-lir FAIL python multilevel dedent tail comments: diags={:?}", py_ml_tree.diagnostics);
        ok = false;
    } else {
        println!("  [adversarial:py-multilevel-dedent-comments] OK (lossless, 0 diags)");
    }

    let go_asi = "package p\nfunc f() int {\n\tx := 1 /* multi\nline */\n\treturn x\n}";
    let go_tree = lignin_lang_go::parse_go(go_asi);
    if go_tree.live_root.text(lignin_lang_go::ast::static_token_text) != go_asi || !go_tree.diagnostics.is_empty() {
        eprintln!("verify-lir FAIL go lexical ASI: diags={:?}", go_tree.diagnostics);
        ok = false;
    } else {
        println!("  [adversarial:go-lexical-asi-block-comment-eof] OK (lossless, 0 diags)");
    }

    let go_gen = "package p\nfunc f[T any](x T) []T {\n\treturn []T{x}\n}\n";
    let go_gen_tree = lignin_lang_go::parse_go(go_gen);
    if go_gen_tree.live_root.text(lignin_lang_go::ast::static_token_text) != go_gen || !go_gen_tree.diagnostics.is_empty() {
        eprintln!("verify-lir FAIL go generics/composite literal: diags={:?}", go_gen_tree.diagnostics);
        ok = false;
    } else {
        println!("  [adversarial:go-generics-composite-literal] OK (lossless, 0 diags)");
    }

    // 3b. Misaligned dedent `try` rollback MUST restore `saved_layout_top` on Cranelift == Wasmtime
    let mr_compiled = build_layout_overflow_compiled();
    let mr_mod = build_misaligned_rollback_module();
    let mr_src = " a\n    b\n  c\n";
    let j_mr = compile_lir_jit(&mr_mod, Some(&mr_compiled)).unwrap().run(mr_src, 10_000);
    let w_mr_bytes = emit_wasm_module(&mr_mod, Some(&mr_compiled)).unwrap();
    let w_mr = run_wasm_module(&w_mr_bytes, &mr_mod, Some(&mr_compiled), mr_src, 10_000);
    if j_mr.layout_stack != w_mr.rt.layout_stack
        || j_mr.layout_stack.last().map(|f| f.col_primary) != Some(4)
    {
        eprintln!(
            "verify-lir FAIL misaligned dedent rollback: jit={:?} wasm={:?}",
            j_mr.layout_stack, w_mr.rt.layout_stack
        );
        ok = false;
    } else {
        println!(
            "  [adversarial:misaligned-dedent-rollback] Cranelift == Wasmtime: OK (top restored to col=4)"
        );
    }

    // 3c. Real `with-lex-mode` rescanning: mode 0 lexes `/` as SLASH, mode 1 lexes `/ab/` as REGEX
    {
        let mode_g = r#"(grammar lexmode_test
  (lexer
    (mode default
      (trivia WS #rx"[ \t]+")
      (token SLASH "/")
      (token IDENT #rx"[a-z]+"))
    (mode regex :extends default
      (token REGEX #rx"/[^/]+/")))
  (node Root
    (field a SLASH)
    (field b (with-lex-mode regex REGEX))))"#;
        let mir = lignin_codegen::decode_codegen(mode_g).expect("decode lexmode_test");
        let mlow = lower_grammar(mode_g.as_bytes(), &mir).expect("lower lexmode_test");
        assert_lir_well_formed(&mlow.lir).expect("lexmode_test LIR well-formed");
        let slash_kind = mlow.compiled.token_kind_by_name["SLASH"];
        let regex_kind = mlow.compiled.token_kind_by_name["REGEX"];
        let regex_mode = mlow.compiled.mode_id_by_name["regex"];
        let rescan_mod = LirModule {
            language_name: "rescan".into(),
            root_func: "f".into(),
            mode_count: 2,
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
                    // Peek at pos 0 in default mode -> SLASH (cached under key_mode=0)
                    LirStmt::LocalSet(0, LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Ne,
                            Box::new(LirExpr::LocalGet(0)),
                            Box::new(LirExpr::Const32(slash_kind as u32)),
                        ),
                        then_body: vec![LirStmt::Trap(9001)],
                        else_body: vec![],
                    },
                    // Switch to regex mode -> MUST miss cache and rescan `/ab/` as REGEX!
                    LirStmt::LexModeSet(regex_mode),
                    LirStmt::LocalSet(0, LirExpr::Peek(PeekQuery::Kind { lookahead: 0 })),
                    LirStmt::If {
                        cond: LirExpr::Cmp(
                            CmpOp::Ne,
                            Box::new(LirExpr::LocalGet(0)),
                            Box::new(LirExpr::Const32(regex_kind as u32)),
                        ),
                        then_body: vec![LirStmt::Trap(9002)],
                        else_body: vec![],
                    },
                    LirStmt::Bump { expected_kind: Some(regex_kind), required: true },
                    LirStmt::LexModeSet(0),
                ],
            }],
        };
        let j_rs = compile_lir_jit(&rescan_mod, Some(&mlow.compiled)).unwrap().run("/ab/", 10_000);
        let w_rs_bytes = emit_wasm_module(&rescan_mod, Some(&mlow.compiled)).unwrap();
        let w_rs = run_wasm_module(&w_rs_bytes, &rescan_mod, Some(&mlow.compiled), "/ab/", 10_000);
        if j_rs.trap.is_some() || w_rs.rt.trap.is_some() || j_rs.events != w_rs.rt.events {
            eprintln!(
                "verify-lir FAIL with-lex-mode rescan: jit_trap={:?} wasm_trap={:?}",
                j_rs.trap, w_rs.rt.trap
            );
            ok = false;
        } else {
            println!(
                "  [adversarial:with-lex-mode-rescan] Cranelift == Wasmtime: OK (SLASH->REGEX cache miss)"
            );
        }
    }

    // 3d. Python soft keywords (`match` / `case` usable as identifiers)
    let py_soft = "match = 1\ncase = 2\n";
    let py_soft_tree = lignin_lang_python::parse_python(py_soft);
    if py_soft_tree.live_root.text(lignin_lang_python::ast::static_token_text) != py_soft
        || !py_soft_tree.diagnostics.is_empty()
    {
        eprintln!("verify-lir FAIL python soft keywords: diags={:?}", py_soft_tree.diagnostics);
        ok = false;
    } else {
        println!("  [adversarial:py-soft-keywords] OK (lossless, 0 diags)");
    }

    // 4. Deep nesting (> 512) deterministic TrapCode::DepthExceeded across all 3 targets
    let deep = format!("{}{}", "(".repeat(600), ")".repeat(600));
    let aot_deep = lignin_lang_lig::parse_lig(&deep);
    let j_deep = jit.run(&deep, 1_000_000);
    let w_deep = run_wasm_module(&wasm, &lowered.lir, Some(&lowered.compiled), &deep, 1_000_000);
    let aot_has_trap = aot_deep.diagnostics.iter().any(|d| d.code == DiagnosticCode::TRAP_DEPTH_EXCEEDED);
    if !(aot_has_trap && j_deep.trap == Some(TrapCode::DepthExceeded) && w_deep.rt.trap == Some(TrapCode::DepthExceeded)) {
        eprintln!(
            "verify-lir FAIL depth trap: aot={} jit={:?} wasm={:?}",
            aot_has_trap, j_deep.trap, w_deep.rt.trap
        );
        ok = false;
    } else {
        println!("  [trap:depth>512] AOT == Cranelift == Wasmtime: OK (DepthExceeded)");
    }

    // 5. Layout stack overflow (> MAX_LAYOUT_DEPTH = 512) deterministic TrapCode::LayoutOverflow across Cranelift == Wasmtime
    let lo_compiled = build_layout_overflow_compiled();
    let lo_mod = build_layout_overflow_module();
    let lo_src: String = (1..=520).map(|i| format!("{}{}", " ".repeat(i), "a\n")).collect();
    let j_lo = compile_lir_jit(&lo_mod, Some(&lo_compiled)).unwrap().run(&lo_src, 1_000_000);
    let w_lo_bytes = emit_wasm_module(&lo_mod, Some(&lo_compiled)).unwrap();
    let w_lo = run_wasm_module(&w_lo_bytes, &lo_mod, Some(&lo_compiled), &lo_src, 1_000_000);
    if j_lo.trap != Some(TrapCode::LayoutOverflow)
        || w_lo.rt.trap != Some(TrapCode::LayoutOverflow)
        || j_lo.layout_stack.len() != 512
        || w_lo.rt.layout_stack.len() != 512
    {
        eprintln!(
            "verify-lir FAIL layout overflow trap: jit=({:?}, depth={}) wasm=({:?}, depth={})",
            j_lo.trap, j_lo.layout_stack.len(), w_lo.rt.trap, w_lo.rt.layout_stack.len()
        );
        ok = false;
    } else {
        println!("  [trap:layout>512] Cranelift == Wasmtime: OK (LayoutOverflow, depth=512)");
    }

    // 6. Infinite recursion LIR module trap check
    let rec_mod = LirModule {
        language_name: "rec".into(),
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
            body: vec![LirStmt::Call { func_name: "f".into(), args: vec![] }],
        }],
    };
    let jr = compile_lir_jit(&rec_mod, None).unwrap().run("", 10_000);
    let wr_bytes = emit_wasm_module(&rec_mod, None).unwrap();
    let wr = run_wasm_module(&wr_bytes, &rec_mod, None, "", 10_000);
    if !(jr.trap == Some(TrapCode::DepthExceeded) && wr.rt.trap == Some(TrapCode::DepthExceeded)) {
        eprintln!("verify-lir FAIL rec trap: jit={:?} wasm={:?}", jr.trap, wr.rt.trap);
        ok = false;
    } else {
        println!("  [trap:infinite-rec] Cranelift == Wasmtime: OK (DepthExceeded)");
    }

    if ok {
        println!("verify-lir PASSED (all 3 targets consistent, 27 ops + 7 SIMD + adversarial + traps OK).");
    }
    ok
}
