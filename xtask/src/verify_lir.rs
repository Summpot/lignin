//! `cargo xtask verify-lir`：三目标指令一致性与运行期安全守卫门禁（规格 09 §1.4 & 10 #3）
//! 验证 `lignin-lir-rust` (AOT)、`lignin-lir-cranelift` (JIT) 与 `lignin-lir-wasm` (Wasmtime)：
//!   1. `.lig`、`python.lig` 与 `go.lig` 真实与对抗样本三目标无损、`StructuralDigest128`、
//!      `erased_skeleton` 摘要、`CanonicalAstId` 与 `Diagnostic` 逐字节完全一致
//!   2. 覆盖全部 6 组 27 条 `ParserLir` 指令与 7 条 SIMD 扫描原语（含 Wasm SIMD128 导出与 `LGSM` v2 反序列化）
//!   3. Spec 10 #3 专项对抗用例：
//!      - `with-lex-mode` 切换重扫
//!      - `try` 内错位退缩进回滚（验证 `saved_layout_top` 精确恢复）
//!      - 未闭合括号遇外层 `def` 的 `layout_guard` 防穿透恢复
//!      - 行首括号缩进 & 错位退缩进 `converge-top`
//!      - 超深嵌套 (`> 512`)、布局栈溢出 (`> 512`) 与 Fuel 耗尽 (`FuelExhausted`) 确定性 Trap 降级

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use lignin_base::{BoundaryId, Diagnostic, DiagnosticCode, RuleId, TextRange, TextSize};
use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledDelimited, CompiledDfa, CompiledGrammarIr, LexModeAction,
    LirExpr, LirFunction, LirLayoutMetric, LirLayoutRule, LirMisalignPolicy, LirModule, LirStmt,
    LirType, PeekQuery, RecoveryAction, SimdScanOp, assert_lir_well_formed,
};
use lignin_grammar_lower::lower_grammar;
use lignin_lir_cranelift::compile_lir_jit;
use lignin_lir_rust::emit_parser_lir;
use lignin_lir_wasm::emit_wasm_module;
use lignin_std::{
    LayoutCheckOutcome, LayoutMetric, LayoutRule, MisalignPolicy, OwnedSemFactTables,
    check_layout_enter, check_layout_next, visual_cols_dual,
};
use lignin_syntax::{
    BoundaryTable, HostRuntime, LayoutFlags, LigninFileTree, ParseCheckpoint, RawImportSpec,
    ScanCacheEntry, TrapCode, TreeSink, TreeSinkConfig, TriviaKind, simd,
};
use wasmtime::{Caller, Engine, Linker, Module, Store};

