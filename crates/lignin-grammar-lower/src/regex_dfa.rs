//! Regex compilation via NFA construction and DFA determinization. The DFA uses a 128-entry ASCII
//! table, Unicode character classes and SIMD scans for eligible self-loops.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use lignin_grammar_ir::{CompiledDelimited, CompiledDfa, SimdScanHint};

#[derive(Clone, Debug)]
enum RegexAst {
    Empty,
    ByteClass(ByteSet),
    Seq(Vec<RegexAst>),
    Alt(Vec<RegexAst>),
    Star(Box<RegexAst>),
    Plus(Box<RegexAst>),
    Opt(Box<RegexAst>),
}

/// A 131-bit character set. Bits 0 through 127 represent ASCII. The last three represent
/// `XID_Start`, `XID_Continue` and other non-ASCII characters.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ByteSet {
    ascii_lo: u64,
    ascii_hi: u64,
    non_ascii: bool,
    xid_start: bool,
    xid_continue: bool,
}

impl ByteSet {
    fn empty() -> Self {
        Self {
            ascii_lo: 0,
            ascii_hi: 0,
            non_ascii: false,
            xid_start: false,
            xid_continue: false,
        }
    }

    fn all() -> Self {
        Self {
            ascii_lo: u64::MAX,
            ascii_hi: u64::MAX,
            non_ascii: true,
            xid_start: true,
            xid_continue: true,
        }
    }

    fn add_byte(&mut self, b: u8) {
        if b < 64 {
            self.ascii_lo |= 1u64 << b;
        } else if b < 128 {
            self.ascii_hi |= 1u64 << (b - 64);
        } else {
            self.non_ascii = true;
            self.xid_start = true;
            self.xid_continue = true;
        }
    }

    fn add_range(&mut self, lo: u8, hi: u8) {
        for b in lo..=hi {
            self.add_byte(b);
        }
    }

    fn negate(&mut self) {
        self.ascii_lo = !self.ascii_lo;
        self.ascii_hi = !self.ascii_hi;
        self.non_ascii = !self.non_ascii;
        self.xid_start = !self.xid_start;
        self.xid_continue = !self.xid_continue;
    }

    fn union_with(&mut self, other: &Self) {
        self.ascii_lo |= other.ascii_lo;
        self.ascii_hi |= other.ascii_hi;
        self.non_ascii |= other.non_ascii;
        self.xid_start |= other.xid_start;
        self.xid_continue |= other.xid_continue;
    }

    fn contains(&self, b: u8) -> bool {
        if b < 64 {
            (self.ascii_lo & (1u64 << b)) != 0
        } else if b < 128 {
            (self.ascii_hi & (1u64 << (b - 64))) != 0
        } else {
            self.non_ascii
        }
    }

    fn single(b: u8) -> Self {
        let mut s = Self::empty();
        s.add_byte(b);
        s
    }
}

