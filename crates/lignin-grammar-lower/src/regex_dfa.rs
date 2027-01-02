//! Regex compilation via NFA construction and DFA determinization. The DFA uses a 128-entry ASCII
//! table, Unicode character classes and SIMD scans for eligible self-loops.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;

use lignin_base::text::{UnicodeClass, unicode_partition};
use lignin_grammar_ir::{CompiledDelimited, CompiledDfa};

// Nonempty rows of the general-category × XID product in unicode_partition.
// Lu and Ll are always XID_Start, and Nd is always XID_Continue only.
// Interning transitions for the empty intersections creates unreachable states.
const UNICODE_PARTITIONS: &[usize] = &[0, 1, 2, 3, 6, 9, 10, 11, 13];

#[derive(Debug)]
enum RegexAst {
    Empty,
    ByteClass(ByteSet),
    Seq(Vec<RegexAst>),
    Alt(Vec<RegexAst>),
    Star(Box<RegexAst>),
    Plus(Box<RegexAst>),
    Opt(Box<RegexAst>),
}

/// ASCII bitmap, disjoint Unicode classes and explicit non-ASCII scalars.
#[derive(Debug, Default)]
struct ByteSet {
    ascii: u128,
    classes: u16,
    specific: BTreeMap<char, bool>,
}

impl ByteSet {
    fn all() -> Self {
        Self {
            ascii: u128::MAX,
            classes: 0x7fff,
            specific: BTreeMap::new(),
        }
    }

    fn add_byte(&mut self, b: u8) {
        debug_assert!(b.is_ascii());
        self.ascii |= 1u128 << b;
    }

    fn scalar(ch: char) -> Self {
        let mut set = Self::default();
        if ch.is_ascii() {
            set.add_byte(ch as u8);
        } else {
            set.specific.insert(ch, true);
        }
        set
    }

    fn contains_class(&self, class: usize) -> bool {
        self.classes & (1 << class) != 0
    }

    fn add_range(&mut self, lo: u8, hi: u8) {
        self.ascii |= (u128::MAX << lo) & (u128::MAX >> (127 - hi));
    }

    fn single_ascii(&self) -> Option<u8> {
        if self.classes != 0 || !self.specific.is_empty() {
            return None;
        }
        self.ascii
            .is_power_of_two()
            .then(|| self.ascii.trailing_zeros() as u8)
    }

    fn negate(&mut self) {
        self.ascii = !self.ascii;
        self.classes ^= 0x7fff;
        for value in self.specific.values_mut() {
            *value = !*value;
        }
    }

    fn union_with(&mut self, other: Self) {
        // Class items are either a single scalar or a class without scalar overrides.
        // Inserting a literal must not rebuild the map of all preceding literals.
        if other.classes != 0 {
            self.specific
                .retain(|&ch, _| !other.contains_class(unicode_partition(ch)));
        }
        for (ch, yes) in other.specific {
            debug_assert!(yes);
            self.specific.insert(ch, true);
        }
        self.ascii |= other.ascii;
        self.classes |= other.classes;
    }
}