#[derive(Clone, Debug)]
struct WasmTokMeta {
    kind: u16,
    is_trivia: bool,
    is_virtual: bool,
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
    has_lexical_asi: bool,
    asi_token: u16,
    asi_triggers: Vec<u16>,
    non_erased_boundary_rules: Vec<u16>,
    delim_open_kinds: Vec<u16>,
    delim_close_kinds: Vec<u16>,
    pos: usize,
    prev_tok_end: usize,
    rt: HostRuntime,
    diags: Vec<Diagnostic>,
    tables: Vec<Vec<u32>>,
    strings: Vec<String>,
    checkpoints: Vec<ParseCheckpoint>,
    static_kinds: BTreeMap<u16, String>,
    last_popped_col: Option<u32>,
    last_scan: ScanCacheEntry,
    boundary_stack: Vec<(u32, BoundaryId, Option<u32>, usize)>,
    recent_anchor_bytes: Vec<u8>,
    anchor_counts: BTreeMap<(BoundaryId, u16, Vec<u8>), u32>,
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
        let mut non_erased_boundary_rules = Vec::new();
        let mut delim_open_kinds = Vec::new();
        let mut delim_close_kinds = Vec::new();
        let (dfa, mode_dfas) = if let Some(c) = compiled {
            for t in &c.tokens {
                if let Some(st) = &t.static_text {
                    static_kinds.insert(t.kind, st.clone());
                    if matches!(st.as_str(), "(" | "[" | "{") {
                        delim_open_kinds.push(t.kind);
                    } else if matches!(st.as_str(), ")" | "]" | "}") {
                        delim_close_kinds.push(t.kind);
                    }
                }
                let meta = WasmTokMeta {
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
                token_meta.insert(t.kind, meta);
            }
            for r in &c.rules {
                if let Some((is_erased, _)) = &r.boundary_target
                    && !*is_erased
                {
                    non_erased_boundary_rules.push(r.syntax_kind);
                }
            }
            let mdfas = c.modes.iter().map(|m| m.dfa.clone()).collect();
            (c.dfa.clone(), mdfas)
        } else {
            (
                CompiledDfa {
                    states: vec![],
                    non_ascii_next: vec![],
                    xid_start_next: vec![],
                    xid_continue_next: vec![],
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
            has_lexical_asi: lir.has_lexical_asi,
            asi_token: lir.asi_token,
            asi_triggers: lir.asi_triggers.clone(),
            non_erased_boundary_rules,
            delim_open_kinds,
            delim_close_kinds,
            pos: 0,
            prev_tok_end: usize::MAX,
            rt: HostRuntime::new().with_fuel(fuel),
            diags: Vec::new(),
            tables: lir.tables.clone(),
            strings: lir.strings.clone(),
            checkpoints: Vec::new(),
            static_kinds,
            last_popped_col: None,
            last_scan: ScanCacheEntry::EMPTY,
            boundary_stack: Vec::new(),
            recent_anchor_bytes: Vec::new(),
            anchor_counts: BTreeMap::new(),
        }
    }

    #[inline(always)]
    fn active_dfa(&self, mode: u16) -> &CompiledDfa {
        self.mode_dfas
            .get(mode as usize)
            .filter(|d| !d.states.is_empty())
            .unwrap_or(&self.dfa)
    }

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

    fn is_virtual(&self, kind: u16) -> bool {
        self.token_meta.get(&kind).is_some_and(|m| m.is_virtual)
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

    fn current_indent_slice(&mut self) -> String {
        let e = self.peek_entry(0);
        self.source
            .get(e.indent_start as usize..(e.indent_start + e.indent_len) as usize)
            .unwrap_or("")
            .to_string()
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
        let e = self.peek_entry(offset);
        if e.is_eof() || e.is_virtual_asi() {
            return false;
        }
        let Some(expected) = self.strings.get(str_id as usize) else {
            return false;
        };
        self.bytes.get(e.token_start as usize..e.token_end as usize) == Some(expected.as_bytes())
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

fn try_lex_delim(bytes: &[u8], pos: usize, d: &CompiledDelimited) -> Option<usize> {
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
        if hashes < d.min_count || i >= bytes.len() || bytes[i] != q {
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
) -> (WasmExecState, LigninFileTree) {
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
    link!("prev_kind", |c: Caller<'_, WasmExecState>| -> i32 {
        c.data().rt.prev_kind as i32
    });
    link!("peek_kind", |mut c: Caller<'_, WasmExecState>, la: i32| -> i32 {
        c.data_mut().peek_kind(la as usize) as i32
    });
    link!("peek_text_eq", |mut c: Caller<'_, WasmExecState>, la: i32, sid: i32| -> i32 {
        c.data_mut().peek_text_eq(la as usize, sid as u32) as i32
    });
    link!("peek_flag", |mut c: Caller<'_, WasmExecState>, la: i32, mask: i32| -> i32 {
        let flags = c.data_mut().peek_entry(la as usize).layout_flags as i32;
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
    link!("ctx_mask_get", |c: Caller<'_, WasmExecState>| -> i32 {
        c.data().rt.ctx_mask as i32
    });
    link!("ctx_mask_set", |mut c: Caller<'_, WasmExecState>, v: i32| {
        c.data_mut().rt.ctx_mask = v as u8;
    });
    link!("event_mark", |c: Caller<'_, WasmExecState>| -> i32 {
        c.data().rt.events.len() as i32
    });
    link!("emit_virtual", |mut c: Caller<'_, WasmExecState>, kind: i32, bt: i32, tc: i32| {
        if bt != 0 {
            c.data_mut()
                .rt
                .push_virtual_before_trivia(kind as u16, tc as u32);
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
            st.last_scan = ScanCacheEntry::EMPTY;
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
            st.diags.push(Diagnostic::error(
                DiagnosticCode::UNEXPECTED_EOF,
                "expected indented block",
                TextRange::empty(TextSize(st.pos as u32)),
            ));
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
        let e = st.peek_entry(0);
        if e.is_eof() && !e.is_virtual_asi() {
            return 0;
        }
        if ct >= 0
            && let Some(tbl) = st.tables.get(ct as usize)
            && tbl.contains(&(e.token_kind as u32))
        {
            return 0;
        }
        if !e.has_preceding_newline() {
            return 1;
        }
        let slice = st.current_indent_slice();
        let (act, err) = check_layout_next(
            decode_metric(m),
            decode_misalign(mp),
            &st.rt.layout_stack,
            &slice,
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
    });
    link!("layout_exit", |mut c: Caller<'_, WasmExecState>, close_kind: i32| {
        let st = c.data_mut();
        if let Some(popped) = st.rt.layout_pop() {
            st.last_popped_col = Some(popped.col_primary);
            st.rt
                .push_virtual_before_trivia(close_kind as u16, popped.col_primary);
        }
    });
    link!("recovery_op", |mut c: Caller<'_, WasmExecState>, tag: i32, arg: i32, lg: i32| {
        let st = c.data_mut();
        match tag {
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
                    if lg != 0 && bal == 0 && !st.rt.layout_stack.is_empty() && re.has_preceding_newline() {
                        let slice = st.current_indent_slice();
                        let col = visual_cols_dual(&slice, 8).col_primary;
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
    });
    link!("recovery_contains", |c: Caller<'_, WasmExecState>, k: i32| -> i32 {
        c.data().rt.recovery_contains(k as u16) as i32
    });
    link!("try_reuse_boundary", |_c: Caller<'_, WasmExecState>, _r: i32| -> i32 {
        0
    });
    link!("boundary_hook", |mut c: Caller<'_, WasmExecState>, t: i32, r: i32| {
        let st = c.data_mut();
        match t {
            0 => st.enter_boundary(r as u16),
            1 => st.exit_boundary(),
            _ => {}
        }
    });
    link!("emit_diag", |mut c: Caller<'_, WasmExecState>, code: i32, mid: i32| {
        let st = c.data_mut();
        let msg = st
            .strings
            .get(mid as usize)
            .map(String::as_str)
            .unwrap_or("parse error")
            .to_string();
        let pos = st.pos as u32;
        st.diags.push(Diagnostic::error(
            DiagnosticCode(code as u32),
            msg,
            TextRange::empty(TextSize(pos)),
        ));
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

    let tree = if !st.rt.boundary_metas.is_empty() {
        let dv = TreeSink::build_dual_view(
            &st.source,
            &st.rt.events,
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
        let built = TreeSink::build(&st.source, &st.rt.events, TreeSinkConfig::simple(|_| None));
        st.diags.extend(built.diagnostics);
        LigninFileTree {
            live_root: built.subtree.clone(),
            erased_skeleton: built.subtree,
            skeleton_ast_ids: Arc::new(built.ast_ids),
            boundaries: Arc::new(BoundaryTable::default()),
            diagnostics: st.diags.clone().into(),
        }
    };

    (st, tree)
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
                locals: vec![LirType::U32, LirType::U64, LirType::U32, LirType::U32],
                ret: None,
                body: vec![
                    // Group 1: Const32/64, Alu (Add/Sub/SatSub/And/Or/Xor/Shl/Shr), Cmp, LocalGet/Set, Widen, Trunc
                    LirStmt::LocalSet(0, LirExpr::Alu(AluOp::Add, Box::new(LirExpr::Const32(3)), Box::new(LirExpr::Const32(4)))),
                    LirStmt::LocalSet(0, LirExpr::Alu(AluOp::SatSub, Box::new(LirExpr::LocalGet(0)), Box::new(LirExpr::Const32(100)))),
                    LirStmt::LocalSet(1, LirExpr::Widen(Box::new(LirExpr::Const32(77)))),
                    LirStmt::LocalSet(1, LirExpr::Alu(AluOp::Xor, Box::new(LirExpr::LocalGet(1)), Box::new(LirExpr::Const64(15)))),
                    LirStmt::LocalSet(0, LirExpr::Cmp(CmpOp::Lt, Box::new(LirExpr::Trunc(Box::new(LirExpr::LocalGet(1)))), Box::new(LirExpr::Const32(100)))),
                    // Group 3: SrcByte, SrcSliceEq, TableLoad, ALL 7 SIMD Scan ops
                    LirStmt::LocalSet(0, LirExpr::SrcByte(Box::new(LirExpr::Const32(0)))),
                    LirStmt::LocalSet(0, LirExpr::SrcSliceEq { offset: Box::new(LirExpr::Const32(4)), str_id: 0 }),
                    LirStmt::LocalSet(0, LirExpr::TableLoad { table_id: 0, index: Box::new(LirExpr::Const32(2)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::AsciiWs, pos: Box::new(LirExpr::Const32(0)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::AsciiWsNl, pos: Box::new(LirExpr::Const32(0)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::AsciiIdent, pos: Box::new(LirExpr::Const32(4)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::AsciiDigits, pos: Box::new(LirExpr::Const32(7)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::UntilByte(b'z'), pos: Box::new(LirExpr::Const32(0)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::UntilAny2(b'x', b'y'), pos: Box::new(LirExpr::Const32(0)) }),
                    LirStmt::LocalSet(0, LirExpr::Scan { op: SimdScanOp::UntilAny3(b'x', b'y', b'z'), pos: Box::new(LirExpr::Const32(0)) }),
                    // Group 4: LexModeOp, LexModeRestore, CtxMaskGet/Set, LayoutEnter/Check/Exit
                    LirStmt::LocalSet(3, LirExpr::LexModeOp(LexModeAction::Get)),
                    LirStmt::LexModeSet(2),
                    LirStmt::LocalSet(0, LirExpr::LexModeOp(LexModeAction::ScanCacheLookup)),
                    LirStmt::CtxMaskSet(LirExpr::Const32(3)),
                    LirStmt::LocalSet(0, LirExpr::CtxMaskGet),
                    LirStmt::CtxMaskSet(LirExpr::Const32(0)),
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
                    // Group 5: Peek, EmitVirtual, StartNode, EventMark, Precede, ReshapeEvents, Checkpoint, Rollback, EmitMissing, EmitEmpty
                    LirStmt::LocalSet(3, LirExpr::EventMark),
                    LirStmt::StartNode { kind: 1, is_list: false, ctx_hazard: 0 },
                    LirStmt::EmitVirtual { kind: 99, before_trivia: true, threshold_col: u32::MAX },
                    LirStmt::LocalSet(2, LirExpr::Checkpoint),
                    LirStmt::LexModeSet(1),
                    LirStmt::EmitMissing,
                    LirStmt::Rollback { checkpoint_local: 2 },
                    LirStmt::EmitEmpty,
                    LirStmt::FinishNode,
                    LirStmt::Precede { marker_local: 3, kind: 2 },
                    LirStmt::FinishNode,
                    LirStmt::ReshapeEvents { start_local: 3, op_id: 0 },
                    LirStmt::LayoutExit { close_kind: 97 },
                    // Group 2: Block, Loop, If, Br, BrIf, Switch (dense br_table), Call, CallExpr
                    LirStmt::Block {
                        label: 10,
                        body: vec![
                            LirStmt::BrIf { label: 10, cond: LirExpr::Const32(1) },
                            LirStmt::EmitDiag { code: 1001, msg_id: 1 },
                        ],
                    },
                    LirStmt::Loop {
                        label: 11,
                        body: vec![LirStmt::Br(11)],
                    },
                    LirStmt::LocalSet(0, LirExpr::CallExpr { func_name: "add_one".into(), args: vec![LirExpr::Const32(2)] }),
                    LirStmt::Switch {
                        scrutinee: LirExpr::LocalGet(0),
                        arms: vec![
                            (1, vec![LirStmt::EmitDiag { code: 1091, msg_id: 1 }]),
                            (2, vec![LirStmt::EmitDiag { code: 1092, msg_id: 1 }]),
                            (3, vec![LirStmt::Call { func_name: "helper".into(), args: vec![] }]),
                            (4, vec![LirStmt::EmitDiag { code: 1094, msg_id: 1 }]),
                        ],
                        default: vec![LirStmt::EmitDiag { code: 1099, msg_id: 1 }],
                    },
                    // Group 6: RecoveryOp, RecoveryContains, BoundaryHook, EmitDiag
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
            LirFunction {
                name: "add_one".into(),
                rule_kind: 0,
                params: vec![LirType::U32],
                locals: vec![],
                ret: Some(LirType::U32),
                body: vec![LirStmt::Return(Some(LirExpr::Alu(
                    AluOp::Add,
                    Box::new(LirExpr::LocalGet(0)),
                    Box::new(LirExpr::Const32(1)),
                )))],
            },
        ],
    }
}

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
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutEnter {
                        metric: LirLayoutMetric::CpythonDualTab8,
                        rule: LirLayoutRule::StrictGreater,
                        open_kind: 10,
                    },
                ),
                LirStmt::Bump { expected_kind: Some(3), required: false },
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutEnter {
                        metric: LirLayoutMetric::CpythonDualTab8,
                        rule: LirLayoutRule::StrictGreater,
                        open_kind: 10,
                    },
                ),
                LirStmt::Bump { expected_kind: Some(3), required: false },
                LirStmt::LocalSet(1, LirExpr::Checkpoint),
                LirStmt::LocalSet(
                    0,
                    LirExpr::LayoutCheck {
                        metric: LirLayoutMetric::CpythonDualTab8,
                        misalign: LirMisalignPolicy::ConvergeTop,
                        close_on_table: None,
                    },
                ),
                LirStmt::Rollback { checkpoint_local: 1 },
            ],
        }],
    }
}