struct RegexParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> RegexParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn parse_alt(&mut self) -> Result<RegexAst, String> {
        let mut alts = vec![self.parse_seq()?];
        while self.peek() == Some(b'|') {
            self.bump();
            alts.push(self.parse_seq()?);
        }
        Ok(if alts.len() == 1 {
            alts.pop().unwrap()
        } else {
            RegexAst::Alt(alts)
        })
    }

    fn parse_seq(&mut self) -> Result<RegexAst, String> {
        let mut items = Vec::new();
        while let Some(b) = self.peek() {
            if b == b'|' || b == b')' {
                break;
            }
            items.push(self.parse_repeat()?);
        }
        Ok(match items.len() {
            0 => RegexAst::Empty,
            1 => items.pop().unwrap(),
            _ => RegexAst::Seq(items),
        })
    }

    fn parse_repeat(&mut self) -> Result<RegexAst, String> {
        let atom = self.parse_atom()?;
        match self.peek() {
            Some(b'*') => {
                self.bump();
                Ok(RegexAst::Star(Box::new(atom)))
            }
            Some(b'+') => {
                self.bump();
                Ok(RegexAst::Plus(Box::new(atom)))
            }
            Some(b'?') => {
                self.bump();
                Ok(RegexAst::Opt(Box::new(atom)))
            }
            _ => Ok(atom),
        }
    }

    fn parse_atom(&mut self) -> Result<RegexAst, String> {
        let b = self
            .bump()
            .ok_or_else(|| "unexpected end of regex".to_string())?;
        match b {
            b'(' => {
                let inner = self.parse_alt()?;
                if self.bump() != Some(b')') {
                    return Err("unclosed `(` in regex".to_string());
                }
                Ok(inner)
            }
            b'[' => Ok(RegexAst::ByteClass(self.parse_char_class()?)),
            b'.' => {
                let mut s = ByteSet::all();
                s.ascii_lo &= !(1u64 << b'\n');
                Ok(RegexAst::ByteClass(s))
            }
            b'\\' => Ok(RegexAst::ByteClass(self.parse_escape()?)),
            other => Ok(RegexAst::ByteClass(ByteSet::single(other))),
        }
    }

    fn parse_escape(&mut self) -> Result<ByteSet, String> {
        let b = self
            .bump()
            .ok_or_else(|| "trailing backslash in regex".to_string())?;
        let mut s = ByteSet::empty();
        match b {
            b'n' => s.add_byte(b'\n'),
            b'r' => s.add_byte(b'\r'),
            b't' => s.add_byte(b'\t'),
            b'f' => s.add_byte(0x0C),
            b's' => {
                for c in [b' ', b'\t', b'\r', b'\n'] {
                    s.add_byte(c);
                }
            }
            b'S' => {
                for c in [b' ', b'\t', b'\r', b'\n'] {
                    s.add_byte(c);
                }
                s.negate();
            }
            b'd' => s.add_range(b'0', b'9'),
            b'D' => {
                s.add_range(b'0', b'9');
                s.negate();
            }
            b'w' => {
                s.add_range(b'a', b'z');
                s.add_range(b'A', b'Z');
                s.add_range(b'0', b'9');
                s.add_byte(b'_');
            }
            b'W' => {
                s.add_range(b'a', b'z');
                s.add_range(b'A', b'Z');
                s.add_range(b'0', b'9');
                s.add_byte(b'_');
                s.negate();
            }
            b'p' if self.peek() == Some(b'{') => {
                self.bump(); // '{'
                let start = self.pos;
                while let Some(c) = self.peek() {
                    self.bump();
                    if c == b'}' {
                        break;
                    }
                }
                let end = self.pos.saturating_sub(1);
                let prop = core::str::from_utf8(&self.bytes[start..end]).unwrap_or("");
                match prop {
                    "XID_Start" | "L" | "Lu" | "Ll" => {
                        s.add_range(b'a', b'z');
                        s.add_range(b'A', b'Z');
                        s.xid_start = true;
                    }
                    "XID_Continue" => {
                        s.add_range(b'a', b'z');
                        s.add_range(b'A', b'Z');
                        s.add_range(b'0', b'9');
                        s.add_byte(b'_');
                        s.xid_start = true;
                        s.xid_continue = true;
                    }
                    "Nd" => {
                        s.add_range(b'0', b'9');
                        s.xid_continue = true;
                    }
                    _ => {
                        s.non_ascii = true;
                        s.xid_start = true;
                        s.xid_continue = true;
                    }
                }
            }
            b'x' => {
                let h1 = self.bump().ok_or_else(|| "incomplete \\x escape".to_string())?;
                let h2 = self.bump().ok_or_else(|| "incomplete \\x escape".to_string())?;
                let hex = [h1, h2];
                let hex_str = core::str::from_utf8(&hex).map_err(|_| "invalid \\x escape".to_string())?;
                let val = u8::from_str_radix(hex_str, 16).map_err(|_| "invalid \\x escape".to_string())?;
                s.add_byte(val);
            }
            other => s.add_byte(other),
        }
        Ok(s)
    }

    fn parse_char_class(&mut self) -> Result<ByteSet, String> {
        let mut set = ByteSet::empty();
        let neg = if self.peek() == Some(b'^') {
            self.bump();
            true
        } else {
            false
        };
        while let Some(b) = self.peek() {
            if b == b']' {
                self.bump();
                if neg {
                    set.negate();
                }
                return Ok(set);
            }
            if b == b'\\' {
                self.bump();
                let esc = self.parse_escape()?;
                set.union_with(&esc);
            } else {
                self.bump();
                if self.peek() == Some(b'-')
                    && self.bytes.get(self.pos + 1).copied().is_some_and(|nb| nb != b']')
                {
                    self.bump(); // '-'
                    let end = self.bump().ok_or_else(|| "unclosed range".to_string())?;
                    let end_byte = if end == b'\\' {
                        self.bump().unwrap_or(end)
                    } else {
                        end
                    };
                    set.add_range(b.min(end_byte), b.max(end_byte));
                } else {
                    set.add_byte(b);
                }
            }
        }
        Err("unclosed `[` in regex".to_string())
    }
}