struct RegexParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> RegexParser<'a> {
    fn parse(src: &'a str) -> Result<RegexAst, String> {
        let mut parser = Self { src, pos: 0 };
        let ast = parser.parse_alt()?;
        if parser.peek().is_some() {
            return Err("unmatched ')' in regex".into());
        }
        Ok(ast)
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn parse_alt(&mut self) -> Result<RegexAst, String> {
        let first = self.parse_seq()?;
        if self.peek() != Some(b'|') {
            return Ok(first);
        }
        let mut alts = vec![first];
        while self.peek() == Some(b'|') {
            self.bump();
            alts.push(self.parse_seq()?);
        }
        Ok(RegexAst::Alt(alts))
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
            b'*' | b'+' | b'?' => {
                return Err("quantifier requires a preceding, unquantified atom".into());
            }
            b'{' if self.peek().is_some_and(|c| c.is_ascii_digit() || c == b',') => {
                return Err("unsupported counted quantifier".into());
            }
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
                s.ascii &= !(1u128 << b'\n');
                Ok(RegexAst::ByteClass(s))
            }
            b'\\' => Ok(RegexAst::ByteClass(self.parse_escape()?)),
            other => Ok(RegexAst::ByteClass(self.literal(other)?)),
        }
    }

    fn literal(&mut self, first: u8) -> Result<ByteSet, String> {
        if first.is_ascii() {
            return Ok(ByteSet::scalar(char::from(first)));
        }
        let ch = self
            .src
            .get(self.pos - 1..)
            .and_then(|s| s.chars().next())
            .ok_or("invalid UTF-8 in regex")?;
        self.pos += ch.len_utf8() - 1;
        Ok(ByteSet::scalar(ch))
    }

    fn parse_escape(&mut self) -> Result<ByteSet, String> {
        let b = self
            .bump()
            .ok_or_else(|| "trailing backslash in regex".to_string())?;
        let mut s = ByteSet::default();
        match b {
            b'n' => s.add_byte(b'\n'),
            b'r' => s.add_byte(b'\r'),
            b't' => s.add_byte(b'\t'),
            b'f' => s.add_byte(0x0C),
            b's' | b'S' => {
                for &c in b" \t\r\n" {
                    s.add_byte(c);
                }
                if b == b'S' {
                    s.negate();
                }
            }
            b'd' | b'D' => {
                s.add_range(b'0', b'9');
                if b == b'D' {
                    s.negate();
                }
            }
            b'w' | b'W' => {
                s.add_range(b'a', b'z');
                s.add_range(b'A', b'Z');
                s.add_range(b'0', b'9');
                s.add_byte(b'_');
                if b == b'W' {
                    s.negate();
                }
            }

            b'p' if self.peek() == Some(b'{') => {
                self.bump(); // '{'
                let start = self.pos;
                let end = start
                    + self.src[start..]
                        .find('}')
                        .ok_or("unclosed Unicode property")?;
                let prop = &self.src[start..end];
                self.pos = end + 1;
                // The XID bits repeat in each three-bit general-category group.
                match prop {
                    "XID_Start" => {
                        s.add_range(b'a', b'z');
                        s.add_range(b'A', b'Z');
                        s.classes = 0o11111;
                    }
                    "XID_Continue" => {
                        s.add_range(b'a', b'z');
                        s.add_range(b'A', b'Z');
                        s.add_range(b'0', b'9');
                        s.add_byte(b'_');
                        s.classes = 0o33333;
                    }
                    "L" => {
                        s.add_range(b'a', b'z');
                        s.add_range(b'A', b'Z');
                        s.classes = 0o07770;
                    }
                    "Lu" => {
                        s.add_range(b'A', b'Z');
                        s.classes = 0o00070;
                    }
                    "Ll" => {
                        s.add_range(b'a', b'z');
                        s.classes = 0o00700;
                    }
                    "Nd" => {
                        s.add_range(b'0', b'9');
                        s.classes = 0o70000;
                    }
                    _ => return Err(format!("unsupported Unicode property {prop}")),
                }
            }
            b'p' | b'P' => return Err("expected supported Unicode property \\p{...}".into()),
            b'u' if self.peek() == Some(b'{') => {
                self.bump();
                let start = self.pos;
                while self.peek().is_some_and(|b| b.is_ascii_hexdigit()) {
                    self.bump();
                }
                let hex = &self.src[start..self.pos];
                if self.bump() != Some(b'}') || hex.len() > 6 {
                    return Err("invalid Unicode escape".into());
                }
                let ch = u32::from_str_radix(hex, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or("invalid Unicode scalar")?;
                return Ok(ByteSet::scalar(ch));
            }
            b'x' => {
                let h1 = self
                    .bump()
                    .ok_or_else(|| "incomplete \\x escape".to_string())?;
                let h2 = self
                    .bump()
                    .ok_or_else(|| "incomplete \\x escape".to_string())?;
                let hex = [h1, h2];
                let hex_str =
                    core::str::from_utf8(&hex).map_err(|_| "invalid \\x escape".to_string())?;
                let val = u8::from_str_radix(hex_str, 16)
                    .map_err(|_| "invalid \\x escape".to_string())?;
                return Ok(ByteSet::scalar(char::from(val)));
            }
            other => return self.literal(other),
        }
        Ok(s)
    }

    fn parse_class_item(&mut self) -> Result<ByteSet, String> {
        match self.bump() {
            Some(b'\\') => self.parse_escape(),
            Some(b) => self.literal(b),
            None => Err("unclosed character class".into()),
        }
    }

    fn parse_char_class(&mut self) -> Result<ByteSet, String> {
        let mut set = ByteSet::default();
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
            let item = self.parse_class_item()?;
            if self.peek() == Some(b'-')
                && self
                    .src
                    .as_bytes()
                    .get(self.pos + 1)
                    .is_some_and(|&b| b != b']')
                && let Some(start) = item.single_ascii()
            {
                self.bump();
                let end = self
                    .parse_class_item()?
                    .single_ascii()
                    .ok_or("expected an ASCII character at the end of a range")?;
                set.add_range(start.min(end), start.max(end));
            } else {
                set.union_with(item);
            }
        }
        Err("unclosed `[` in regex".to_string())
    }
}