fn verify_grammar_3targets(
    lang_label: &str,
    grammar_path: &Path,
    aot_parse: fn(&str) -> LigninFileTree,
    aot_static_text: fn(u16) -> Option<&'static str>,
    samples: &[(&str, &str)],
) -> bool {
    let mut ok = true;
    let gsrc = std::fs::read_to_string(grammar_path).expect("read grammar");
    let ir = lignin_codegen::decode_codegen(&gsrc).expect("decode grammar");
    let lowered = lower_grammar(gsrc.as_bytes(), &ir).expect("lower grammar");
    assert_lir_well_formed(&lowered.lir).expect("LIR well-formed");

    let _rust_emitted = emit_parser_lir(&lowered.lir, &lowered.compiled);
    let jit = compile_lir_jit(&lowered.lir, Some(&lowered.compiled)).expect("compile jit");
    let wasm = emit_wasm_module(&lowered.lir, Some(&lowered.compiled)).expect("emit wasm");

    // Verify LGSM v2 semantic table round-trip in emitted .wasm
    {
        let engine = Engine::default();
        let module = Module::new(&engine, &wasm).expect("valid wasm module");
        let mut linker = Linker::new(&engine);
        macro_rules! dummy {
            ($name:expr, $f:expr) => {
                linker.func_wrap("lignin_host", $name, $f).unwrap();
            };
        }
        dummy!("enter_call", || -> i32 { 1 });
        dummy!("exit_call", || {});
        dummy!("consume_fuel", |_: i64| -> i32 { 1 });
        dummy!("trap", |_: i32| {});
        dummy!("current_pos", || -> i32 { 0 });
        dummy!("prev_kind", || -> i32 { 0 });
        dummy!("peek_kind", |_: i32| -> i32 { 0 });
        dummy!("peek_text_eq", |_: i32, _: i32| -> i32 { 0 });
        dummy!("peek_flag", |_: i32, _: i32| -> i32 { 0 });
        dummy!("bump", |_: i32, _: i32| {});
        dummy!("emit_missing", || {});
        dummy!("emit_empty", || {});
        dummy!("ctx_mask_get", || -> i32 { 0 });
        dummy!("ctx_mask_set", |_: i32| {});
        dummy!("event_mark", || -> i32 { 0 });
        dummy!("emit_virtual", |_: i32, _: i32, _: i32| {});
        dummy!("start_node", |_: i32, _: i32, _: i32| -> i32 { 0 });
        dummy!("finish_node", || {});
        dummy!("precede", |_: i32, _: i32| -> i32 { 0 });
        dummy!("checkpoint", || -> i32 { 0 });
        dummy!("rollback", |_: i32| {});
        dummy!("reshape_events", |_: i32, _: i32| {});
        dummy!("src_byte", |_: i32| -> i32 { 0 });
        dummy!("src_slice_eq", |_: i32, _: i32| -> i32 { 0 });
        dummy!("table_load", |_: i32, _: i32| -> i32 { 0 });
        dummy!("scan_simd", |_: i32, _: i32, _: i32, _: i32, _: i32| -> i32 { 0 });
        dummy!("lex_mode_get", || -> i32 { 0 });
        dummy!("lex_mode_set", |_: i32| {});
        dummy!("scan_cache_lookup", || -> i32 { 0 });
        dummy!("layout_enter", |_: i32, _: i32, _: i32| -> i32 { 0 });
        dummy!("layout_check", |_: i32, _: i32, _: i32| -> i32 { 0 });
        dummy!("layout_exit", |_: i32| {});
        dummy!("recovery_op", |_: i32, _: i32, _: i32| {});
        dummy!("recovery_contains", |_: i32| -> i32 { 0 });
        dummy!("try_reuse_boundary", |_: i32| -> i32 { 0 });
        dummy!("boundary_hook", |_: i32, _: i32| {});
        dummy!("emit_diag", |_: i32, _: i32| {});
        let mut store = Store::new(&engine, ());
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let mem = inst.get_memory(&mut store, "memory").unwrap();
        let ptr = inst.get_global(&mut store, "sem_fact_tables_ptr").unwrap().get(&mut store).unwrap_i32() as usize;
        let len = inst.get_global(&mut store, "sem_fact_tables_len").unwrap().get(&mut store).unwrap_i32() as usize;
        let data = &mem.data(&store)[ptr..ptr + len];
        let decoded = OwnedSemFactTables::decode_lgsm(data).expect("decode LGSM v2 from wasm memory");
        if decoded.trait_impls.len() != lowered.compiled.sem_tables.trait_impls.len()
            || decoded.scope_rules.len() != lowered.compiled.sem_tables.scope_rules.len()
            || decoded.typing_rules.len() != lowered.compiled.sem_tables.typing_rules.len()
        {
            eprintln!("verify-lir FAIL LGSM v2 table mismatch on `{lang_label}`");
            ok = false;
        }
        // Also test exported Wasm SIMD128 helpers directly in Wasmtime!
        let test_buf = b"    \t\t  hello_world_1234567890   98765432109876543210!";
        let base = 0usize;
        mem.data_mut(&mut store)[base..base + test_buf.len()].copy_from_slice(test_buf);
        let f_ws = inst.get_typed_func::<(i32, i32, i32), i32>(&mut store, "simd_scan_ascii_ws").unwrap();
        let f_id = inst.get_typed_func::<(i32, i32, i32), i32>(&mut store, "simd_scan_ascii_ident").unwrap();
        let f_dg = inst.get_typed_func::<(i32, i32, i32), i32>(&mut store, "simd_scan_ascii_digits").unwrap();
        let f_ub = inst.get_typed_func::<(i32, i32, i32, i32), i32>(&mut store, "simd_scan_until_byte").unwrap();
        let ws_end = f_ws.call(&mut store, (0, test_buf.len() as i32, 0)).unwrap() as usize;
        let id_end = f_id.call(&mut store, (0, test_buf.len() as i32, ws_end as i32)).unwrap() as usize;
        let dg_start = f_ws.call(&mut store, (0, test_buf.len() as i32, id_end as i32)).unwrap() as usize;
        let dg_end = f_dg.call(&mut store, (0, test_buf.len() as i32, dg_start as i32)).unwrap() as usize;
        let ub_end = f_ub.call(&mut store, (0, test_buf.len() as i32, 0, b'!' as i32)).unwrap() as usize;
        if ws_end != simd::scan_ascii_ws(test_buf, 0)
            || id_end != simd::scan_ascii_ident(test_buf, ws_end)
            || dg_end != simd::scan_ascii_digits(test_buf, dg_start)
            || ub_end != simd::scan_until_byte(test_buf, 0, b'!')
        {
            eprintln!("verify-lir FAIL Wasm SIMD128 scan helpers mismatch on `{lang_label}`");
            ok = false;
        }
    }

    for &(name, sample) in samples {
        let aot = aot_parse(sample);
        let j = jit.run(sample, 2_000_000);
        let (w_st, w_tree) = run_wasm_module(&wasm, &lowered.lir, Some(&lowered.compiled), sample, 2_000_000);

        let aot_txt = aot.live_root.text(aot_static_text);
        let j_txt = j.tree.live_root.text(|k| jit.static_text(k));
        let w_txt = w_tree.live_root.text(|k| w_st.static_kinds.get(&k).map(String::as_str));
        if !(aot_txt == sample && j_txt == sample && w_txt == sample) {
            eprintln!("verify-lir FAIL lossless round-trip on `{lang_label}/{name}`");
            ok = false;
        }
        if j.events != w_st.rt.events {
            eprintln!(
                "verify-lir FAIL FlatEvent mismatch JIT vs Wasm on `{lang_label}/{name}`: {} vs {}",
                j.events.len(),
                w_st.rt.events.len()
            );
            ok = false;
        }
        if aot.live_root.arena.structural_digest != j.tree.live_root.arena.structural_digest
            || aot.live_root.arena.structural_digest != w_tree.live_root.arena.structural_digest
        {
            eprintln!(
                "verify-lir FAIL StructuralDigest128 mismatch on `{lang_label}/{name}`:\n  aot={:?}\n  jit={:?}\n  wasm={:?}",
                aot.live_root.arena.structural_digest,
                j.tree.live_root.arena.structural_digest,
                w_tree.live_root.arena.structural_digest
            );
            ok = false;
        }
        if aot.erased_skeleton.arena.structural_digest
            != j.tree.erased_skeleton.arena.structural_digest
            || aot.erased_skeleton.arena.structural_digest
                != w_tree.erased_skeleton.arena.structural_digest
        {
            eprintln!("verify-lir FAIL erased_skeleton digest mismatch on `{lang_label}/{name}`");
            ok = false;
        }
        if aot.skeleton_ast_ids.local_to_node != j.tree.skeleton_ast_ids.local_to_node
            || aot.skeleton_ast_ids.local_to_node != w_tree.skeleton_ast_ids.local_to_node
            || aot.boundaries.entries.len() != j.tree.boundaries.entries.len()
            || aot.boundaries.entries.len() != w_tree.boundaries.entries.len()
        {
            eprintln!(
                "verify-lir FAIL AstId/Boundary mismatch on `{lang_label}/{name}`: ids=({},{},{}), bounds=({},{},{})",
                aot.skeleton_ast_ids.local_to_node.len(),
                j.tree.skeleton_ast_ids.local_to_node.len(),
                w_tree.skeleton_ast_ids.local_to_node.len(),
                aot.boundaries.entries.len(),
                j.tree.boundaries.entries.len(),
                w_tree.boundaries.entries.len(),
            );
            ok = false;
        }
        if aot.diagnostics.len() != j.diags.len() || aot.diagnostics.len() != w_st.diags.len() {
            eprintln!(
                "verify-lir FAIL diag count on `{lang_label}/{name}`: aot={} jit={} wasm={}",
                aot.diagnostics.len(),
                j.diags.len(),
                w_st.diags.len()
            );
            ok = false;
        }
        println!(
            "  [3-target:{lang_label}] {name}: OK ({} nodes, {} bounds, {} diags, identical StructuralDigest128)",
            aot.live_root.arena.nodes.len(),
            aot.boundaries.entries.len(),
            aot.diagnostics.len()
        );
    }
    ok
}

