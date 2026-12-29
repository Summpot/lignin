//! The WebAssembly host ABI shared by native verification and browser/Node execution.
use lignin_base::{BoundaryId, Diagnostic, DiagnosticCode, RuleId, TextRange, TextSize};
use lignin_grammar_ir::{
    CompiledDelimited, CompiledDfa,
    runtime::{HOST_SECTION, ParserTables, TokenMeta},
};
use lignin_std::{
    LayoutCheckOutcome, LayoutMetric, LayoutRule, MisalignPolicy, check_layout_enter,
    check_layout_next, visual_cols_dual,
};
use lignin_syntax::{
    BoundaryReuseCtx, BoundaryTable, HostRuntime, LayoutFlags, LigninFileTree, ScanCacheEntry,
    TrapCode, TreeSink, TreeSinkConfig, TriviaKind, simd,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub fn read_tables(wasm: &[u8]) -> Result<ParserTables, String> {
    for section in wasmparser::Parser::new(0).parse_all(wasm) {
        if let wasmparser::Payload::CustomSection(custom) = section.map_err(|e| e.to_string())?
            && custom.name() == HOST_SECTION
        {
            return ParserTables::decode(custom.data());
        }
    }
    Err("missing language pack host tables".into())
}

pub struct WasmExecState {
    source: String,
    bytes: Vec<u8>,
    contexts: Vec<(u16, u8, bool)>,
    dfa: CompiledDfa,
    mode_dfas: Vec<CompiledDfa>,
    token_meta: Vec<Option<TokenMeta>>,
    delimited_metas: Vec<TokenMeta>,
    has_lexical_asi: bool,
    asi_token: u16,
    asi_triggers: Vec<u16>,
    anchor_slots: BTreeMap<u16, Vec<usize>>,
    boundary_rules: Vec<lignin_base::BoundaryRule<String>>,
    non_erased_boundary_rules: Vec<u16>,
    delim_open_kinds: Vec<u16>,
    delim_close_kinds: Vec<u16>,
    pos: usize,
    pub rt: HostRuntime,
    pub diags: Vec<Diagnostic>,
    predicates: Vec<lignin_base::peg::Op>,
    tables: Vec<Vec<u32>>,
    strings: Vec<String>,
    pub static_kinds: BTreeMap<u16, String>,
    last_popped_col: Option<u32>,
    last_scan: ScanCacheEntry,
    boundary_stack: Vec<(u32, BoundaryId, Option<u32>, usize)>,
    reuse: Option<lignin_syntax::Tier2ReuseIndex<Arc<BoundaryTable>>>,
}

impl lignin_syntax::peg::Input for WasmExecState {
    fn op(&self, pc: u32) -> Option<lignin_base::peg::Op> {
        self.predicates.get(pc as usize).copied()
    }
    fn literal(&self, id: u32) -> Option<&str> {
        self.strings.get(id as usize).map(String::as_str)
    }
    fn scan(&mut self, pos: usize, mode: u16, previous: u16) -> ScanCacheEntry {
        self.scan_next_cached(pos, mode, previous)
    }
    fn source_bytes(&self) -> &[u8] {
        &self.bytes
    }
    fn runtime(&mut self) -> &mut HostRuntime {
        &mut self.rt
    }
}

impl WasmExecState {
    pub fn new(
        tables: ParserTables,
        boundary_rules: Vec<lignin_base::BoundaryRule<String>>,
    ) -> Self {
        Self {
            source: String::new(),
            bytes: Vec::new(),
            contexts: tables.contexts,
            dfa: tables.dfa,
            mode_dfas: tables.mode_dfas,
            token_meta: {
                let mut dense = vec![
                    None;
                    tables
                        .token_meta
                        .last_key_value()
                        .map_or(0, |(&k, _)| k as usize + 1)
                ];
                for (kind, meta) in tables.token_meta {
                    dense[kind as usize] = Some(meta);
                }
                dense
            },
            delimited_metas: tables.delimited_metas,
            has_lexical_asi: tables.has_lexical_asi,
            asi_token: tables.asi_token,
            asi_triggers: tables.asi_triggers,
            anchor_slots: tables.anchor_slots,
            boundary_rules,
            non_erased_boundary_rules: tables.non_erased_boundary_rules,
            delim_open_kinds: tables.delim_open_kinds,
            delim_close_kinds: tables.delim_close_kinds,
            predicates: tables.predicates,
            tables: tables.tables,
            strings: tables.strings,
            static_kinds: tables.static_kinds,
            pos: 0,
            rt: HostRuntime::new(),
            diags: vec![],
            last_popped_col: None,
            last_scan: ScanCacheEntry::EMPTY,
            boundary_stack: vec![],
            reuse: None,
        }
    }
    pub fn reset(&mut self, source: &str, fuel: u64, reuse: Option<&BoundaryReuseCtx>) {
        self.source.clear();
        self.source.push_str(source);
        self.bytes.clear();
        self.bytes.extend_from_slice(source.as_bytes());
        self.pos = 0;
        self.rt = HostRuntime::new().with_fuel(fuel);
        self.diags.clear();
        self.last_popped_col = None;
        self.last_scan = ScanCacheEntry::EMPTY;
        self.boundary_stack.clear();
        self.reuse = reuse.map(|ctx| {
            lignin_syntax::Tier2ReuseIndex::new(
                ctx.previous.boundaries.clone(),
                ctx.range.end.0,
                ctx.delta,
            )
        });
    }
    pub fn finish(&mut self) -> LigninFileTree {
        self.finish_tree(true)
    }
    fn finish_tree(&mut self, whole_file: bool) -> LigninFileTree {
        self.reuse = None;
        let st = self;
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
        if whole_file {
            st.finish_trailing();
        }

        if !st.rt.boundary_metas.is_empty() {
            let dv = TreeSink::build_dual_view(
                &st.source,
                &st.rt.events,
                &st.rt.boundary_metas,
                &st.rt.reused_boundaries,
                TreeSinkConfig::simple(|_| None).with_contexts(&st.contexts),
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
            let built = TreeSink::build(
                &st.source,
                &st.rt.events,
                TreeSinkConfig::simple(|_| None).with_contexts(&st.contexts),
            );
            st.diags.extend(built.diagnostics);
            LigninFileTree {
                live_root: built.subtree.clone(),
                erased_skeleton: built.subtree,
                skeleton_ast_ids: Arc::new(built.ast_ids),
                boundaries: Arc::new(BoundaryTable::default()),
                diagnostics: st.diags.clone().into(),
            }
        }
    }
    // A stalled loop exits without consuming fuel, including after a zero-width ASI token.
    fn loop_head(&mut self, previous: i64) -> i64 {
        let cursor = ((self.pos as i64) << 16) | i64::from(self.rt.prev_kind);
        if cursor == previous || !self.rt.consume_fuel(1) {
            -1
        } else {
            cursor
        }
    }
    fn trap(&mut self, code: i32) {
        self.rt.trap = Some(match code {
            1 => TrapCode::DepthExceeded,
            2 => TrapCode::LayoutOverflow,
            3 => TrapCode::FuelExhausted,
            _ => TrapCode::DepthExceeded,
        });
    }
    fn previous_kind(&mut self) -> i32 {
        self.rt.prev_kind as i32
    }
    fn peek_kind(&mut self, la: i32) -> i32 {
        self.peek_token_kind(la as usize) as i32
    }
    fn peek_text_eq(&mut self, la: i32, sid: i32) -> i32 {
        self.test_token_text(la as usize, sid as u32) as i32
    }
    fn peek_flag(&mut self, la: i32, mask: i32) -> i32 {
        let flags = self.peek_entry(la as usize).layout_flags as i32;
        ((flags & mask) != 0) as i32
    }
    fn bump(&mut self, exp: i32, req: i32) {
        let e = if exp < 0 { None } else { Some(exp as u16) };
        self.bump_token(e, req != 0);
    }
    fn emit_missing(&mut self) {
        let at = self.peek_entry(0).token_start;
        self.rt.missing_child(&mut self.diags, at);
    }
    fn emit_empty(&mut self) {
        self.rt.push_empty();
    }
    fn ctx_mask_get(&mut self) -> i32 {
        self.rt.ctx_mask as i32
    }
    fn ctx_mask_set(&mut self, v: i32) {
        self.rt.ctx_mask = v as u8;
    }
    fn event_mark(&mut self) -> i32 {
        self.rt.events.len() as i32
    }
    fn emit_virtual(&mut self, kind: i32, bt: i32, tc: i32) {
        if bt != 0 {
            self.rt.push_virtual_before_trivia(kind as u16, tc as u32);
        } else {
            self.rt.push_virtual_at_token(kind as u16);
        }
    }
    fn start_node(&mut self, k: i32, il: i32, ch: i32) -> i32 {
        self.rt.start_node(k as u16, il != 0, ch as u8) as i32
    }
    fn finish_node(&mut self) {
        self.rt.finish_node();
    }
    fn precede(&mut self, m: i32, k: i32) -> i32 {
        if m as usize >= self.rt.events.len() {
            self.rt.trap = Some(TrapCode::DepthExceeded);
            return 0;
        }
        self.rt.precede(m as usize, k as u16) as i32
    }
    fn peg_matches(&mut self, pc: i32) -> i32 {
        lignin_syntax::peg::matches(self, pc as u32, self.pos) as i32
    }
    fn parse_action(&mut self, op: i32, class: i32) {
        if let Some(action) = lignin_base::peg::Action::decode(op as u32, class as u32) {
            let token = action.reads_token().then(|| self.peek_entry(0));
            self.rt.action(
                action,
                self.pos,
                self.diags.len(),
                token.map(|t| {
                    (
                        t.token_kind,
                        &self.bytes[t.token_start as usize..t.token_end as usize],
                    )
                }),
            );
        }
    }
    fn checkpoint(&mut self) -> i32 {
        self.rt.begin_branch(self.pos, self.diags.len()) as i32
    }
    fn try_commit(&mut self, id: i32) -> i32 {
        self.rt.try_commit(id as u32, self.pos, self.diags.len()) as i32
    }
    fn rollback(&mut self, id: i32) {
        if let Some(pos) = self.rt.rollback_branch(id as u32, &mut self.diags) {
            self.pos = pos;
            self.last_scan = ScanCacheEntry::EMPTY;
        }
    }
    fn reshape_events(&mut self, s: i32, op: i32) {
        self.rt
            .reshape_from_tables(s as usize, op as u16, &self.tables, &self.bytes);
    }
    fn src_byte(&mut self, off: i32) -> i32 {
        self.bytes
            .get(off as usize)
            .copied()
            .map(i32::from)
            .unwrap_or(0x100)
    }
    fn src_slice_eq(&mut self, off: i32, sid: i32) -> i32 {
        let st = self;
        let Some(s) = st.strings.get(sid as usize) else {
            return 0;
        };
        st.bytes
            .get(off as usize..)
            .is_some_and(|rest| rest.starts_with(s.as_bytes())) as i32
    }
    fn table_load(&mut self, tid: i32, idx: i32) -> i32 {
        self.tables
            .get(tid as usize)
            .and_then(|t| t.get(idx as usize))
            .copied()
            .unwrap_or(0) as i32
    }
    fn scan_simd(&mut self, tag: i32, pos: i32, b1: i32, b2: i32, b3: i32) -> i32 {
        let bytes = &self.bytes;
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
    }
    fn lex_mode_get(&mut self) -> i32 {
        self.rt.lex_mode as i32
    }
    fn lex_mode_set(&mut self, mode: i32) {
        let st = self;
        st.rt.lex_mode = mode as u16;
        st.last_scan = ScanCacheEntry::EMPTY;
    }
    fn scan_cache_lookup(&mut self) -> i32 {
        self.peek_token_kind(0) as i32
    }
    fn layout_enter(&mut self, m: i32, r: i32, open_kind: i32) -> i32 {
        let st = self;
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
    }
    fn layout_check(&mut self, m: i32, mp: i32, ct: i32) -> i32 {
        let st = self;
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
    }
    fn layout_exit(&mut self, close_kind: i32) {
        let st = self;
        if let Some(popped) = st.rt.layout_pop() {
            st.last_popped_col = Some(popped.col_primary);
            st.rt
                .push_virtual_before_trivia(close_kind as u16, popped.col_primary);
        }
    }
    fn recovery_op(&mut self, tag: i32, arg: i32, lg: i32) {
        let st = self;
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
                    if lg != 0
                        && bal == 0
                        && !st.rt.layout_stack.is_empty()
                        && re.has_preceding_newline()
                    {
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
                    st.bump_token(None, false);
                }
                if started_bogus {
                    st.rt.finish_node();
                }
            }
            _ => {}
        }
    }
    fn recovery_contains(&mut self, k: i32) -> i32 {
        self.rt.recovery_contains(k as u16) as i32
    }
    fn try_reuse_boundary(&mut self, rule: i32) -> i32 {
        let (Some(reuse), Ok(rule)) = (&mut self.reuse, u16::try_from(rule)) else {
            return 0;
        };
        let Some(end) = reuse.try_skip(
            &mut self.rt,
            self.pos,
            self.bytes.len(),
            RuleId(rule),
            |events| {
                let parent = self
                    .boundary_stack
                    .last()
                    .map_or(BoundaryId::ROOT, |&(_, b, _, _)| b);
                let (owner, key) =
                    lignin_syntax::abi::boundary_anchor(events, &self.bytes, |kind| {
                        self.anchor_slots.get(&kind).map(Vec::as_slice)
                    });
                (!self.non_erased_boundary_rules.contains(&owner)).then_some((parent, owner, key))
            },
        ) else {
            return 0;
        };
        self.pos = end;
        self.last_scan = ScanCacheEntry::EMPTY;
        1
    }
    fn boundary_hook(&mut self, t: i32, r: i32) {
        let st = self;
        match t {
            0 => st.enter_boundary(r as u16),
            1 => st.exit_boundary(),
            2 => {
                st.try_reuse_boundary(r);
            }
            _ => {}
        }
    }
    fn emit_diag(&mut self, code: i32, mid: i32) {
        let st = self;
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
                    (dfa.next_unicode(st, ch), ch.len_utf8())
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
            self.source[pos..]
                .chars()
                .next()
                .map_or(1, |c| c.len_utf8())
        };
        (0x0FFD, pos + step)
    }

    fn trivia_kind_of(&self, kind: u16) -> Option<TriviaKind> {
        let m = self
            .token_meta
            .get(kind as usize)
            .and_then(Option::as_ref)?;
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
        let Some(m) = self.token_meta.get(kind as usize).and_then(Option::as_ref) else {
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
        self.token_meta
            .get(kind as usize)
            .and_then(Option::as_ref)
            .is_some_and(|m| m.is_virtual)
    }

    fn is_dynamic(&self, kind: u16) -> bool {
        self.token_meta
            .get(kind as usize)
            .and_then(Option::as_ref)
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
        while cur < len {
            let (k, end) = self.raw_scan_at(cur, mode);
            if let Some(tk) = self.trivia_kind_of(k) {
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
            // Lookahead may have cached this token before its predecessor
            // was consumed. The scan starts at that predecessor's end.
            if pos != 0 && cur == pos {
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

    fn peek_token_kind(&mut self, offset: usize) -> u16 {
        self.peek_entry(offset).token_kind
    }

    fn test_token_text(&mut self, offset: usize, str_id: u32) -> bool {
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
        let (owner, anchor_key) =
            lignin_syntax::abi::boundary_anchor(&self.rt.events, &self.bytes, |kind| {
                self.anchor_slots.get(&kind).map(Vec::as_slice)
            });
        let bid = self.rt.next_boundary_id(parent_bid, owner, anchor_key);
        let es = self.rt.snapshot_boundary_state(self.pos as u32);
        let prev_pop = self.last_popped_col.take();
        let is_erased = !self.non_erased_boundary_rules.contains(&owner);
        let mid =
            self.rt
                .enter_boundary(bid, RuleId(rule_id), is_erased, false, self.pos as u32, es);
        self.boundary_stack.push((mid, bid, prev_pop, self.pos));
    }

    fn exit_boundary(&mut self) {
        if let Some((mid, _bid, prev_pop, _start_pos)) = self.boundary_stack.pop() {
            let xs = self.rt.snapshot_boundary_state(self.pos as u32);
            let popped = self.last_popped_col;
            self.rt.collect_boundary_metadata(
                mid,
                &self.source,
                self.pos,
                popped,
                &self.boundary_rules,
            );
            self.rt.exit_boundary(mid, self.pos as u32, xs, popped);
            self.last_popped_col = prev_pop;
        }
    }

    fn bump_token(&mut self, expected: Option<u16>, required: bool) {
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
            self.rt.push_virtual_before_trivia(e.token_kind, u32::MAX);
            self.rt.prev_kind = e.next_prev_kind;
            return;
        }
        if (e.token_start as usize) > self.pos {
            self.flush_trivia_until(e.token_start as usize);
        }
        if self.is_virtual(e.token_kind) {
            self.rt.push_virtual_before_trivia(e.token_kind, u32::MAX);
        } else {
            let dyn_text = self.is_dynamic(e.token_kind);
            if e.token_kind == 0x0FFD {
                self.diags.push(Diagnostic::error(
                    DiagnosticCode::LEX_ERROR,
                    "unexpected character",
                    TextRange::new(TextSize(e.token_start), TextSize(e.token_end)),
                ));
            }
            self.rt.push_token(
                e.token_kind,
                e.token_start,
                e.token_end - e.token_start,
                dyn_text,
            );
        }
        self.pos = e.token_end as usize;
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
        _ => LayoutMetric::DualTab8,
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

macro_rules! host_imports {
    ($link:ident)=>{
        $link!(loop_head(previous: i64) -> i64);
        $link!(trap(code: i32));
        $link!(previous_kind() -> i32);
        $link!(peek_kind(la: i32) -> i32);
        $link!(peek_text_eq(la: i32, sid: i32) -> i32);
        $link!(peek_flag(la: i32, mask: i32) -> i32);
        $link!(bump(exp: i32, req: i32));
        $link!(emit_missing());
        $link!(emit_empty());
        $link!(ctx_mask_get() -> i32);
        $link!(ctx_mask_set(v: i32));
        $link!(event_mark() -> i32);
        $link!(emit_virtual(kind: i32, bt: i32, tc: i32));
        $link!(start_node(k: i32, il: i32, ch: i32) -> i32);
        $link!(finish_node());
        $link!(precede(m: i32, k: i32) -> i32);
        $link!(peg_matches(pc: i32) -> i32);
        $link!(parse_action(op: i32, class: i32));
        $link!(checkpoint() -> i32);
        $link!(try_commit(id: i32) -> i32);
        $link!(rollback(id: i32));
        $link!(reshape_events(s: i32, op: i32));
        $link!(src_byte(off: i32) -> i32);
        $link!(src_slice_eq(off: i32, sid: i32) -> i32);
        $link!(table_load(tid: i32, idx: i32) -> i32);
        $link!(scan_simd(tag: i32, pos: i32, b1: i32, b2: i32, b3: i32) -> i32);
        $link!(lex_mode_get() -> i32);
        $link!(lex_mode_set(mode: i32));
        $link!(scan_cache_lookup() -> i32);
        $link!(layout_enter(m: i32, r: i32, open_kind: i32) -> i32);
        $link!(layout_check(m: i32, mp: i32, ct: i32) -> i32);
        $link!(layout_exit(close_kind: i32));
        $link!(recovery_op(tag: i32, arg: i32, lg: i32));
        $link!(recovery_contains(k: i32) -> i32);
        $link!(try_reuse_boundary(rule: i32) -> i32);
        $link!(boundary_hook(t: i32, r: i32));
        $link!(emit_diag(code: i32, mid: i32));

    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn run_wasm_module(
    wasm_bytes: &[u8],
    source: &str,
    fuel: u64,
    reuse: Option<&BoundaryReuseCtx>,
) -> Result<(WasmExecState, LigninFileTree), String> {
    use wasmtime::{Caller, Engine, Linker, Module, Store};
    let mut cfg = wasmtime::Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).map_err(|e| e.to_string())?;
    let module = Module::new(&engine, wasm_bytes).map_err(|e| e.to_string())?;
    let mut linker = Linker::new(&engine);
    macro_rules! link {
        ($name:ident($($arg:ident:$ty:ty),*) $(-> $ret:ty)?)=>{
            linker.func_wrap("lignin_host",stringify!($name),|mut caller:Caller<'_,WasmExecState>,$($arg:$ty),*| $(-> $ret)? {
                caller.data_mut().$name($($arg),*)
            }).map_err(|e|e.to_string())?;
        }
    }
    host_imports!(link);
    let semantics = crate::inspect_wasm_language_pack(wasm_bytes)
        .map_err(|e| e.to_string())?
        .sem_tables
        .ok_or("missing semantic tables")?;
    let mut state = WasmExecState::new(read_tables(wasm_bytes)?, semantics.boundary_rules);
    state.reset(source, fuel, reuse);
    let mut store = Store::new(&engine, state);
    store
        .set_fuel(1_000_000u64.saturating_add(fuel.saturating_mul(512)))
        .map_err(|e| e.to_string())?;
    let inst = linker
        .instantiate(&mut store, &module)
        .map_err(|e| e.to_string())?;
    let entry = inst
        .get_typed_func::<(), ()>(&mut store, "parse_root")
        .map_err(|e| e.to_string())?;
    entry.call(&mut store, ()).map_err(|e| e.to_string())?;
    let mut state = store.into_data();
    let tree = state.finish();
    Ok((state, tree))
}

#[cfg(target_arch = "wasm32")]
pub mod js;
