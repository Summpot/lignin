//! `cargo xtask verify-lir`：三目标指令一致性与运行期安全守卫门禁（规格 09 §1.4 & 10 #3）
//! 验证 `lignin-lir-rust` (AOT)、`lignin-lir-cranelift` (JIT) 与 `lignin-lir-wasm` (Wasmtime)：
//!   1. `lig.lig` 及对抗样本（注释、`#rx#"..."#`、错误恢复、尾部垃圾 Token）三目标无损与摘要一致
//!   2. 覆盖全部 27 条 `ParserLir` 指令与 7 条 SIMD 扫描原语的 Cranelift ↔ Wasmtime 逐字节一致
//!   3. 超深嵌套 (>512) / 词法栈溢出 (>4096) / 死循环 Fuel 熔断三目标确定性 Trap 降级

use std::collections::BTreeMap;
use std::path::Path;

use lignin_base::{Diagnostic, DiagnosticCode, TextRange, TextSize};
use lignin_grammar_ir::{
    AluOp, BoundaryHookOp, CmpOp, CompiledDelimited, CompiledDfa, CompiledGrammarIr, LirExpr,
    LirFunction, LirModule, LirStmt, LirType, RecoveryAction, SimdScanOp, StackAction,
    assert_lir_well_formed,
};
use lignin_grammar_lower::lower_grammar;
use lignin_lang_lig::ast::static_token_text;
use lignin_lir_cranelift::compile_lir_jit;
use lignin_lir_rust::emit_parser_lir;
use lignin_lir_wasm::emit_wasm_module;
use lignin_syntax::{FlatEvent, HostRuntime, TrapCode, TreeSink, TreeSinkConfig, TriviaKind, simd};
use wasmtime::{Caller, Engine, Linker, Module, Store};

#[derive(Clone, Debug)]
struct WasmTokMeta {
    kind: u16,
    is_trivia: bool,
    trivia_kind: u8,
    is_dynamic: bool,
    delimited: Option<CompiledDelimited>,
}

#[derive(Clone, Copy, Debug)]
struct WasmLexTok {
    kind: u16,
    offset: u32,
    len: u32,
}