// Thread the continuation through the expression, so concatenation costs no
// epsilon edges and a literal needs just one consuming state per scalar.
enum NfaState {
    Consume(ByteSet, usize),
    Split(usize, usize),
    Alternatives(Vec<usize>),
    Accept(usize, u16),
}

#[derive(Default)]
pub struct DfaBuilder {
    nfa: Vec<NfaState>,
    starts: Vec<usize>,
}

impl DfaBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    fn push(&mut self, state: NfaState) -> usize {
        let id = self.nfa.len();
        self.nfa.push(state);
        id
    }

    pub fn add_literal(&mut self, text: &str, priority: usize, kind: u16) {
        let mut next = self.push(NfaState::Accept(priority, kind));
        for ch in text.chars().rev() {
            next = self.push(NfaState::Consume(ByteSet::scalar(ch), next));
        }
        self.starts.push(next);
    }

    pub fn add_regex(&mut self, pattern: &str, priority: usize, kind: u16) -> Result<(), String> {
        let ast = RegexParser::parse(pattern)?;
        let accept = self.push(NfaState::Accept(priority, kind));
        let start = self.emit_ast(ast, accept);
        self.starts.push(start);
        Ok(())
    }

    fn emit_ast(&mut self, ast: RegexAst, next: usize) -> usize {
        match ast {
            RegexAst::Empty => next,
            RegexAst::ByteClass(set) => self.push(NfaState::Consume(set, next)),
            RegexAst::Seq(items) => items
                .into_iter()
                .rev()
                .fold(next, |tail, item| self.emit_ast(item, tail)),
            RegexAst::Alt(items) => {
                let starts = items
                    .into_iter()
                    .map(|it| self.emit_ast(it, next))
                    .collect();
                self.push(NfaState::Alternatives(starts))
            }
            RegexAst::Star(inner) => self.repeat(*inner, next, true),
            RegexAst::Plus(inner) => self.repeat(*inner, next, false),
            RegexAst::Opt(inner) => {
                let start = self.emit_ast(*inner, next);
                self.push(NfaState::Split(start, next))
            }
        }
    }

    fn repeat(&mut self, inner: RegexAst, next: usize, optional: bool) -> usize {
        let split = self.push(NfaState::Split(next, next));
        let start = self.emit_ast(inner, split);
        self.nfa[split] = NfaState::Split(start, next);
        if optional { split } else { start }
    }

    /// Number subsets in breadth-first order, visiting edges in scalar order.
    /// No state numbering or generated output depends on hash table iteration.
    pub fn build(self) -> Result<CompiledDfa, String> {
        let mut subsets = Subsets::new(&self.nfa, self.starts);
        subsets.intern()?;
        let mut dfa = CompiledDfa::default();
        let mut specific = Vec::new();
        let mut edges = Vec::new();
        while let Some(current) = subsets.pending.pop_front() {
            let state = dfa.states.len() as u16;
            let mut best = (usize::MAX, u16::MAX);
            let mut remaining = 0u128;
            specific.clear();
            edges.clear();
            let active = match &current {
                Subset::One(id) => std::slice::from_ref(id),
                Subset::Many(ids) => &**ids,
            };
            for &id in active {
                match &self.nfa[id] {
                    NfaState::Accept(priority, kind) => {
                        // State IDs break priority ties in declaration order.
                        if *priority < best.0 || best.1 == u16::MAX {
                            best = (*priority, *kind);
                        }
                    }
                    NfaState::Consume(set, target) => {
                        edges.push((set, *target));
                        remaining |= set.ascii;
                        specific.extend(
                            set.specific
                                .iter()
                                .map(|(&ch, &yes)| (ch, yes.then_some(*target))),
                        );
                    }
                    _ => unreachable!("epsilon states are excluded from subsets"),
                }
            }
            dfa.accept.push(best.1);

            // Partition just the outgoing ASCII alphabet of this state. Every
            // byte in a partition activates exactly the same NFA edges.
            let mut row = [u16::MAX; 128];
            while remaining != 0 {
                let representative = 1u128 << remaining.trailing_zeros();
                let mut group = remaining;
                for &(set, target) in &edges {
                    if set.ascii & representative != 0 {
                        subsets.stack.push(target);
                        group &= set.ascii;
                    } else {
                        group &= !set.ascii;
                    }
                }
                let next = subsets.intern()?;
                remaining &= !group;
                while group != 0 {
                    row[group.trailing_zeros() as usize] = next;
                    group &= group - 1;
                }
            }
            dfa.states.push(row);

            // Group explicit Unicode literals by scalar. Only class edges
            // can contribute further targets to a group. In particular,
            // a choice of N distinct literals must not rescan N edges each.
            edges.retain(|(set, _)| set.classes != 0);
            let categories = edges
                .iter()
                .any(|(s, _)| s.classes != (s.classes & 7) * 0o11111);
            let mut transition = |class, exact: &[(char, Option<usize>)]| {
                for &(set, target) in &edges {
                    if set.contains_class(class)
                        && exact
                            .first()
                            .is_none_or(|(ch, _)| !set.specific.contains_key(ch))
                    {
                        subsets.stack.push(target);
                    }
                }
                subsets
                    .stack
                    .extend(exact.iter().filter_map(|&(_, target)| target));
                subsets.intern()
            };
            let mut row = [u16::MAX; 15];
            let partitions = if categories {
                UNICODE_PARTITIONS
            } else {
                &[0, 1, 2]
            };
            for &i in partitions {
                row[i] = transition(i, &[])?;
            }
            if categories {
                dfa.category_next.insert(state, row);
            }
            dfa.non_ascii_next.push(row[UnicodeClass::Other as usize]);
            dfa.xid_start_next
                .push(row[UnicodeClass::XidStart as usize]);
            dfa.xid_continue_next
                .push(row[UnicodeClass::XidContinue as usize]);
            specific.sort_unstable_by_key(|&(ch, _)| ch);
            for group in specific.chunk_by(|a, b| a.0 == b.0) {
                let ch = group[0].0;
                let class = if categories {
                    unicode_partition(ch)
                } else {
                    UnicodeClass::of(ch) as usize
                };
                let default = row[class];
                let next = transition(class, group)?;
                if next != default {
                    dfa.unicode_next.insert((state, ch), next);
                }
            }
        }
        Ok(dfa)
    }
}