struct NfaState {
    eps: Vec<usize>,
    trans: Vec<(ByteSet, usize)>,
    accept: Option<(usize, u16)>, // (priority, token_kind) — smaller priority wins
}

pub struct DfaBuilder {
    nfa: Vec<NfaState>,
    start_eps: Vec<usize>,
}

impl Default for DfaBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DfaBuilder {
    pub fn new() -> Self {
        Self {
            nfa: Vec::new(),
            start_eps: Vec::new(),
        }
    }

    fn new_state(&mut self) -> usize {
        let id = self.nfa.len();
        self.nfa.push(NfaState {
            eps: Vec::new(),
            trans: Vec::new(),
            accept: None,
        });
        id
    }

    pub fn add_literal(&mut self, text: &str, priority: usize, kind: u16) {
        let ast = RegexAst::Seq(
            text.as_bytes()
                .iter()
                .map(|&b| RegexAst::ByteClass(ByteSet::single(b)))
                .collect(),
        );
        let (s, e) = self.emit_ast(&ast);
        self.start_eps.push(s);
        self.nfa[e].accept = Some((priority, kind));
    }

    pub fn add_regex(&mut self, pattern: &str, priority: usize, kind: u16) -> Result<(), String> {
        let ast = RegexParser::new(pattern).parse_alt()?;
        let (s, e) = self.emit_ast(&ast);
        self.start_eps.push(s);
        self.nfa[e].accept = Some((priority, kind));
        Ok(())
    }

    fn emit_ast(&mut self, ast: &RegexAst) -> (usize, usize) {
        match ast {
            RegexAst::Empty => {
                let s = self.new_state();
                (s, s)
            }
            RegexAst::ByteClass(set) => {
                let s = self.new_state();
                let e = self.new_state();
                self.nfa[s].trans.push((set.clone(), e));
                (s, e)
            }
            RegexAst::Seq(items) => {
                if items.is_empty() {
                    let s = self.new_state();
                    return (s, s);
                }
                let (first_s, mut cur_e) = self.emit_ast(&items[0]);
                for it in &items[1..] {
                    let (s, e) = self.emit_ast(it);
                    self.nfa[cur_e].eps.push(s);
                    cur_e = e;
                }
                (first_s, cur_e)
            }
            RegexAst::Alt(items) => {
                let s = self.new_state();
                let e = self.new_state();
                for it in items {
                    let (is, ie) = self.emit_ast(it);
                    self.nfa[s].eps.push(is);
                    self.nfa[ie].eps.push(e);
                }
                (s, e)
            }
            RegexAst::Star(inner) => {
                let s = self.new_state();
                let e = self.new_state();
                let (is, ie) = self.emit_ast(inner);
                self.nfa[s].eps.push(is);
                self.nfa[s].eps.push(e);
                self.nfa[ie].eps.push(is);
                self.nfa[ie].eps.push(e);
                (s, e)
            }
            RegexAst::Plus(inner) => {
                let s = self.new_state();
                let e = self.new_state();
                let (is, ie) = self.emit_ast(inner);
                self.nfa[s].eps.push(is);
                self.nfa[ie].eps.push(is);
                self.nfa[ie].eps.push(e);
                (s, e)
            }
            RegexAst::Opt(inner) => {
                let s = self.new_state();
                let e = self.new_state();
                let (is, ie) = self.emit_ast(inner);
                self.nfa[s].eps.push(is);
                self.nfa[s].eps.push(e);
                self.nfa[ie].eps.push(e);
                (s, e)
            }
        }
    }

    fn epsilon_closure(&self, seeds: &[usize]) -> BTreeSet<usize> {
        let mut set = BTreeSet::new();
        let mut stack = seeds.to_vec();
        while let Some(st) = stack.pop() {
            if set.insert(st) {
                for &nx in &self.nfa[st].eps {
                    stack.push(nx);
                }
            }
        }
        set
    }