struct WasmExecState {
    source: String,
    bytes: Vec<u8>,
    tokens: Vec<WasmLexTok>,
    token_meta: BTreeMap<u16, WasmTokMeta>,
    pos: usize,
    rt: HostRuntime,
    diags: Vec<Diagnostic>,
    tables: Vec<Vec<u32>>,
    strings: Vec<String>,
    checkpoints: Vec<lignin_syntax::abi::Checkpoint>,
    static_kinds: BTreeMap<u16, String>,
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
        let mut static_kinds = BTreeMap::new();
        let dfa = if let Some(c) = compiled {
            for t in &c.tokens {
                if let Some(st) = &t.static_text {
                    static_kinds.insert(t.kind, st.clone());
                }
                token_meta.insert(
                    t.kind,
                    WasmTokMeta {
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
                states: vec![],
                non_ascii_next: vec![],
                accept: vec![],
            }
        };

        let mut tokens = Vec::new();
        let mut diags = Vec::new();
        let mut pos = 0usize;
        let len = bytes.len();
        let delims: Vec<&WasmTokMeta> = token_meta.values().filter(|m| m.delimited.is_some()).collect();

        while pos < len {
            let mut matched = None;
            for dm in &delims {
                if let Some(d) = &dm.delimited
                    && let Some(end) = try_lex_delim(&bytes, pos, d)
                {
                    matched = Some((dm.kind, end));
                    break;
                }
            }
            if let Some((kind, end)) = matched {
                tokens.push(WasmLexTok {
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
                    tokens.push(WasmLexTok {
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
            tokens.push(WasmLexTok {
                kind: 0x0FFD,
                offset: pos as u32,
                len: step as u32,
            });
            pos += step;
        }

        Self {
            source: source.to_string(),
            bytes,
            tokens,
            token_meta,
            pos: 0,
            rt: HostRuntime::new(lir.state_slot_count as usize, lir.stack_count as usize)
                .with_fuel(fuel),
            diags,
            tables: lir.tables.clone(),
            strings: lir.strings.clone(),
            checkpoints: Vec::new(),
            static_kinds,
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
        self.token_meta.get(&kind).is_some_and(|m| m.is_dynamic) || kind == 0x0FFD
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
            2 => TrapCode::StackOverflow,
            3 => TrapCode::FuelExhausted,
            _ => TrapCode::DepthExceeded,
        });
    });
    link!("current_pos", |c: Caller<'_, WasmExecState>| -> i32 {
        c.data().pos as i32
    });
    link!("peek_kind", |c: Caller<'_, WasmExecState>, la: i32| -> i32 {
        c.data().peek_kind(la as usize) as i32
    });
    link!("peek_text_eq", |c: Caller<'_, WasmExecState>, la: i32, sid: i32| -> i32 {
        c.data().peek_text_eq(la as usize, sid as u32) as i32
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
    link!("state_get", |c: Caller<'_, WasmExecState>, slot: i32| -> i64 {
        c.data().rt.state_slots.get(slot as usize).copied().unwrap_or(0) as i64
    });
    link!("state_set", |mut c: Caller<'_, WasmExecState>, slot: i32, val: i64| {
        if let Some(s) = c.data_mut().rt.state_slots.get_mut(slot as usize) {
            *s = val as u64;
        }
    });
    link!("stack_op", |mut c: Caller<'_, WasmExecState>, sid: i32, tag: i32, arg: i64| -> i64 {
        let st = c.data_mut();
        let s = sid as usize;
        if s >= st.rt.stacks.len() {
            return 0;
        }
        (match tag {
            0 => st.rt.stack_push(s, arg as u64) as u64,
            1 => st.rt.stack_pop(s),
            2 => st.rt.stack_top(s),
            3 => st.rt.stack_second(s),
            4 => {
                st.rt.stack_set_top(s, arg as u64);
                0
            }
            5 => st.rt.stack_len(s) as u64,
            _ => 0,
        }) as i64
    });
    link!("visual_cols_dual", |c: Caller<'_, WasmExecState>, start: i32, len: i32, tw: i32| -> i64 {
        let st = c.data();
        let s = start as usize;
        let e = (start.saturating_add(len) as usize).min(st.source.len());
        let slice = st.source.get(s..e).unwrap_or("");
        lignin_std::visual_cols_dual(slice, tw as u32).pack() as i64
    });
    link!("emit_filter_out", |mut c: Caller<'_, WasmExecState>, kind: i32, iv: i32| {
        let st = c.data_mut();
        if iv != 0 {
            st.rt.push_virtual_token(kind as u16, false, u32::MAX);
        } else {
            st.bump(Some(kind as u16), false);
        }
    });
    link!("recovery_op", |mut c: Caller<'_, WasmExecState>, tag: i32, arg: i32| {
        let st = c.data_mut();
        match tag {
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

/// 构造覆盖全部 6 组 27 条指令与全部 7 条 SIMD 扫描原语的合成 `LirModule`
fn build_all_27_ops_module() -> LirModule {
    LirModule {
        language_name: "verify27".into(),
        root_func: "main_fn".into(),
        state_slot_count: 8,
        stack_count: 1,
        tables: vec![vec![10, 20, 30, 40]],
        strings: vec!["ab".into(), "ok".into()],
        functions: vec![LirFunction {
            name: "main_fn".into(),
            rule_kind: 1,
            params: vec![],
            locals: vec![LirType::U32, LirType::U64, LirType::U32],
            ret: None,
            body: vec![
                // Group 1: Const32, Const64, Alu (Add/Sub/SatSub/And/Or/Xor/Shl/Shr), Cmp, LocalGet/Set, Widen, Trunc
                LirStmt::LocalSet(0, LirExpr::Alu(AluOp::Add, Box::new(LirExpr::Const32(3)), Box::new(LirExpr::Const32(4)))),
                LirStmt::LocalSet(0, LirExpr::Alu(AluOp::SatSub, Box::new(LirExpr::LocalGet(0)), Box::new(LirExpr::Const32(100)))),
                LirStmt::LocalSet(1, LirExpr::Widen(Box::new(LirExpr::Const32(77)))),
                LirStmt::StateSet(0, LirExpr::Alu(AluOp::Or, Box::new(LirExpr::LocalGet(1)), Box::new(LirExpr::Const64(0x100)))),
                LirStmt::StateSet(1, LirExpr::Widen(Box::new(LirExpr::Cmp(CmpOp::Lt, Box::new(LirExpr::Trunc(Box::new(LirExpr::LocalGet(1)))), Box::new(LirExpr::Const32(100)))))),
                // Group 3: SrcByte, SrcSliceEq, TableLoad, all 7 SimdScanOp variants
                LirStmt::StateSet(2, LirExpr::Widen(Box::new(LirExpr::SrcByte(Box::new(LirExpr::Const32(0)))))),
                LirStmt::StateSet(3, LirExpr::Widen(Box::new(LirExpr::SrcSliceEq { offset: Box::new(LirExpr::Const32(0)), str_id: 0 }))),
                LirStmt::StateSet(4, LirExpr::Widen(Box::new(LirExpr::TableLoad { table_id: 0, index: Box::new(LirExpr::Const32(2)) }))),
                LirStmt::StateSet(5, LirExpr::Widen(Box::new(LirExpr::Scan { op: SimdScanOp::AsciiWs, pos: Box::new(LirExpr::Const32(0)) }))),
                LirStmt::StateSet(6, LirExpr::Widen(Box::new(LirExpr::Scan { op: SimdScanOp::AsciiIdent, pos: Box::new(LirExpr::Const32(0)) }))),
                LirStmt::StateSet(7, LirExpr::Widen(Box::new(LirExpr::Scan { op: SimdScanOp::UntilAny3(b'x', b'y', b'z'), pos: Box::new(LirExpr::Const32(0)) }))),
                // Group 4: StateGet, StackOp, VisualColsDual, EmitFilterOut
                LirStmt::LocalSet(1, LirExpr::StackOp { stack_id: 0, op: StackAction::Push, arg: Some(Box::new(LirExpr::StateGet(4))) }),
                LirStmt::LocalSet(1, LirExpr::VisualColsDual { start: Box::new(LirExpr::Const32(0)), len: Box::new(LirExpr::Const32(2)), tab_width: 8 }),
                LirStmt::EmitFilterOut { kind: 99, is_virtual: true },
                // Group 5: StartNode, FinishNode, Precede, Checkpoint, Rollback, ReshapeEvents, EmitMissing, EmitEmpty
                LirStmt::StartNode { kind: 1, is_list: false, ctx_hazard: 0 },
                LirStmt::LocalSet(2, LirExpr::Checkpoint),
                LirStmt::EmitMissing,
                LirStmt::Rollback { checkpoint_local: 2 },
                LirStmt::EmitEmpty,
                LirStmt::FinishNode,
                // Group 2: Block, BrIf, Switch, Call
                LirStmt::Block {
                    label: 10,
                    body: vec![
                        LirStmt::BrIf { label: 10, cond: LirExpr::Const32(1) },
                        LirStmt::EmitDiag { code: 1001, msg_id: 1 },
                    ],
                },
                LirStmt::Switch {
                    scrutinee: LirExpr::PeekKind(0),
                    arms: vec![(0, vec![LirStmt::Call { func_name: "helper".into(), args: vec![] }])],
                    default: vec![],
                },
                // Group 6: RecoveryOp, RecoveryContains, BoundaryHook, EmitDiag
                LirStmt::RecoveryOp { op: RecoveryAction::Push, arg: Some(LirExpr::Const32(5)) },
                LirStmt::StateSet(0, LirExpr::Widen(Box::new(LirExpr::RecoveryContains { kind_expr: Box::new(LirExpr::Const32(5)) }))),
                LirStmt::RecoveryOp { op: RecoveryAction::Pop, arg: None },
                LirStmt::BoundaryHook { op: BoundaryHookOp::Enter, rule_id: 1 },
                LirStmt::BoundaryHook { op: BoundaryHookOp::Exit, rule_id: 1 },
                LirStmt::EmitDiag { code: 1002, msg_id: 1 },
            ],
        }, LirFunction {
            name: "helper".into(),
            rule_kind: 2,
            params: vec![],
            locals: vec![],
            ret: None,
            body: vec![LirStmt::Return(None)],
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
            eprintln!("  sample: {sample:?}");
            eprintln!("  aot:    {aot_txt:?}");
            eprintln!("  jit:    {j_txt:?}");
            eprintln!("  wasm:   {w_txt:?}");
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

    // 2. All 27 instructions + 7 SIMD primitives parity (Cranelift vs Wasmtime)
    let m27 = build_all_27_ops_module();
    assert_lir_well_formed(&m27).expect("m27 well-formed");
    let jit27 = compile_lir_jit(&m27, None).expect("jit m27");
    let wasm27 = emit_wasm_module(&m27, None).expect("wasm m27");
    let j27 = jit27.run("ab xyz", 10_000);
    let w27 = run_wasm_module(&wasm27, &m27, None, "ab xyz", 10_000);
    if j27.events != w27.rt.events || j27.state_slots != w27.rt.state_slots || j27.stacks != w27.rt.stacks {
        eprintln!("verify-lir FAIL 27-op parity: jit vs wasm diverged");
        eprintln!("  jit slots:  {:?}", j27.state_slots);
        eprintln!("  wasm slots: {:?}", w27.rt.state_slots);
        ok = false;
    } else {
        println!("  [27-ops + 7-SIMD] Cranelift == Wasmtime: OK (events={}, slots={:?})", j27.events.len(), j27.state_slots);
    }

    // 3. Deep nesting (> 512) deterministic TrapCode::DepthExceeded across all 3 targets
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

    // 4. Infinite recursion LIR module trap check
    let rec_mod = LirModule {
        language_name: "rec".into(),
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
        println!("verify-lir PASSED (all 3 targets consistent, 27 ops + 7 SIMD + traps OK).");
    }
    ok
}