/// Literal chains need neither a hash lookup nor a heap allocation per state.
enum Subset {
    One(usize),
    Many(Rc<[usize]>),
}

/// Scratch storage for subset construction. Only consuming and accepting
/// states affect the future of a match. Cache single-target transitions, the
/// common case for identifiers, strings and keyword prefixes.
struct Subsets<'a> {
    nfa: &'a [NfaState],
    ids: HashMap<Rc<[usize]>, u16>,
    pending: VecDeque<Subset>,
    count: u16,
    single: Vec<u16>,
    seen: Vec<usize>,
    generation: usize,
    stack: Vec<usize>,
    closure: Vec<usize>,
}

impl<'a> Subsets<'a> {
    fn new(nfa: &'a [NfaState], starts: Vec<usize>) -> Self {
        Self {
            nfa,
            ids: HashMap::new(),
            pending: VecDeque::new(),
            count: 0,
            single: vec![u16::MAX; nfa.len()],
            seen: vec![0; nfa.len()],
            generation: 0,
            stack: starts,
            closure: Vec::new(),
        }
    }

    fn enqueue(&mut self, subset: Subset) -> Result<u16, String> {
        let id = self.count;
        self.count = id.checked_add(1).ok_or("lexer DFA exceeds 65535 states")?;
        self.pending.push_back(subset);
        Ok(id)
    }