    /// Builds a DFA by subset construction. Ordered maps and sets make state numbering
    /// reproducible.
    pub fn build(self) -> CompiledDfa {
        let start_set = self.epsilon_closure(&self.start_eps);
        let mut state_map: BTreeMap<BTreeSet<usize>, u16> = BTreeMap::new();
        let mut queue: VecDeque<BTreeSet<usize>> = VecDeque::new();
        let mut states: Vec<[u16; 128]> = Vec::new();
        let mut non_ascii_next: Vec<u16> = Vec::new();
        let mut xid_start_next: Vec<u16> = Vec::new();
        let mut xid_continue_next: Vec<u16> = Vec::new();
        let mut accept: Vec<u16> = Vec::new();

        state_map.insert(start_set.clone(), 0);
        queue.push_back(start_set);
        states.push([u16::MAX; 128]);
        non_ascii_next.push(u16::MAX);
        xid_start_next.push(u16::MAX);
        xid_continue_next.push(u16::MAX);
        accept.push(u16::MAX);

        while let Some(cur_set) = queue.pop_front() {
            let cur_id = state_map[&cur_set] as usize;

            let mut best: Option<(usize, u16)> = None;
            for &ns in &cur_set {
                if let Some((prio, kind)) = self.nfa[ns].accept
                    && best.is_none_or(|(bp, _)| prio < bp)
                {
                    best = Some((prio, kind));
                }
            }
            if let Some((_, kind)) = best {
                accept[cur_id] = kind;
            }

            // ASCII 0..=127
            let mut next_seeds = Vec::new();
            for b in 0u8..128 {
                next_seeds.clear();
                for &ns in &cur_set {
                    for (bs, target) in &self.nfa[ns].trans {
                        if bs.contains(b) {
                            next_seeds.push(*target);
                        }
                    }
                }
                if !next_seeds.is_empty() {
                    let closure = self.epsilon_closure(&next_seeds);
                    let next_id = if let Some(&existing) = state_map.get(&closure) {
                        existing
                    } else {
                        let nid = state_map.len() as u16;
                        state_map.insert(closure.clone(), nid);
                        queue.push_back(closure);
                        states.push([u16::MAX; 128]);
                        non_ascii_next.push(u16::MAX);
                        xid_start_next.push(u16::MAX);
                        xid_continue_next.push(u16::MAX);
                        accept.push(u16::MAX);
                        nid
                    };
                    states[cur_id][b as usize] = next_id;
                }
            }

            // Non-ASCII classes cover other characters, `XID_Start` and `XID_Continue`.
            for class_idx in 0..3u8 {
                next_seeds.clear();
                for &ns in &cur_set {
                    for (bs, target) in &self.nfa[ns].trans {
                        let matched = match class_idx {
                            0 => bs.non_ascii,
                            1 => bs.xid_start || bs.non_ascii,
                            _ => bs.xid_continue || bs.xid_start || bs.non_ascii,
                        };
                        if matched {
                            next_seeds.push(*target);
                        }
                    }
                }
                if !next_seeds.is_empty() {
                    let closure = self.epsilon_closure(&next_seeds);
                    let next_id = if let Some(&existing) = state_map.get(&closure) {
                        existing
                    } else {
                        let nid = state_map.len() as u16;
                        state_map.insert(closure.clone(), nid);
                        queue.push_back(closure);
                        states.push([u16::MAX; 128]);
                        non_ascii_next.push(u16::MAX);
                        xid_start_next.push(u16::MAX);
                        xid_continue_next.push(u16::MAX);
                        accept.push(u16::MAX);
                        nid
                    };
                    match class_idx {
                        0 => non_ascii_next[cur_id] = next_id,
                        1 => xid_start_next[cur_id] = next_id,
                        _ => xid_continue_next[cur_id] = next_id,
                    }
                }
            }
        }

        CompiledDfa {
            states,
            non_ascii_next,
            xid_start_next,
            xid_continue_next,
            accept,
        }
    }
}

fn ast_is_nullable(ast: &RegexAst) -> bool {
    match ast {
        RegexAst::Empty | RegexAst::Star(_) | RegexAst::Opt(_) => true,
        RegexAst::ByteClass(_) => false,
        RegexAst::Seq(items) => items.iter().all(ast_is_nullable),
        RegexAst::Alt(items) => items.iter().any(ast_is_nullable),
        RegexAst::Plus(inner) => ast_is_nullable(inner),
    }
}

/// Checks whether a regex can match the empty string and stall the lexer.
pub fn is_regex_nullable(pattern: &str) -> Result<bool, String> {
    let ast = RegexParser::new(pattern).parse_alt()?;
    Ok(ast_is_nullable(&ast))
}

