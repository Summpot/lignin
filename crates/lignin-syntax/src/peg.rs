//! Side-effect-free PEG lookahead. Scan through the active backend so that modes,
//! ASI and the incremental read watermark agree with ordinary parsing.
use crate::{HostRuntime, ScanCacheEntry, TrapCode};
use lignin_base::peg::{Action, Arg, Op};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Value {
    Empty,
    Scalar(u32),
    Text(u32),
    Symbols { len: usize, version: u64 },
}

#[derive(Debug)]
struct Binding {
    name: u32,
    class: u32,
    previous: Option<usize>,
    version: u64,
}

/// Text IDs are canonical for the lifetime of this input. The undo log can
/// reuse indices, so a snapshot also carries a never-reused version number.
#[derive(Debug, Default)]
struct Symbols {
    texts: HashMap<Box<[u8]>, u32>,
    top: HashMap<u32, usize>,
    log: Vec<Binding>,
    serial: u64,
    scopes: Vec<usize>,
}

impl Symbols {
    fn intern(&mut self, text: &[u8]) -> u32 {
        if let Some(&id) = self.texts.get(text) {
            return id;
        }
        let id = self.texts.len() as u32;
        self.texts.insert(text.into(), id);
        id
    }

    fn argument(&mut self, arg: Arg, caller: Value, token: Option<(u16, &[u8])>) -> Value {
        match arg {
            Arg::Empty => Value::Empty,
            Arg::Scalar(n) => Value::Scalar(n),
            Arg::Param => caller,
            Arg::Symbols => self.snapshot(),
            Arg::Kind => Value::Scalar(token.map_or(0, |(k, _)| u32::from(k))),
            Arg::Length => Value::Scalar(token.map_or(0, |(_, bytes)| bytes.len() as u32)),
            Arg::Text => Value::Text(self.intern(token.map_or(&[][..], |(_, text)| text))),
        }
    }

    fn bind(&mut self, text: &[u8], class: u32) {
        let name = self.intern(text);
        self.serial += 1;
        self.log.push(Binding {
            name,
            class,
            previous: self.top.insert(name, self.log.len()),
            version: self.serial,
        });
    }

    fn rewind(&mut self, len: usize) {
        while self.log.len() > len {
            let b = self.log.pop().unwrap();
            if let Some(i) = b.previous {
                self.top.insert(b.name, i);
            } else {
                self.top.remove(&b.name);
            }
        }
    }

    fn snapshot(&self) -> Value {
        Value::Symbols {
            len: self.log.len(),
            version: self.log.last().map_or(0, |b| b.version),
        }
    }

    /// Only a live prefix of the binding log can be read through a snapshot.
    fn bindings(&self, env: Value) -> Option<&[Binding]> {
        let Value::Symbols { len, version } = env else {
            return None;
        };
        let prefix = self.log.get(..len)?;
        (prefix.last()?.version == version).then_some(prefix)
    }