    fn intern(&mut self) -> Result<u16, String> {
        let seed = match self.stack.as_slice() {
            [] if self.count != 0 => return Ok(u16::MAX),
            &[id] if self.single[id] != u16::MAX => {
                self.stack.clear();
                return Ok(self.single[id]);
            }
            &[id] => Some(id),
            _ => None,
        };
        self.generation += 1;
        self.closure.clear();
        while let Some(id) = self.stack.pop() {
            if self.seen[id] == self.generation {
                continue;
            }
            self.seen[id] = self.generation;
            match &self.nfa[id] {
                NfaState::Split(a, b) => self.stack.extend([*a, *b]),
                NfaState::Alternatives(branches) => self.stack.extend_from_slice(branches),
                _ => self.closure.push(id),
            }
        }
        let id = if let &[only] = self.closure.as_slice() {
            if self.single[only] == u16::MAX {
                self.single[only] = self.enqueue(Subset::One(only))?;
            }
            self.single[only]
        } else {
            self.closure.sort_unstable();
            if let Some(&id) = self.ids.get(self.closure.as_slice()) {
                id
            } else {
                let key = Rc::<[usize]>::from(self.closure.as_slice());
                let id = self.enqueue(Subset::Many(Rc::clone(&key)))?;
                self.ids.insert(key, id);
                id
            }
        };
        if let Some(seed) = seed {
            self.single[seed] = id;
        }
        Ok(id)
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
    let ast = RegexParser::parse(pattern)?;
    Ok(ast_is_nullable(&ast))
}

/// Compiles counted delimiters like `(#+)`, `(#*)` and `(=*)` and nested ones like `/* ... */`.
pub fn lower_delimited(open: &str, close: &str, nested: bool) -> Result<CompiledDelimited, String> {
    if open.is_empty() || close.is_empty() {
        return Err("delimiters cannot be empty".into());
    }
    let invalid = || {
        "expected prefix(byte*|byte+)quote and quote$1 with distinct, literal ASCII bytes and no nesting".to_string()
    };
    let (prefix, quote, count_char, min_count) =
        if let Some((prefix, suffix)) = open.split_once('(') {
            let [count, repeat, b')', quote] = *suffix.as_bytes() else {
                return Err(invalid());
            };
            if nested
                || !matches!(repeat, b'*' | b'+')
                || count == quote
                || !count.is_ascii_graphic()
                || !quote.is_ascii_graphic()
                || b"()[]{}.*+?|^$\\".contains(&count)
                || prefix.contains(['(', ')', '$'])
                || close.as_bytes() != [quote, b'$', b'1']
            {
                return Err(invalid());
            }
            (prefix, &close[..1], count, usize::from(repeat == b'+'))
        } else {
            if open.contains([')', '$']) || close.contains('$') || (nested && open == close) {
                return Err(invalid());
            }
            (open, close, 0, 0)
        };
    Ok(CompiledDelimited {
        open_prefix: prefix.into(),
        close_quote: quote.into(),
        count_char,
        min_count,
        nested,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_dfa(dfa: &CompiledDfa, s: &str) -> Option<(u16, usize)> {
        let mut st = 0usize;
        let mut last_acc = None;
        for (i, ch) in s.char_indices() {
            let next = if ch.is_ascii() {
                dfa.states[st][ch as usize]
            } else {
                dfa.next_unicode(st, ch)
            };
            if next == u16::MAX {
                break;
            }
            st = next as usize;
            if dfa.accept[st] != u16::MAX {
                last_acc = Some((dfa.accept[st], i + ch.len_utf8()));
            }
        }
        last_acc
    }

    #[test]
    fn unicode_transitions_distinguish_literals_negated_sets_and_identifiers() {
        let mut b = DfaBuilder::new();
        b.add_literal("\u{03bb}", 0, 1);
        b.add_regex(r"[\p{XID_Start}_][\p{XID_Continue}]*", 1, 2)
            .unwrap();
        b.add_regex(r"//[^\r\n\u{2028}\u{2029}]*", 2, 3).unwrap();
        b.add_regex("[\\u{2028}\u{2029}]+", 3, 4).unwrap();
        let dfa = b.build().unwrap();
        assert_eq!(run_dfa(&dfa, "\u{03bb}"), Some((1, 2)));
        assert_eq!(run_dfa(&dfa, "\u{03bb}\u{0301}"), Some((2, 4)));
        assert_eq!(run_dfa(&dfa, "\u{0301}"), None);
        assert_eq!(run_dfa(&dfa, "\u{4e2d}"), Some((2, 3)));
        assert_eq!(run_dfa(&dfa, "//\u{1f34e}\u{03bb}\u{2028}x"), Some((3, 8)));
        assert_eq!(run_dfa(&dfa, "\u{2029}\u{2028}"), Some((4, 6)));
        assert!(DfaBuilder::new().add_regex(r"\u{d800}", 0, 1).is_err());
    }

    #[test]
    fn escaped_character_class_ranges_use_decoded_endpoints() {
        let mut b = DfaBuilder::new();
        b.add_regex(r"[^\x00-\x1f]+", 0, 1).unwrap();
        let dfa = b.build().unwrap();
        for byte in 0..=127u8 {
            let input = (byte as char).to_string();
            assert_eq!(run_dfa(&dfa, &input), (byte >= 32).then_some((1, 1)));
        }
    }

    #[test]
    fn dfa_matches_regex_and_longest_match() {
        let mut b = DfaBuilder::new();
        b.add_literal("(", 0, 1);
        b.add_regex(r"-?[0-9]+", 1, 2).unwrap();
        b.add_regex(r"[a-zA-Z_][a-zA-Z0-9_-]*", 2, 3).unwrap();
        b.add_regex(r";[^\n]*", 3, 4).unwrap();
        let dfa = b.build().unwrap();

        assert_eq!(run_dfa(&dfa, "(foo"), Some((1, 1)));
        assert_eq!(run_dfa(&dfa, "-123x"), Some((2, 4)));
        assert_eq!(run_dfa(&dfa, "hello-world)"), Some((3, 11)));
        assert_eq!(run_dfa(&dfa, "; comment\nnext"), Some((4, 9)));
    }

    #[test]
    fn nullable_loops_terminate_and_priority_only_breaks_equal_length_ties() {
        let build = || {
            let mut b = DfaBuilder::new();
            b.add_literal("if", 3, 10);
            b.add_regex(r"(if|for)", 1, 11).unwrap();
            b.add_literal("if", 1, 12);
            b.add_regex(r"[a-z]+", 4, 13).unwrap();
            b.add_regex(r"((a?|b*)+)*!", 0, 14).unwrap();
            b.build().unwrap()
        };
        let dfa = build();
        assert_eq!(dfa, build());
        assert_eq!(run_dfa(&dfa, "if "), Some((11, 2)));
        assert_eq!(run_dfa(&dfa, "iffy"), Some((13, 4)));
        assert_eq!(run_dfa(&dfa, "abba!"), Some((14, 5)));
        assert_eq!(run_dfa(&dfa, "!"), Some((14, 1)));
        assert!(!is_regex_nullable(r"((a?|b*)+)*!").unwrap());
        assert!(is_regex_nullable(r"(a?|b*)+").unwrap());
    }

    #[test]
    fn unicode_literals_store_only_overrides() {
        let word: String = (0x4e00..0x5000)
            .map(|n| char::from_u32(n).unwrap())
            .collect();
        let mut b = DfaBuilder::new();
        b.add_literal(&word, 0, 1);
        let dfa = b.build().unwrap();
        assert_eq!(dfa.states.len(), 513);
        assert_eq!(dfa.unicode_next.len(), 512);
        assert_eq!(run_dfa(&dfa, &word), Some((1, word.len())));
        assert_eq!(run_dfa(&dfa, &word[3..]), None);
    }

    #[test]
    fn unicode_overrides_combine_literals_and_class_edges() {
        let mut b = DfaBuilder::new();
        b.add_regex(r"(λ|中|🍎)x", 0, 1).unwrap();
        b.add_regex(r"[^λ🍎]y", 1, 2).unwrap();
        b.add_regex(r"[\p{XID_Start}λ🍎]z", 2, 3).unwrap();
        let dfa = b.build().unwrap();
        for ch in ['λ', '中', '🍎', 'β', '\u{301}'] {
            let len = ch.len_utf8() + 1;
            assert_eq!(
                run_dfa(&dfa, &format!("{ch}x")),
                "λ中🍎".contains(ch).then_some((1, len))
            );
            assert_eq!(
                run_dfa(&dfa, &format!("{ch}y")),
                (!"λ🍎".contains(ch)).then_some((2, len))
            );
            assert_eq!(
                run_dfa(&dfa, &format!("{ch}z")),
                (ch != '\u{301}').then_some((3, len))
            );
        }
    }

    #[test]
    fn unicode_partitions_match_the_scalar_alphabet() {
        let mut seen = [false; 15];
        for ch in '\u{80}'..=char::MAX {
            seen[unicode_partition(ch)] = true;
        }
        let populated: Vec<_> = (0..seen.len()).filter(|&i| seen[i]).collect();
        assert_eq!(populated, UNICODE_PARTITIONS);
    }

    #[test]
    fn exact_general_categories_and_xid_intersections() {
        for (prop, yes, no) in [
            ("Lu", "AΩЖ", "aδ中Ⅳ"),
            ("Ll", "aδß", "AΩ中Ⅰ"),
            ("L", "aΩǅ中", "Ⅳ٣\u{301}"),
            ("Nd", "0٣३", "²Ⅳ_\u{301}"),
            ("XID_Start", "aΩⅣ", "0_٣\u{301}"),
            ("XID_Continue", "a_0٣\u{301}", "!🍎"),
        ] {
            let mut b = DfaBuilder::new();
            b.add_regex(&format!(r"\p{{{prop}}}"), 0, 1).unwrap();
            b.add_regex(&format!(r"[^\p{{{prop}}}]"), 1, 2).unwrap();
            let d = b.build().unwrap();
            for c in yes.chars().chain(no.chars()) {
                assert_eq!(
                    run_dfa(&d, &c.to_string()),
                    Some((if yes.contains(c) { 1 } else { 2 }, c.len_utf8())),
                    "{prop} {c}"
                );
            }
        }
    }

    #[test]
    fn rejects_unsupported_properties_quantifiers_and_delimiter_shapes() {
        for pattern in [
            r"\p{Bogus}",
            r"\p",
            r"\P{Nd}",
            "*x",
            "a**",
            "a+?",
            "a{2,1}",
            "a{1}",
        ] {
            assert!(is_regex_nullable(pattern).is_err(), "{pattern}");
        }
        for (open, close, nested) in [
            ("r(##*)q", "q$1", false),
            ("r(#*)q", "x$1", false),
            ("x", "q$1", false),
            ("r(λ*)q", "q$1", false),
            ("r(#*)q", "q$1x", false),
            ("r(#*)q", "q$1", true),
            ("r(#*)", "q$1", false),
        ] {
            assert!(
                lower_delimited(open, close, nested).is_err(),
                "{open} {close}"
            );
        }
    }

    #[test]
    fn malformed_patterns_do_not_leave_partial_rules() {
        let mut b = DfaBuilder::new();
        for pattern in [r"(ab", r"ab)c", r"ab[", r"ab\p{XID_Start", r"ab\x0"] {
            assert!(b.add_regex(pattern, 0, 1).is_err());
            assert!(is_regex_nullable(pattern).is_err());
        }
        b.add_literal("a", 1, 2);
        assert_eq!(run_dfa(&b.build().unwrap(), "abc"), Some((2, 1)));
    }

    #[test]
    fn state_ids_cannot_collide_with_dead_edges() {
        let mut b = DfaBuilder::new();
        b.add_literal(&"a".repeat(u16::MAX as usize), 0, 1);
        assert!(b.build().unwrap_err().contains("65535"));
    }
}