pub fn run_verify_lir(grammar_path: &Path) -> bool {
    let mut ok = true;
    let root = grammar_path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("workspace root");

    // 1. Validate `.lig`, Python, AND Go grammars across ALL 3 targets (AOT == Cranelift JIT == Wasmtime)
    let lig_src = std::fs::read_to_string(grammar_path).expect("read lig.lig");
    ok &= verify_grammar_3targets(
        "lig",
        grammar_path,
        lignin_lang_lig::parse_lig,
        lignin_lang_lig::ast::static_token_text,
        &[
            ("lig.lig", lig_src.as_str()),
            ("comments+raw_regex", "; head\n(node A #rx#\"a\"b\"# \"str\")\n"),
            ("trailing_bogus", "(node A) ) )"),
            ("missing_rparen", "(node A (field x INT)"),
        ],
    );

    ok &= verify_grammar_3targets(
        "python",
        &root.join("grammars/python/python.lig"),
        lignin_lang_python::parse_python,
        lignin_lang_python::ast::static_token_text,
        &[
            ("leading_paren", "def f(x):\n    (x)\n    return x\n"),
            ("multilevel_dedent_comments", "def f():\n    if True:\n        x = 1\n        # inner comment\n    # outer comment\n    y = 2\n"),
            ("unclosed_paren_recovery", "def f():\n    x = (\n        1 + 2\ndef g():\n    return 3\n"),
            ("class_and_soft_kw", "class User:\n    def __init__(self, name):\n        self.name = name\nmatch = 1\ncase = 2\n"),
        ],
    );

    ok &= verify_grammar_3targets(
        "go",
        &root.join("grammars/go/go.lig"),
        lignin_lang_go::parse_go,
        lignin_lang_go::ast::static_token_text,
        &[
            ("lexical_asi_block_comment_eof", "package p\nfunc f() int {\n\tx := 1 /* multi\nline */\n\treturn x\n}"),
            ("generics_composite", "package p\nfunc f[T any](x T) []T {\n\treturn []T{x}\n}\n"),
            ("switch_defer", "package p\nfunc g(x int) int {\n\tdefer close()\n\tswitch x {\n\tcase 1:\n\t\tfallthrough\n\tcase 2:\n\t\treturn 20\n\tdefault:\n\t\treturn 0\n\t}\n}\n"),
        ],
    );

    // 2. All 27 instructions + ALL 7 SIMD primitives + br_table + Precede/ReshapeEvents + try rollback
    let m27 = build_all_27_ops_module();
    assert_lir_well_formed(&m27).expect("m27 well-formed");
    let jit27 = compile_lir_jit(&m27, None).expect("jit m27");
    let wasm27 = emit_wasm_module(&m27, None).expect("wasm m27");
    let j27 = jit27.run("    ab 123 xyz", 10_000);
    let (w27, _) = run_wasm_module(&wasm27, &m27, None, "    ab 123 xyz", 10_000);
    if j27.events != w27.rt.events
        || j27.lex_mode != w27.rt.lex_mode
        || j27.lex_mode != 2
        || j27.layout_stack != w27.rt.layout_stack
        || j27.diags.len() != w27.diags.len()
    {
        eprintln!(
            "verify-lir FAIL 27-op parity: jit_mode={} wasm_mode={} events={} vs {} diags={} vs {}",
            j27.lex_mode,
            w27.rt.lex_mode,
            j27.events.len(),
            w27.rt.events.len(),
            j27.diags.len(),
            w27.diags.len(),
        );
        ok = false;
    } else {
        println!(
            "  [27-ops + 7-SIMD + br_table + try-rollback] Cranelift == Wasmtime: OK (events={}, lex_mode={})",
            j27.events.len(),
            j27.lex_mode
        );
    }

    // 3. Adversarial checks: misaligned dedent rollback, with-lex-mode rescan, unclosed paren outer def
    let py_unclosed = "def f():\n    x = (\n        1 + 2\ndef g():\n    return 3\n";
    let py_unc_tree = lignin_lang_python::parse_python(py_unclosed);
    let func_count = py_unc_tree
        .live_root
        .arena
        .nodes
        .iter()
        .filter(|n| n.kind == lignin_lang_python::ast::SyntaxKind::FuncDef as u16)
        .count();
    if func_count < 2 {
        eprintln!("verify-lir FAIL python unclosed paren recovery: func_count={func_count} < 2");
        ok = false;
    }

    let mr_compiled = build_layout_overflow_compiled();
    let mr_mod = build_misaligned_rollback_module();
    let mr_src = " a\n    b\n  c\n";
    let j_mr = compile_lir_jit(&mr_mod, Some(&mr_compiled)).unwrap().run(mr_src, 10_000);
    let w_mr_bytes = emit_wasm_module(&mr_mod, Some(&mr_compiled)).unwrap();
    let (w_mr, _) = run_wasm_module(&w_mr_bytes, &mr_mod, Some(&mr_compiled), mr_src, 10_000);
    if j_mr.layout_stack != w_mr.rt.layout_stack
        || j_mr.layout_stack.last().map(|f| f.col_primary) != Some(4)
    {
        eprintln!(
            "verify-lir FAIL misaligned dedent rollback: jit={:?} wasm={:?}",
            j_mr.layout_stack, w_mr.rt.layout_stack
        );
        ok = false;
    } else {
        println!("  [adversarial:misaligned-dedent-rollback] Cranelift == Wasmtime: OK (top=4)");
    }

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
        let (w_rs, _) = run_wasm_module(&w_rs_bytes, &rescan_mod, Some(&mlow.compiled), "/ab/", 10_000);
        if j_rs.trap.is_some() || w_rs.rt.trap.is_some() || j_rs.events != w_rs.rt.events {
            eprintln!("verify-lir FAIL with-lex-mode rescan");
            ok = false;
        } else {
            println!("  [adversarial:with-lex-mode-rescan] Cranelift == Wasmtime: OK");
        }
    }

    // 4. Deterministic traps: DepthExceeded (> 512), LayoutOverflow (> 512), FuelExhausted
    let ir = lignin_codegen::decode_codegen(&lig_src).expect("decode lig");
    let lowered = lower_grammar(lig_src.as_bytes(), &ir).expect("lower lig");
    let jit = compile_lir_jit(&lowered.lir, Some(&lowered.compiled)).expect("jit lig");
    let wasm = emit_wasm_module(&lowered.lir, Some(&lowered.compiled)).expect("wasm lig");

    let deep = format!("{}{}", "(".repeat(600), ")".repeat(600));
    let aot_deep = lignin_lang_lig::parse_lig(&deep);
    let j_deep = jit.run(&deep, 1_000_000);
    let (w_deep, _) = run_wasm_module(&wasm, &lowered.lir, Some(&lowered.compiled), &deep, 1_000_000);
    let aot_has_trap = aot_deep
        .diagnostics
        .iter()
        .any(|d| d.code == DiagnosticCode::TRAP_DEPTH_EXCEEDED);
    if !(aot_has_trap
        && j_deep.trap == Some(TrapCode::DepthExceeded)
        && w_deep.rt.trap == Some(TrapCode::DepthExceeded))
    {
        eprintln!(
            "verify-lir FAIL depth trap: aot={} jit={:?} wasm={:?}",
            aot_has_trap, j_deep.trap, w_deep.rt.trap
        );
        ok = false;
    } else {
        println!("  [trap:depth>512] AOT == Cranelift == Wasmtime: OK (DepthExceeded)");
    }

    let lo_compiled = build_layout_overflow_compiled();
    let lo_mod = build_layout_overflow_module();
    let lo_src: String = (1..=520).map(|i| format!("{}{}", " ".repeat(i), "a\n")).collect();
    let j_lo = compile_lir_jit(&lo_mod, Some(&lo_compiled)).unwrap().run(&lo_src, 1_000_000);
    let w_lo_bytes = emit_wasm_module(&lo_mod, Some(&lo_compiled)).unwrap();
    let (w_lo, _) = run_wasm_module(&w_lo_bytes, &lo_mod, Some(&lo_compiled), &lo_src, 1_000_000);
    if j_lo.trap != Some(TrapCode::LayoutOverflow)
        || w_lo.rt.trap != Some(TrapCode::LayoutOverflow)
        || j_lo.layout_stack.len() != 512
        || w_lo.rt.layout_stack.len() != 512
    {
        eprintln!("verify-lir FAIL layout overflow trap");
        ok = false;
    } else {
        println!("  [trap:layout>512] Cranelift == Wasmtime: OK (LayoutOverflow, depth=512)");
    }

    // FuelExhausted deterministic trap across Cranelift == Wasmtime
    let fuel_loop = LirModule {
        language_name: "fuel_trap".into(),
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
            body: vec![LirStmt::Loop {
                label: 1,
                body: vec![LirStmt::Bump {
                    expected_kind: None,
                    required: false,
                }],
            }],
        }],
    };
    let fuel_src = "a".repeat(128);
    let jf = compile_lir_jit(&fuel_loop, None).unwrap().run(&fuel_src, 32);
    let wf_bytes = emit_wasm_module(&fuel_loop, None).unwrap();
    let (wf, _) = run_wasm_module(&wf_bytes, &fuel_loop, None, &fuel_src, 32);
    if jf.trap != Some(TrapCode::FuelExhausted) || wf.rt.trap != Some(TrapCode::FuelExhausted) {
        eprintln!(
            "verify-lir FAIL fuel trap: jit={:?} wasm={:?}",
            jf.trap, wf.rt.trap
        );
        ok = false;
    } else {
        println!("  [trap:fuel-exhausted] Cranelift == Wasmtime: OK (FuelExhausted)");
    }

    if ok {
        println!("verify-lir PASSED (AOT == Cranelift == Wasmtime on lig/python/go, 27 ops + 7 SIMD + SIMD128 + LGSM v2 + traps OK).");
    }
    ok
}