    fn lookup(&self, env: Value, text: &[u8]) -> Option<u32> {
        let len = self.bindings(env)?.len();
        let mut i = *self.top.get(self.texts.get(text)?)?;
        while i >= len {
            i = self.log[i].previous?;
        }
        Some(self.log[i].class)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Cursor {
    pos: u32,
    prev: u16,
    mode: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    start: Cursor,
    environment: u64,
    rule: u32,
    arg: Value,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    key: Key,
    end: Option<Cursor>,
}

const MAX_FRAMES: usize = 16_384;
const CAPACITY: usize = 256;
const SLOTS: usize = CAPACITY * 2;
const CONFLICT_LIMIT: u32 = 32;

/// Direct indices into a ring. Always compare the complete key, even
/// after wraparound. Promote to an exact secondary index on sustained clashes.
/// Both indices refer to the same bounded storage.
#[derive(Debug)]
struct Memo {
    direct: [u16; SLOTS],
    ring: Vec<Entry>,
    limit: usize,
    next: usize,
    conflicts: u32,
    secondary: Option<HashMap<Key, usize>>,
}

impl Default for Memo {
    fn default() -> Self {
        Self {
            direct: [u16::MAX; SLOTS],
            ring: Vec::with_capacity(CAPACITY),
            limit: CAPACITY,
            next: 0,
            conflicts: 0,
            secondary: None,
        }
    }
}

impl Memo {
    fn slot(key: Key) -> usize {
        let arg = match key.arg {
            Value::Scalar(n) | Value::Text(n) => n,
            Value::Symbols { version, .. } => version as u32,
            Value::Empty => 0,
        };
        let h = key.start.pos
            ^ key.rule.wrapping_mul(31)
            ^ arg.rotate_left(11)
            ^ (key.environment as u32).rotate_left(7)
            ^ (u32::from(key.start.prev) << 16)
            ^ u32::from(key.start.mode);
        (h.wrapping_mul(0x9e37_79b9) >> (32 - SLOTS.ilog2())) as usize
    }

    fn get(&mut self, key: Key) -> Option<Option<Cursor>> {
        let slot = Self::slot(key);
        if let Some(entry) = self.ring.get(self.direct[slot] as usize) {
            if entry.key == key {
                return Some(entry.end);
            }
            if self.secondary.is_none() {
                self.conflicts += 1;
                if self.conflicts >= CONFLICT_LIMIT {
                    self.secondary = Some(
                        self.ring
                            .iter()
                            .enumerate()
                            .map(|(i, e)| (e.key, i))
                            .collect(),
                    );
                }
            }
        }
        let &i = self.secondary.as_ref()?.get(&key)?;
        self.direct[slot] = i as u16;
        Some(self.ring[i].end)
    }

    // A recursive recognition may be queried again at each inner cursor.
    // Evicting its own results while unwinding turns balanced lookahead
    // into repeated full scans. Retain one entry per continuation frame,
    // bounded by the same hard limit as the recognizer stack.
    fn retain_frames(&mut self, frames: usize) {
        const { assert!(MAX_FRAMES < u16::MAX as usize) };
        if frames <= self.limit {
            return;
        }
        // Grow geometrically. A wrapped ring must be put back into FIFO
        // order before appending, or new entries would evict each other.
        self.limit = frames.min(MAX_FRAMES).next_power_of_two();
        if self.next != 0 {
            self.ring.rotate_left(self.next);
            let len = self.ring.len();
            let rotated = |i: usize| (i + len - self.next) % len;
            for i in &mut self.direct {
                if *i != u16::MAX {
                    *i = rotated(*i as usize) as u16;
                }
            }
            if let Some(index) = &mut self.secondary {
                for i in index.values_mut() {
                    *i = rotated(*i);
                }
            }
            self.next = 0;
        }
    }

    fn put(&mut self, entry: Entry) {
        let i = if self.ring.len() < self.limit {
            self.ring.len()
        } else {
            let i = self.next;
            self.next = (i + 1) % self.limit;
            i
        };
        if i < self.ring.len() {
            let old = self.ring[i].key;
            let old_slot = Self::slot(old);
            if self.direct[old_slot] == i as u16 {
                self.direct[old_slot] = u16::MAX;
            }
            if let Some(index) = &mut self.secondary
                && index.get(&old) == Some(&i)
            {
                index.remove(&old);
            }
            self.ring[i] = entry;
        } else {
            self.ring.push(entry);
        }
        self.direct[Self::slot(entry.key)] = i as u16;
        if let Some(index) = &mut self.secondary {
            index.insert(entry.key, i);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Mark {
    cursor: Cursor,
    symbols: usize,
}

#[derive(Debug)]
enum Frame {
    Seq(u32),
    Choice { start: Mark, other: u32, cut: bool },
    Optional(Mark),
    Repeat(Mark, u32),
    Look(Mark, bool),
    Call(Value, Option<Key>),
    Scope(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DataMark {
    bindings: usize,
    scopes: usize,
    parameters: usize,
}

#[derive(Debug, Default)]
pub(crate) struct State {
    symbols: Symbols,
    parameters: Vec<Value>,
    memo: Option<Box<Memo>>,
    stack: Vec<Frame>,
    budget: Option<u64>,
    read_through: u32,
}

impl HostRuntime {
    pub(crate) fn has_local_state(&self) -> bool {
        !self.branches.is_empty()
            || self
                .peg
                .as_ref()
                .is_some_and(|p| !p.symbols.log.is_empty() || !p.parameters.is_empty())
    }

    pub(crate) fn probed_past(&self, pos: u32) -> bool {
        self.peg.as_ref().is_some_and(|p| p.read_through > pos)
    }

    pub(crate) fn data_mark(&self) -> DataMark {
        self.peg
            .as_ref()
            .map_or_else(DataMark::default, |p| DataMark {
                bindings: p.symbols.log.len(),
                scopes: p.symbols.scopes.len(),
                parameters: p.parameters.len(),
            })
    }

    pub(crate) fn rewind_data(&mut self, mark: DataMark) {
        if let Some(p) = &mut self.peg {
            p.symbols.rewind(mark.bindings);
            p.symbols.scopes.truncate(mark.scopes);
            p.parameters.truncate(mark.parameters);
        }
    }

    pub fn action(
        &mut self,
        action: Action,
        pos: usize,
        diagnostics: usize,
        token: Option<(u16, &[u8])>,
    ) {
        match action {
            Action::Cut => {
                if let Some(cp) = self.branches.last()
                    && cp.succeeded(self, pos, diagnostics)
                {
                    self.branches.last_mut().unwrap().cut = true;
                }
            }
            Action::Release => {
                self.release_branch(self.branches.len().saturating_sub(1));
            }
            Action::Bind { kind, class } => {
                if let Some((actual, text)) = token
                    && kind == actual
                    && !text.is_empty()
                {
                    self.peg
                        .get_or_insert_with(Default::default)
                        .symbols
                        .bind(text, class);
                }
            }
            Action::Push(arg) => {
                // A boundary wrapping a parameterized call starts before the push.
                // Its standalone entry point cannot reconstruct that argument.
                if let Some(boundary) = self.boundary_metas.last_mut()
                    && boundary.first_event == self.events.len()
                {
                    boundary.entry_state.requires_full_parse = true;
                }
                let p = self.peg.get_or_insert_with(Default::default);
                let caller = p.parameters.last().copied().unwrap_or(Value::Empty);
                p.parameters.push(p.symbols.argument(arg, caller, token));
            }
            Action::Pop => {
                if let Some(p) = &mut self.peg {
                    p.parameters.pop();
                }
            }
            Action::OpenScope => {
                let s = &mut self.peg.get_or_insert_with(Default::default).symbols;
                s.scopes.push(s.log.len());
            }
            Action::CloseScope => {
                if let Some(p) = &mut self.peg
                    && let Some(n) = p.symbols.scopes.pop()
                {
                    p.symbols.rewind(n);
                }
            }
        }
    }
}

/// A host never bumps the parser cursor or creates events during recognition.
pub trait Input {
    fn op(&self, pc: u32) -> Option<Op>;
    fn literal(&self, id: u32) -> Option<&str>;
    fn scan(&mut self, pos: usize, mode: u16, previous: u16) -> ScanCacheEntry;
    fn source_bytes(&self) -> &[u8];
    fn runtime(&mut self) -> &mut HostRuntime;
}

pub fn matches(input: &mut impl Input, pc: u32, pos: usize) -> bool {
    let rt = input.runtime();
    if rt.terminal_trap() {
        return false;
    }
    let start = Cursor {
        pos: pos as u32,
        prev: rt.prev_kind,
        mode: rt.lex_mode,
    };
    let mut state = rt.peg.take().unwrap_or_default();
    let mark = state.symbols.log.len();
    state.stack.clear();
    let result = state.run(input, pc, start);
    state.symbols.rewind(mark);
    input.runtime().peg = Some(state);
    result
}

fn text(input: &impl Input, token: ScanCacheEntry) -> &[u8] {
    &input.source_bytes()[token.token_start as usize..token.token_end as usize]
}

impl State {
    fn run(&mut self, input: &mut impl Input, mut pc: u32, mut cursor: Cursor) -> bool {
        let budget = self
            .budget
            .get_or_insert_with(|| 1_000_000 + 128 * input.source_bytes().len() as u64);
        let mut arg = self.parameters.last().copied().unwrap_or(Value::Empty);
        // An explicit continuation stack also bounds malformed programs from language packs.
        'eval: loop {
            if *budget == 0 || !input.runtime().consume_fuel(1) {
                input.runtime().trap = Some(TrapCode::FuelExhausted);
                return false;
            }
            *budget -= 1;
            if self.stack.len() > MAX_FRAMES {
                input.runtime().depth_exceeded(cursor.pos as usize);
                return false;
            }
            let start = Mark {
                cursor,
                symbols: self.symbols.log.len(),
            };
            let mut scan = |input: &mut _| {
                let t = Input::scan(input, cursor.pos as usize, cursor.mode, cursor.prev);
                // EOF depends on the absence of a token beyond the slice.
                self.read_through = self
                    .read_through
                    .max(t.token_end.saturating_add(u32::from(t.is_eof())));
                t
            };
            let Some(op) = input.op(pc) else { return false };
            let mut ok = match op {
                Op::Call(rule, actual) => {
                    let Some(Op::Rule { body, memo }) = input.op(rule) else {
                        return false;
                    };
                    let token = actual.reads_token().then(|| {
                        let t = scan(input);
                        (t.token_kind, text(input, t))
                    });
                    let value = self.symbols.argument(actual, arg, token);
                    let key = memo.then_some(Key {
                        start: cursor,
                        rule,
                        arg: value,
                        environment: self.symbols.log.last().map_or(0, |b| b.version),
                    });
                    if let Some(end) = key.and_then(|key| {
                        let memo = self.memo.get_or_insert_with(Default::default);
                        memo.retain_frames(self.stack.len());
                        memo.get(key)
                    }) {
                        if let Some(end) = end {
                            cursor = end;
                        }
                        end.is_some()
                    } else {
                        self.stack.push(Frame::Call(arg, key));
                        arg = value;
                        pc = body;
                        continue;
                    }
                }
                Op::Seq(left, right) => {
                    self.stack.push(Frame::Seq(right));
                    pc = left;
                    continue;
                }
                Op::Choice(left, mut other) => {
                    let Some(Op::Token(mut kind)) = input.op(left) else {
                        self.stack.push(Frame::Choice {
                            start,
                            other,
                            cut: false,
                        });
                        pc = left;
                        continue;
                    };
                    // Failed literal alternatives have no state to unwind. Scan
                    // once for the whole run, charging fuel for each operation.
                    let token = scan(input);
                    let mut cost = 1; // first token, after the choice charged above
                    loop {
                        if *budget < cost || !input.runtime().consume_fuel(cost) {
                            input.runtime().trap = Some(TrapCode::FuelExhausted);
                            return false;
                        }
                        *budget -= cost;
                        if token.token_kind == kind && (!token.is_eof() || token.is_virtual_asi()) {
                            cursor.pos = token.token_end;
                            cursor.prev = token.next_prev_kind;
                            break true;
                        }
                        pc = other;
                        let Some(Op::Choice(arm, next)) = input.op(pc) else {
                            continue 'eval;
                        };
                        let Some(Op::Token(k)) = input.op(arm) else {
                            continue 'eval;
                        };
                        kind = k;
                        other = next;
                        cost = 2; // next choice and its first token
                    }
                }
                Op::Optional(body) | Op::Repeat(body) | Op::Look { body, .. } | Op::Scope(body) => {
                    self.stack.push(match op {
                        Op::Optional(_) => Frame::Optional(start),
                        Op::Repeat(_) => Frame::Repeat(start, pc),
                        Op::Look { negative, .. } => Frame::Look(start, negative),
                        _ => Frame::Scope(start.symbols),
                    });
                    pc = body;
                    continue;
                }
                Op::Cut => {
                    for frame in self.stack.iter_mut().rev() {
                        match frame {
                            Frame::Call(..) | Frame::Look(..) => break,
                            Frame::Choice { cut, .. } => {
                                *cut = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                    true
                }
                Op::Equal(n) => arg == Value::Scalar(n),
                Op::Newline => scan(input).has_preceding_newline(),
                Op::Joint => scan(input).is_joint_with_prev(),
                Op::Eof => {
                    let t = scan(input);
                    t.is_eof() && !t.is_virtual_asi()
                }
                Op::Token(_)
                | Op::TokText(..)
                | Op::Any
                | Op::ShorterThan(_)
                | Op::AtTop
                | Op::SameText
                | Op::Bind { .. }
                | Op::Has(_) => {
                    let token = scan(input);
                    let matched = (!token.is_eof() || token.is_virtual_asi())
                        && match op {
                            Op::Token(kind) | Op::Bind { kind, .. } => token.token_kind == kind,
                            Op::TokText(kind, id) => {
                                token.token_kind == kind
                                    && input
                                        .literal(id)
                                        .is_some_and(|s| s.as_bytes() == text(input, token))
                            }
                            Op::ShorterThan(scale) => matches!(arg, Value::Scalar(width)
                                if u64::from(token.token_end - token.token_start)
                                    < u64::from(width) * u64::from(scale)),
                            Op::AtTop => self
                                .symbols
                                .bindings(arg)
                                .and_then(|b| b.last())
                                .is_some_and(|b| {
                                    self.symbols.texts.get(text(input, token)) == Some(&b.name)
                                }),
                            Op::SameText => self
                                .symbols
                                .texts
                                .get(text(input, token))
                                .is_some_and(|&id| arg == Value::Text(id)),
                            Op::Has(class) => {
                                self.symbols.lookup(arg, text(input, token)) == Some(class)
                            }
                            _ => true,
                        };
                    if matched && !matches!(op, Op::Has(_) | Op::AtTop | Op::ShorterThan(_)) {
                        if let Op::Bind { class, .. } = op {
                            self.symbols.bind(text(input, token), class);
                        }
                        cursor.pos = token.token_end;
                        cursor.prev = token.next_prev_kind;
                    }
                    matched
                }
                Op::Fail | Op::Rule { .. } => false,
            };
            while let Some(frame) = self.stack.pop() {
                match frame {
                    Frame::Seq(right) if ok => {
                        pc = right;
                        continue 'eval;
                    }
                    Frame::Choice { start, other, cut } if !ok => {
                        cursor = start.cursor;
                        self.symbols.rewind(start.symbols);
                        if !cut {
                            pc = other;
                            continue 'eval;
                        }
                    }
                    Frame::Optional(start) | Frame::Repeat(start, _) if !ok => {
                        cursor = start.cursor;
                        self.symbols.rewind(start.symbols);
                        ok = true;
                    }
                    Frame::Repeat(start, again) if cursor != start.cursor => {
                        pc = again;
                        continue 'eval;
                    }
                    Frame::Look(start, negative) => {
                        cursor = start.cursor;
                        self.symbols.rewind(start.symbols);
                        ok ^= negative;
                    }
                    Frame::Scope(len) => self.symbols.rewind(len),
                    Frame::Call(saved, key) => {
                        arg = saved;
                        if let Some(key) = key {
                            self.memo.as_mut().unwrap().put(Entry {
                                key,
                                end: ok.then_some(cursor),
                            });
                        }
                    }
                    _ => {}
                }
            }
            return ok;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LayoutFlags;

    struct Tokens {
        code: Vec<Op>,
        bytes: Vec<u8>,
        rt: HostRuntime,
        scans: usize,
    }

    impl Tokens {
        fn new(code: Vec<Op>, bytes: &[u8]) -> Self {
            Self {
                code,
                bytes: bytes.to_vec(),
                rt: HostRuntime::new(),
                scans: 0,
            }
        }
    }

    impl Input for Tokens {
        fn op(&self, pc: u32) -> Option<Op> {
            self.code.get(pc as usize).copied()
        }

        fn literal(&self, _: u32) -> Option<&str> {
            None
        }

        fn scan(&mut self, pos: usize, mode: u16, previous: u16) -> ScanCacheEntry {
            self.scans += 1;
            let kind = self.bytes.get(pos).copied().unwrap_or_default() as u16;
            ScanCacheEntry {
                key_pos: pos as u32,
                key_mode: mode,
                key_prev_kind: previous,
                token_kind: kind,
                layout_flags: if kind == 0 { LayoutFlags::IS_EOF } else { 0 },
                token_start: pos as u32,
                token_end: (pos + usize::from(kind != 0)) as u32,
                next_prev_kind: kind,
                ..ScanCacheEntry::EMPTY
            }
        }

        fn source_bytes(&self) -> &[u8] {
            &self.bytes
        }
        fn runtime(&mut self) -> &mut HostRuntime {
            &mut self.rt
        }
    }

    #[test]
    fn token_choices_share_a_scan_and_preserve_cost_and_fallback() {
        use Op::*;
        // (1 | 2 | 3 | (4 5)) followed by EOF
        let code = vec![
            Seq(1, 10),
            Choice(2, 3),
            Token(1),
            Choice(4, 5),
            Token(2),
            Choice(6, 7),
            Token(3),
            Seq(8, 9),
            Token(4),
            Token(5),
            Eof,
        ];
        let mut t = Tokens::new(code.clone(), &[3]);
        t.rt.fuel_rem = 8;
        assert!(matches(&mut t, 0, 0));
        assert_eq!(t.scans, 2);
        assert_eq!(t.rt.fuel_rem, 0);
        let mut t = Tokens::new(code.clone(), &[4, 5]);
        assert!(matches(&mut t, 0, 0));
        assert!(!matches(&mut t, 0, 1));
        assert!(!matches(&mut t, 0, 2));
        let mut t = Tokens::new(code, &[3]);
        t.rt.fuel_rem = 6;
        assert!(!matches(&mut t, 0, 0));
        assert_eq!(t.rt.trap, Some(TrapCode::FuelExhausted));
        let mut cycle = Tokens::new(vec![Choice(1, 0), Token(2)], &[1]);
        cycle.rt.fuel_rem = 17;
        assert!(!matches(&mut cycle, 0, 0));
        assert_eq!(cycle.rt.trap, Some(TrapCode::FuelExhausted));
    }

    #[test]
    fn direct_collisions_promote_without_reusing_stale_ring_entries() {
        let key = |n| Key {
            start: Cursor {
                pos: n,
                mode: 0,
                prev: 1,
            },
            rule: 4,
            arg: Value::Empty,
            environment: 0,
        };
        let mut memo = Memo::default();
        let a = key(0);
        let b = (1..100_000)
            .map(key)
            .find(|&k| Memo::slot(k) == Memo::slot(a))
            .unwrap();
        memo.put(Entry { key: a, end: None });
        memo.put(Entry {
            key: b,
            end: Some(b.start),
        });
        for _ in 1..CONFLICT_LIMIT {
            assert_eq!(memo.get(a), None);
        }
        assert_eq!(memo.get(a), Some(None));
        assert_eq!(memo.get(b), Some(Some(b.start)));
        for i in 0..CAPACITY as u32 * 3 {
            memo.put(Entry {
                key: key(i + 100_000),
                end: None,
            });
        }
        assert_eq!(memo.get(a), None);
        assert_eq!(memo.get(b), None);
        assert_eq!(memo.ring.len(), CAPACITY);
        assert_eq!(memo.secondary.as_ref().unwrap().len(), CAPACITY);

        // Grow after wrapping the initial storage. All of the deeper
        // recognizer's results must still be addressable when it unwinds.
        let depth = CAPACITY * 4;
        memo.retain_frames(depth);
        for i in 0..depth {
            let k = key(i as u32);
            memo.put(Entry {
                key: k,
                end: Some(k.start),
            });
        }
        for i in (0..depth).rev() {
            let k = key(i as u32);
            assert_eq!(memo.get(k), Some(Some(k.start)));
        }
        memo.retain_frames(1);
        assert_eq!(memo.limit, depth);
        // The cursor is no longer at the start of the ring.
        memo.put(Entry {
            key: key(50_000),
            end: None,
        });
        memo.retain_frames(usize::MAX);
        assert_eq!(memo.get(key(50_000)), Some(None));
        for i in 1..depth {
            let k = key(i as u32);
            assert_eq!(memo.get(k), Some(Some(k.start)));
        }
        assert_eq!(memo.limit, MAX_FRAMES);
        for i in 0..MAX_FRAMES {
            memo.put(Entry {
                key: key(i as u32 + 100_000),
                end: None,
            });
        }
        assert_eq!(memo.get(key(50_000)), None);
        for i in 0..MAX_FRAMES {
            assert_eq!(memo.get(key(i as u32 + 100_000)), Some(None));
        }
        assert_eq!(memo.ring.len(), MAX_FRAMES);
        assert_eq!(memo.secondary.unwrap().len(), MAX_FRAMES);
    }

    #[test]
    fn cached_success_and_failure_respect_argument_cursor_and_lexer_state() {
        use Op::*;
        let mut t = Tokens::new(
            vec![
                Rule {
                    body: 1,
                    memo: true,
                },
                Seq(2, 3),
                Token(1),
                Equal(9),
                Call(0, Arg::Scalar(9)),
                Call(0, Arg::Scalar(8)),
                Seq(4, 7),
                Eof,
            ],
            &[1],
        );
        for _ in 0..5 {
            assert!(matches(&mut t, 4, 0));
            assert!(!matches(&mut t, 5, 0));
        }
        assert_eq!(t.scans, 2);
        assert!(matches(&mut t, 6, 0)); // a hit must advance the local cursor
        assert!(!matches(&mut t, 4, 1));
        t.rt.lex_mode = 1;
        assert!(matches(&mut t, 4, 0));
        t.rt.prev_kind = 2;
        assert!(matches(&mut t, 4, 0));
        assert_eq!(t.scans, 6);
        assert!(t.rt.events.is_empty());
        assert_eq!(t.rt.prev_kind, 2);
    }

    #[test]
    fn symbol_handles_are_snapshots_and_never_alias_after_rollback() {
        let mut symbols = Symbols::default();
        symbols.bind(b"X", 1);
        let outer = symbols.snapshot();
        symbols.bind(b"X", 2);
        let abandoned = symbols.snapshot();
        assert_eq!(symbols.lookup(outer, b"X"), Some(1));
        assert_eq!(symbols.lookup(abandoned, b"X"), Some(2));
        symbols.rewind(1);
        symbols.bind(b"X", 3);
        assert_ne!(abandoned, symbols.snapshot());
        assert_eq!(symbols.lookup(abandoned, b"X"), None);
        assert_eq!(symbols.lookup(symbols.snapshot(), b"X"), Some(3));
        symbols.rewind(1);
        assert_eq!(outer, symbols.snapshot());
        assert_eq!(symbols.lookup(outer, b"x"), None);
    }

    #[test]
    fn delimiter_checks_use_the_captured_width_and_snapshot_without_consuming() {
        use Op::*;
        let mut t = Tokens::new(
            vec![
                Rule {
                    body: 1,
                    memo: false,
                },
                Seq(2, 3),
                ShorterThan(2),
                Token(b'x' as u16),
                Call(0, Arg::Length),
                ShorterThan(1),
                Seq(7, 3),
                AtTop,
            ],
            b"xy",
        );
        assert!(matches(&mut t, 4, 0));
        t.rt.action(Action::Push(Arg::Length), 0, 0, Some((1, b"x")));
        assert!(!matches(&mut t, 5, 0));
        assert!(!matches(&mut t, 2, 2));
        t.rt.action(Action::Pop, 0, 0, None);
        let bind = Action::Bind { kind: 1, class: 1 };
        t.rt.action(bind, 0, 0, Some((1, b"x")));
        t.rt.action(Action::Push(Arg::Symbols), 0, 0, None);
        t.rt.action(bind, 0, 0, Some((1, b"y")));
        assert!(matches(&mut t, 6, 0));
        assert!(!matches(&mut t, 7, 1));
        t.rt.action(Action::Push(Arg::Symbols), 0, 0, None);
        assert!(matches(&mut t, 7, 1));
        assert!(!matches(&mut t, 7, 0));
    }

    #[test]
    fn lookahead_scopes_and_failed_branches_undo_bindings() {
        use Op::*;
        let mut t = Tokens::new(
            vec![
                Rule {
                    body: 1,
                    memo: false,
                },
                Has(1),
                Call(0, Arg::Symbols),
                Bind { kind: 1, class: 1 },
                Look {
                    body: 3,
                    negative: false,
                },
                Seq(4, 2),
                Scope(3),
                Seq(6, 2),
                Seq(3, 2),
                Choice(10, 2),
                Seq(3, 11),
                Fail,
            ],
            &[1, 1],
        );
        assert!(!matches(&mut t, 5, 0));
        assert!(!matches(&mut t, 7, 0));
        assert!(!matches(&mut t, 9, 0));
        assert!(matches(&mut t, 8, 0));
        assert!(!matches(&mut t, 2, 0));
        assert_eq!(t.rt.data_mark(), DataMark::default());
    }

    #[test]
    fn cut_is_local_to_a_choice_and_never_crosses_a_call() {
        use Op::*;
        let mut t = Tokens::new(
            vec![
                Token(1),
                Cut,
                Fail,
                Seq(1, 2),
                Choice(3, 0),
                Choice(4, 0),
                Rule {
                    body: 4,
                    memo: false,
                },
                Call(6, Arg::Empty),
                Choice(7, 0),
            ],
            &[1],
        );
        assert!(!matches(&mut t, 4, 0));
        assert!(matches(&mut t, 5, 0));
        assert!(matches(&mut t, 8, 0));
        let outer = t.rt.begin_branch(0, 0);
        let inner = t.rt.begin_branch(0, 0);
        t.rt.action(Action::Cut, 1, 0, None);
        let mut diags = vec![];
        t.rt.missing_child(&mut diags, 1);
        assert!(t.rt.try_commit(inner, 1, diags.len()));
        assert!(!t.rt.try_commit(outer, 1, diags.len()));
        assert_eq!(t.rt.rollback_branch(outer, &mut diags), Some(0));
        assert!(diags.is_empty());
        assert!(t.rt.events.is_empty());
    }

    #[test]
    fn memo_keys_track_ambient_symbols_even_without_an_explicit_argument() {
        use Op::*;
        let mut t = Tokens::new(
            vec![
                Rule {
                    body: 1,
                    memo: true,
                },
                Call(2, Arg::Symbols),
                Rule {
                    body: 3,
                    memo: false,
                },
                Has(1),
                Call(0, Arg::Empty),
            ],
            b"a",
        );
        assert!(!matches(&mut t, 4, 0));
        let cp = t.rt.begin_branch(0, 0);
        t.rt.action(Action::OpenScope, 0, 0, None);
        t.rt.action(Action::Bind { kind: 1, class: 1 }, 0, 0, Some((1, b"a")));
        t.rt.action(Action::Push(Arg::Symbols), 0, 0, None);
        assert!(matches(&mut t, 4, 0));
        assert!(t.rt.snapshot_boundary_state(1).requires_full_parse);
        assert_eq!(t.rt.rollback_branch(cp, &mut vec![]), Some(0));
        assert_eq!(t.rt.data_mark(), DataMark::default());
        assert!(!matches(&mut t, 4, 0));
        assert_eq!(t.scans, 2);
        t.rt.action(Action::Bind { kind: 1, class: 0 }, 0, 0, Some((1, b"a")));
        assert!(!matches(&mut t, 4, 0));
        assert_eq!(t.scans, 3);
    }

    #[test]
    fn boundaries_record_crossing_lookahead_and_arguments_supplied_inside_hooks() {
        let mut t = Tokens::new(vec![Op::Any, Op::Eof], b"x");
        assert!(matches(&mut t, 0, 0));
        assert!(t.rt.snapshot_boundary_state(0).requires_full_parse);
        let state = t.rt.snapshot_boundary_state(1);
        assert!(!state.requires_full_parse);
        let mid = t.rt.enter_boundary(
            lignin_base::BoundaryId(1),
            lignin_base::RuleId(1),
            true,
            false,
            1,
            state,
        );
        t.rt.action(Action::Push(Arg::Scalar(42)), 1, 0, None);
        t.rt.action(Action::Pop, 1, 0, None);
        assert!(
            t.rt.boundary_metas[mid as usize]
                .entry_state
                .requires_full_parse
        );
        assert!(matches(&mut t, 1, 1));
        assert!(t.rt.snapshot_boundary_state(1).requires_full_parse);
    }

    #[test]
    fn cut_cannot_commit_an_empty_or_already_recovered_prefix() {
        let mut rt = HostRuntime::new();
        let mut diags = vec![];
        let cp = rt.begin_branch(0, 0);
        rt.action(Action::Cut, 0, 0, None);
        rt.missing_child(&mut diags, 1);
        rt.action(Action::Cut, 1, diags.len(), None);
        assert!(!rt.try_commit(cp, 1, diags.len()));
        assert_eq!(rt.rollback_branch(cp, &mut diags), Some(0));
        assert!(diags.is_empty());
    }

    #[test]
    fn local_depth_failures_do_not_disable_independent_recognition() {
        let mut t = Tokens::new(vec![Op::Token(1)], &[1, 1]);
        let mut diags = vec![];
        let trial = t.rt.begin_branch(0, 0);
        t.rt.depth_exceeded(0);
        assert!(!t.rt.try_commit(trial, 1, 0));
        assert_eq!(t.rt.rollback_branch(trial, &mut diags), Some(0));
        assert!(t.rt.trap.is_none());

        t.rt.call_depth = crate::MAX_PARSE_DEPTH;
        assert!(!t.rt.enter_call(1));
        t.rt.exit_call();
        assert!(t.rt.enter_call(2));
        t.rt.exit_call();
        assert!(matches(&mut t, 0, 1));
        let next = t.rt.begin_branch(1, 0);
        assert!(t.rt.try_commit(next, 2, 0));
        assert_eq!(t.rt.trap_offset(2), 1);

        t.rt.fuel_rem = 0;
        assert!(!matches(&mut t, 0, 1));
        t.rt.depth_exceeded(2);
        assert_eq!(t.rt.trap, Some(TrapCode::FuelExhausted));
        assert_eq!(t.rt.trap_offset(2), 2);
    }

    #[test]
    fn invalid_or_expensive_programs_cannot_recurse_on_the_host_stack() {
        use Op::*;
        let mut t = Tokens::new(vec![Seq(0, 0)], &[]);
        assert!(!matches(&mut t, 0, 0));
        assert_eq!(t.rt.trap, Some(TrapCode::DepthExceeded));
        let mut t = Tokens::new(vec![Repeat(1), Any], &[1; 16]);
        t.rt.fuel_rem = 5;
        assert!(!matches(&mut t, 0, 0));
        assert_eq!(t.rt.trap, Some(TrapCode::FuelExhausted));
        assert!(t.rt.events.is_empty());
    }
}