/// Selects one of the seven SIMD scans for a recognized lexer pattern.
pub fn detect_simd_hint(pattern: &str) -> SimdScanHint {
    match pattern {
        r"[ \t]+" | r"[ \t]*" => SimdScanHint::AsciiWs,
        r"[ \t\r\n]+" | r"[ \t\r\n]*" | r"\s+" => SimdScanHint::AsciiWsNl,
        r"[0-9_]+" | r"[0-9]+" => SimdScanHint::AsciiDigits,
        p if p.starts_with(';') || p.starts_with("//") => SimdScanHint::UntilByte(b'\n'),
        p if p.starts_with('#') && p.contains(r"[^\n]") => SimdScanHint::UntilByte(b'\n'),
        p if p.contains(r#"[^\"\\{]"#) || p.contains(r#"[^"\\{]"#) => {
            SimdScanHint::UntilAny3(b'"', b'\\', b'{')
        }
        p if p.contains(r"[^'\\{]") => SimdScanHint::UntilAny3(b'\'', b'\\', b'{'),
        p if p.contains(r#"[^\"\\]"#) => SimdScanHint::UntilAny2(b'"', b'\\'),
        p if p.contains(r"[^'\\]") => SimdScanHint::UntilAny2(b'\'', b'\\'),
        p if (p.contains("a-zA-Z") || p.contains("XID_Start")) && (p.contains("0-9") || p.contains("XID_Continue")) => {
            SimdScanHint::AsciiIdent
        }
        _ => SimdScanHint::None,
    }
}

/// Compiles counted delimiters like `(#+)`, `(#*)` and `(=*)` and nested ones like `/* ... */`.
pub fn lower_delimited(open: &str, close: &str, nested: bool) -> Result<CompiledDelimited, String> {
    if let Some(lparen) = open.find('(')
        && let Some(rparen_rel) = open[lparen..].find(')')
    {
        let group = &open[lparen + 1..lparen + rparen_rel];
        let count_char = group.as_bytes().first().copied().unwrap_or(b'#');
        let min_count = if group.ends_with('+') { 1 } else { 0 };
        let prefix = open[..lparen].to_string();
        let after_paren = &open[lparen + rparen_rel + 1..];
        let close_quote = if close.contains("$1") {
            let before_ref = close.split("$1").next().unwrap_or("");
            if before_ref.is_empty() {
                after_paren.to_string()
            } else {
                before_ref.to_string()
            }
        } else if close.starts_with('"') {
            "\"".to_string()
        } else {
            close.to_string()
        };
        Ok(CompiledDelimited {
            open_prefix: prefix,
            close_quote,
            count_char,
            min_count,
            nested,
        })
    } else {
        Ok(CompiledDelimited {
            open_prefix: open.to_string(),
            close_quote: close.replace("$1", ""),
            count_char: 0,
            min_count: 0,
            nested,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_dfa(dfa: &CompiledDfa, s: &str) -> Option<(u16, usize)> {
        let bytes = s.as_bytes();
        let mut st = 0usize;
        let mut last_acc = None;
        for (i, &b) in bytes.iter().enumerate() {
            let next = if b < 128 {
                dfa.states[st][b as usize]
            } else {
                dfa.non_ascii_next[st]
            };
            if next == u16::MAX {
                break;
            }
            st = next as usize;
            if dfa.accept[st] != u16::MAX {
                last_acc = Some((dfa.accept[st], i + 1));
            }
        }
        last_acc
    }

    #[test]
    fn dfa_matches_regex_and_longest_match() {
        let mut b = DfaBuilder::new();
        b.add_literal("(", 0, 1);
        b.add_regex(r"-?[0-9]+", 1, 2).unwrap();
        b.add_regex(r"[a-zA-Z_][a-zA-Z0-9_-]*", 2, 3).unwrap();
        b.add_regex(r";[^\n]*", 3, 4).unwrap();
        let dfa = b.build();

        assert_eq!(run_dfa(&dfa, "(foo"), Some((1, 1)));
        assert_eq!(run_dfa(&dfa, "-123x"), Some((2, 4)));
        assert_eq!(run_dfa(&dfa, "hello-world)"), Some((3, 11)));
        assert_eq!(run_dfa(&dfa, "; comment\nnext"), Some((4, 9)));
    }
}
